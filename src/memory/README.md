# `src/memory/` — память: PMM, VMM, куча, layout

Управление памятью ядра: физические кадры, 4-уровневая страница-таблица, куча и карта
фиксированных виртуальных регионов. Инициализируется из `boot.rs` в жёстком порядке:
`pmm::init` → `vmm::init` → `heap::init`.

## Файлы

| Файл | Роль |
|---|---|
| `mod.rs` | Корень модуля: `cow`, `frame_bitmap`, `heap`, `layout`, `pat`, `pin`, `pin_table`, `pmm`, `pte_walk`, `vmm` |
| `layout.rs` | Единственный источник правды о фиксированных виртуальных регионах: стеки ядра per-PID, user-стек, mmap-база, размер кучи; хелперы границ образа ядра |
| `pmm.rs` | Физические адреса кадров, карта Limine, резервирование, блокировка и учёт COW/IPC |
| `frame_bitmap.rs` | Выделение одиночных кадров и непрерывных диапазонов по индексам, без кучи и привязки к CPU. Сравнение с моделью: `host-tests/src/properties/frame_bitmap.rs` |
| `cow.rs` | Чистый (host-testable) учёт владения COW-кадрами: счётчик шарящих адресных пространств, `CowRefs` |
| `pat.rs` | Чистая (host-testable) политика PAT/write-combining: CPUID-бит PAT, кодирование `IA32_PAT` (entry 4/5 = WC), флаги WC/fallback листа `/dev/fb0`, сохранение кэш-политики в `mprotect` |
| `pte_walk.rs` | Чистая (host-testable) половина обхода таблиц страниц: уровень листа 4 KiB/2 MiB/1 GiB (`leaf_for_entry`), маски базы/смещения, `AND` флагов вдоль пути (`effective_flags`). Используется `vmm::page_flags_in`; хост-свойство `p70` |
| `vmm.rs` | Virtual Memory Manager — 4-уровневый paging, map/unmap/translate, единый release листов, clone/fork/drop user-space, MMIO, управление CR3. `premap_kernel_stack_tables()` (шаг загрузки после `heap`) заранее создаёт PT региона стеков ядра: таблицы верхней половины общие на все PML4 и не освобождаются, поэтому иначе первый стек в каждом 2 MiB-блоке непредсказуемо «стоил» бы одного кадра при спавне задачи |
| `heap.rs` | Ядровая куча, `#[global_allocator]` (обёртка над `good_memory_allocator` с маскировкой прерываний) |

## Ключевые символы

- `layout`: `PAGE_SIZE=4096`, `KERNEL_STACK_REGION_BASE`, `KERNEL_STACK_PAGES=64` (256 KiB на PID),
  `KERNEL_STACK_GUARD_PAGES=1`, `kernel_stack_for_pid(pid)`, `USER_STACK_TOP=0x7000_8000_0000`,
  `USER_STACK_PAGES=2048` (8 MiB), `USER_MMAP_BASE=0x2000_0000_0000`, `HEAP_INITIAL_PAGES` (512 MiB),
  `kernel_start()/kernel_end()/kernel_size()/heap_base()` (из linker-символов).
- `pmm`: `init(&MemmapResponse)`, `alloc_frame()`, `free_frame()`, `alloc_frames_contiguous(n)`,
  `free_frames_contiguous()`, `cow_ref()/cow_unref()/cow_refs()`, `total_frames()/free_frames()`.
- `pat`: `cpuid_supports_pat(edx)`, `pat_msr_value(current)`, `wc_pte_flags(writable, nx)`,
  `fallback_pte_flags(writable, nx)`, `fb0_pte_flags(writable, nx, wc)`, `mmio_cache_bits_from(old, wc)`,
  `set_supported(bool)/wc_supported()`; привилегированная половина — `arch::x86_64::pat::init`.
- `cow`: `CowRefs::{new, acquire, release, refs, tracked_frames}` — чистый учёт без локов
  и paging; `pmm` оборачивает один экземпляр в `Spinlock`.
- `vmm`: `init(hhdm_offset)`, `kernel_pml4_phys()`, `phys_to_virt()/virt_to_phys()`,
  `virt_to_phys_in(pml4, virt)`, `page_flags_in(pml4, virt)`, `map()/unmap()`, `release_user_leaf()`, `set_user_leaf_flags()`,
  `map_mmio(phys, len)`, `load_cr3(phys)`, `new_user_pml4()`, `clone_user_space()`,
  `fork_user_space_cow()`, `cow_copy_page()`, `drop_user_space()`.
- `heap`: `init()`, `stats() -> (size, used, free)`.

## Как работает

### PMM (`pmm.rs`)
- Битовый массив: 1 бит на кадр 4 KiB, **1 = свободен, 0 = занят**. Инициализация по
  `MEMMAP_USABLE`-записям Limine; диапазон = от самой низкой до самой высокой usable-границы.
- Размещение битмапа: первый usable-регион, куда он целиком влезает (предпочтение `entry.base + 0x200000`).
- Резервируется: всё ниже 1 MiB (`LOW_RESERVED`), сам битмап; образ ядра резервируется косвенно —
  Limine помечает его `MEMMAP_EXECUTABLE_AND_MODULES`. Захватывается до `MAX_KERNEL_RANGES=16` диапазонов.
- `alloc_frame` и `alloc_frames_contiguous` используют один first-fit. `FrameBitmap`
  пропускает заведомо занятые слова в начале карты; возврат более раннего кадра
  сдвигает начало поиска назад. Диапазон помечается занятым только после полного
  совпадения. Для одиночного кадра достаточно `trailing_zeros`. Double free
  детектится и логируется (`[PMM] DOUBLE FREE`), но не фатален.
- COW-счётчики: `COW_REFS: Spinlock<CowRefs>` (`memory/cow.rs`, адрес кадра → число шарящих).
  Входит при fork со значением 2; `cow_unref` возвращает `true`, когда вызывающий должен освободить кадр.
  `free_frame` отказывается (с `[PMM] refusing to free COW-shared frame`) освобождать кадр,
  у которого ещё есть зарегистрированные шарящие: легитимный путь сначала `cow_unref`, и только
  при последней ссылке — `free_frame`. Это ловит регрессию владения, а не молча отдаёт живой кадр.
- Пинны IPC: `PINS: Spinlock<PinTable>` (`memory/pin.rs`, чистая таблица — `memory/pin_table.rs`).
  `capture_user` пиннит кадры клиента на время вызова; `free_frame` при активном пинне
  откладывает освобождение до последнего `unpin_frame`, поэтому `munmap`/exit клиента
  не освобождает кадр под сервером и не теряет его навсегда.

### VMM (`vmm.rs`)
- Ходит по **активному** CR3 PML4 (не по кэшированному корню). Все разыменования таблиц —
  через `PageTableWalker` (адреса только через HHDM: `phys + hhdm`).
- Промежуточные таблицы выделяются из PMM и обнуляются; получают `PRESENT|WRITABLE`,
  `USER_ACCESSIBLE` — только если лист его запросил (с апгрейдом существующих).
- Транслируются и 1 GiB, и 2 MiB huge pages.
- `page_flags_in(pml4, virt)` обходит таблицы *переданного* PML4 (не активного CR3) и
  возвращает эффективные флаги листа либо `None` для непокрытого/повреждённого пути.
  Обрабатывает huge pages на PDPT/PD, `HUGE_PAGE` в PML4/PT отвергает, а флаги
  пересекает по всему пути (`memory/pte_walk.rs`, host-свойство `p70`). `leaf_flags_in`
  использует тот же обход, но возвращает сырые биты листа, включая PAT на PT.
  `page_flags(virt)`
  — тот же обход для активного CR3.
- `map` при ремапе-перезаписи чужого кадра логирует утечку, но не падает; **живой COW-лист
  он не перезаписывает** — возвращает `VmError::CowShared` (иначе можно молча потерять
  refcount и получить writable-алиас общего кадра; см. `SECURITY.md`).
- COW: `COW_BIT = BIT_9` (software-бит PTE). `fork_user_space_cow` двухпроходный:
  проход 1 отбрасывает huge pages до мутаций, проход 2 шарит листы, снимает WRITABLE,
  ставит COW_BIT обеим сторонам, `cow_ref` + полный TLB flush. Промежуточные таблицы НЕ шарятся.
- **Единый release листа** (`release_user_leaf`, см. `SECURITY.md`): снимает PTE (и TLB) **до**
  возможного free; для `COW_BIT`-листа делает ровно один `cow_unref` и освобождает кадр только
  при `true`. Через него идут `munmap`, `mprotect(PROT_NONE)`, замена `MAP_FIXED`, `mremap`
  (через `munmap_impl`), `unwind` и `drop_user_space`. `mprotect` не-PROT_NONE листа меняет
  только флаги (`set_user_leaf_flags`), не кадр: COW-лист сохраняет `COW_BIT` и остаётся
  RO в железе — write-fault позже делает `cow_copy_page`; очистить маркер или поставить
  WRITABLE общий кадр нельзя (`VmError::CowShared`).
- `drop_user_space`: освобождает листы через `release_leaf_frame` (с `cow_unref` для COW),
  затем PT/PD/PDPT/PML4 — по одному кадру промежуточного уровня строго **после** внутреннего
  цикла (ранний баг освобождал PD на каждый PT-entry и ловил double-free детектор).
- `map_mmio` маппит ядерное MMIO как `PRESENT|WRITABLE|NO_CACHE|NO_EXECUTE` в
  `virt = phys_to_virt(phys)` (конвенция: MMIO живёт в HHDM-окне, отдельного окна нет).
  Пользовательский `/dev/fb0` — отдельный случай: если boot запрограммировал PAT, строки
  scanout отображаются write-combined (`PAT` bit 7, без `NO_CACHE|WRITE_THROUGH`), потому что
  композитор пишет в них потоком. Ядерные MMIO-маппинги это не меняет.
- `load_cr3` — **единственное место записи CR3** (оба пути, tick и yield, идут через него).

### Куча (`heap.rs`)
- `IrqSafeAllocator` оборачивает `good_memory_allocator::SpinLockedAllocator`: внутренний лок
  galloc **не** глушит прерывания, а прерывание посреди аллокации при чужом irq-disabling
  спинлоке = дедлок. Обёртка маскирует IF на каждую операцию.
- Куча — фиксированный регион: `init()` маппит `HEAP_INITIAL_PAGES` страниц по `layout::heap_base()`
  (flags `PRESENT|WRITABLE|NO_EXECUTE`) и отдаёт аллокатору. Роста нет → OOM = null → alloc-error abort.
- Кап по RAM: если свободных кадров меньше, чем запрошено, `init()` капит кучу — четверть
  свободных кадров (минимум 8 MiB) остаётся PMM под user-страницы/COW/page tables, остальное
  уходит куче; при срабатывании капа пишется `[WARN] "Kernel heap capped"`. На конфигурации
  ≥1 GiB кап не срабатывает и куча полные 512 MiB.

## Важные константы

| Константа | Значение |
|---|---|
| Образ ядра (higher half) | `0xffffffff80000000` (`linker.ld`) |
| `KERNEL_STACK_REGION_BASE` | `0xFFFF_FE00_0000_0000`; слот на PID = 1 guard + 64 страниц |
| `USER_STACK_TOP` | `0x7000_8000_0000` (8 MiB, как Linux RLIMIT_STACK) |
| `USER_MMAP_BASE` | `0x2000_0000_0000` |
| Верхняя граница user VA | `0x0000_8000_0000_0000` (`USER_CANONICAL_LIMIT` в arch) |
| `HEAP_INITIAL_PAGES` | 512 MiB (нужно ≥1 GiB RAM; все раннеры дают `-m 1024M`; на меньшей RAM куча капится с `[WARN]`) |

## Зависимости

- **От:** `sync::spinlock::Spinlock`, Limine (`MemmapResponse`), `crate::HHDM_OFFSET` (lib.rs),
  крейт `x86_64` (paging, TLB), `arch::cpu` (контроль прерываний в куче).
- **На неё:** `boot.rs` (порядок init), `task` (стеки, fork/exit, COW-фолты), `arch::apic`/`acpi`
  (`map_mmio`), `arch::idt` (`virt_to_phys` для дампа стека), syscall-слой (`mem_sys`),
  драйверы (MMIO), `debug::unwind`.

## Грабли

- Куча не растёт: `HEAP_INITIAL_PAGES = 131072` (512 MiB) — жёсткий потолок
  `good_memory_allocator` (аллокатор не растит регион); `init()` капит его по
  фактической RAM и логирует `[WARN]`.
  Полный Debian-индекс (`ppkg update`) идёт стримингом и ограничен
  `pkg::deb::MAX_INDEX_STREAM_BYTES = 512 MiB` (единого буфера под декомпрессию
  больше нет; `MAX_INDEX_DECOMPRESSED = 96 MiB` остался только для вызывающих,
  которые декодируют индекс целиком), поэтому превышение даёт чистый
  `AptOpError::IndexTooLarge`, а не OOM-аборт; для полного индекса на малой RAM
  нужны меньший компонент/локальное зеркало или поднятые лимиты и `-m`.
- `fork_user_space_cow` требует, чтобы родительское адресное пространство было
  АКТИВНО в CR3: функция снимает WRITABLE с родительских PTE и делает полный
  `tlb::flush_all()`. Вызов из `fork_linux_process` идёт из syscall-контекста
  родителя, поэтому контракт выполняется; в debug-сборке это проверяется
  утверждением (`parent_pml4 == current_pml4_phys()`), а не только комментарием.
- Инвариант владения: кадр освобождается ровно один раз и только когда ни один PTE
  его больше не отображает. Любой новый путь, снимающий user-лист, обязан идти через
  `vmm::release_user_leaf`, а не через `vmm::unmap` + `pmm::free_frame`; `unmap` —
  сырой примитив «снять PTE без освобождения» для код-путей, которые владеют кадром
  сами (re-map флагов, unwind свежих кадров). Хост-свойство `cow_ownership` и
  in-QEMU routine'ы `cow::refcount accounting` / `cow::leaf release/re-flag`
  проверяют это на реальных структурах.
- `layout.rs` — единственный источник истины: `task::scheduler` и
  `task::process` уже вызывают `kernel_stack_for_pid`/`KERNEL_STACK_PAGES`/
  `USER_STACK_TOP`/`USER_STACK_PAGES`/`USER_MMAP_BASE`/`heap_base`.

### Разреженные диапазоны

`munmap_impl` под локом VM вызывает `release_user_range` в активном CR3. Отсутствующие
ветви пропускаются до границы 512 ГиБ, 1 ГиБ или 2 МиБ. Как и `release_user_leaf`,
обход пропускает huge pages; для присутствующих листьев общий `release_entry`
снимает PTE, сбрасывает TLB по адресу и лишь затем отпускает кадр. Гостевой тест
`sparse_range_release` проверяет границы, счётчик PMM и соседние листья.
