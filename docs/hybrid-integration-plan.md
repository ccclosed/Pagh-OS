Прочитал docs/ipc-spec.md и сверил его с текущим деревом (src/arch/x86_64/linux/{abi,mod,mem_sys,validate}.rs, src/task/{compat,fd,fd_alloc,process,scheduler}.rs, src/memory/{vmm,pmm,layout}.rs, src/memory/README.md). Ниже — план интеграции без кода и без worktree.

Статус: этапы S1–S5 реализованы (`src/ipc/abi.rs`, номера сисколлов + `page_flags_in`, публикация PML4 в `CompatState` через `src/task/space.rs`, `capture_user`/`CapturedRange` в `src/ipc/capture.rs`, объект схемы, `SYS_CALL`, блокирующий клиентский submit, namespace-префиксы и fmap в `src/ipc/scheme.rs`); следующие шаги — с п. 6.
0. Что именно требует спека (в двух словах)
Ядро хранит только SchemeId → слабая ссылка на процесс-владелец и у каждого fd — (scheme, number). Всё остальное — в userspace-сервере. Ключевые примитивы: SYS_SCHEME_CREATE, SYS_OPENAT, SYS_CALL, SYS_FMAP/FUNMAP, SYS_DMA_ALLOC, SYS_IRQ_SUBSCRIBE/ACK; ABI — плоские #[repr(C)] Sqe/Cqe/MapReq/DmaReq/IrqReq; zero-copy — через capture_user (пиннинг страниц клиента и временный маппинг в адресное пространство сервера), а долгоживущий shared-маппинг — через двухфазный fmap.
Главное отличие от вашего дерева: у вас нет долгоживущего объекта «процесс», нет адресного пространства как объекта, и нет схем/каналов — есть Linux-compat CompatState + FdTable + VFS.
1. Какие текущие структуры подходят, а что дописать
Понятие из спеки	Что есть сейчас	Вердикт
Process (владелец схемы, адресное пространство)	CompatState (src/task/compat.rs:34) в COMPAT_STATES по pid; Tcb (src/task/scheduler.rs:52) хранит только {pid, kernel_rsp, cr3}	Частично. Нет объекта с PML4/списком потоков/схем. cr3 живёт только в ready/stopped/pending-reap — этого хватает планировщику, но не для пина чужого адресного пространства
Scheme { id, owner, sq, cq, calls }	отсутствует	Нужно добавить — глобальный реестр схем + очереди SQE/CQE + slab CallState
Fd { object, number, flags }, FdObject::{Scheme,File,Dma,Irq}	FdTable (fd.rs:603) → FdSlots<OpenObject> (fd_alloc.rs), OpenObject (fd.rs:438): Console/Stdin/File/InetTcp/InetUdp/Pipe*/Socket/Memfd…	Хорошая основа. dup уже Arc::clone-семантика (FdTable::dup_clone), учёт «наименьший свободный ≥3» и FD_TABLE_LIMIT уже есть. Не хватает: вариантов Scheme/Channel/Dma/Irq, прав на fd и scheme-local number
PageTable/Mapper, PageSpan, Grant::borrow_fmap	vmm.rs: map/unmap/walk_pte/virt_to_phys/page_flags/release_user_leaf/set_user_leaf_flags/map_mmio, virt_to_phys_in(pml4,…); pmm: cow_ref/cow_unref/cow_refs; PTE-биты COW_BIT/RO_BIT/SHARED_BIT/MMIO_BIT/VT_RO_BIT	Подходит почти целиком. map/unmap/page_flags работают только с активным CR3 (PageTableWalker::root() — vmm.rs:142), а virt_to_phys_in умеет чужой PML4. Для capture этого достаточно (см. §3), но нужен page_flags_in
Syscall dispatcher	linux_dispatch (mod.rs:720) → гейт abi::is_supported (abi.rs:684, бинарный поиск по SUPPORTED_SYSCALLS, 170 шт.) → dispatch_supported (mod.rs:201); EXPECTED в #[cfg(test)] (abi.rs:720)	Точка расширения есть, но добавлять надо аккуратно: номер + ветка + обе таблицы + wd_sys_name
UserSlice/PageSpan, валидация args	validate.rs: USER_ADDR_MAX = 0x8000_0000_0000, PtrCheck, check_user_range, spanned_pages; mem_sys::populate_user_in/out (mem_sys.rs:1448/1462) — лениво подпирают страницы через handle_user_page_fault	Прямая база для capture, но сейчас это «скопировать/подпереть», а не «запинить и отдать серверу»
Event loop / poll на irq fd	epoll_sys, poll/select, pipe/socket readiness	Переиспользуемо для CQE-готовности и irq-fd; не хватает irq:-объекта и counted-ack
openat → схема → VFS	io_sys::sys_openat сразу идёт в VFS (resolve_path)	Нужен префиксный namespace-слой (scheme mount table) перед VFS
Передача fd	cmsg.rs уже реализует SCM_RIGHTS (dup в таблицу получателя, MSG_CMSG_CLOEXEC, EINVAL/ENOBUFS/EBADF)	Переиспользовать политику для Sqe.flags fd-passing
Что обязательно дописать (по возрастанию риска)
1. CompatState → «процесс»: добавить pml4 (или cr3) и, если нужен список потоков, ссылку на общий Process-объект. Это единственный способ из capture_user/fmap найти адресное пространство клиента по pid. Учитывать CLONE_VM и as_refs.rs: жизненный цикл PML4 уже охраняется cr3_referenced_by (ready/stopped/reap) — новый реестр не должен ослабить это правило.
2. FdTable: обернуть слот в FdEntry { obj, rights, flags } (или держать параллельную map rights), чтобы SYS_CALL проверял право «вызывать схему», а не только тип объекта. Добавить OpenObject::{Scheme, Channel, Dma, Irq}; number — scheme-local, в FdEntry.
3. Реестр схем: SCHEMES: Spinlock<BTreeMap<SchemeId, Weak<Scheme>>> + per-scheme sq/cq/calls. Очереди — IRQ-safe (sync::spinlock, инвариант «один CPU, спинлок маскирует IF»).
4. Каналы/ожидание CQE: Channel с Arc<Spinlock<…>> и списком ожидающих; блокирующее ожидание — по образцу io_sys/sock_wait (извлечь данные под локом → отпустить → yield_current → перехватить лок). Обязательно уважать COMPAT_STATES-инвариант: не держать реестр compat во время блокировки.
5. Namespace: таблица prefix → SchemeId и хук в sys_openat до resolve_path; SYS_SCHEME_CREATE регистрирует сервер.
2. Минимальный ABI-модуль первым шагом (сборку не ломает)
Создать src/ipc/ как отдельную подсистему (src/ipc/mod.rs, src/ipc/abi.rs, src/ipc/README.md), а не пихать в arch/.../abi.rs.
Почему так:
- arch/.../abi.rs — это именно Linux-ABI и Supported_Syscall_Set с жёстким EXPECTED; приватные SYS_SCHEME_* там смешают два разных контракта.
- ipc/abi.rs можно сделать core-only → подключить через #[path] в host-tests/src/lib.rs и покрыть свойством (как abi.rs, cmsg.rs, vt_mouse_abi.rs), не задевая ядро.
- AGENTS.md требует, чтобы новая подсистема документировала себя (src/ipc/README.md).
Содержимое первого коммита (только ABI + тесты, без syscall-веток и без объектов ядра):
- #[repr(C)] CallerCtx, Sqe, Cqe, MapReq, DmaReq, IrqReq ровно с полями из спеки (§4.2): Sqe{opcode,flags,tag,args[6],caller}, Cqe{tag,opcode,flags,result:i64,extra[2]}, MapReq{offset,len,prot,flags,addr_hint,out_addr}, и т.д.
- Константы opcode/flags/prot и приватный диапазон номеров syscall (например 0x5000+, выше Linux-максимума), чтобы не пересечься с nr::*; номера пока не добавлять в SUPPORTED_SYSCALLS.
- const-проверки size_of/align_of и reserved-поля (задел под версию ABI).
- Чистые функции decode_sqe/encode_cqe, проверка допустимых opcode/flags, отказ EINVAL на неизвестное — тег доверяет только ядро, поля caller и tag от user не принимаются (спека §4.7).
- Host-свойство pNN: round-trip SQE/CQE, размеры/выравнивание, неизвестный opcode → отказ, flags-маска, отсутствие паник на произвольных байтах.
- src/lib.rs: pub mod ipc;; host-tests/src/lib.rs: #[path] pub mod ipc_abi; + properties/pNN.rs.
Проверка после шага: все шесть гейтов зелёные; ничего в загрузке не меняется, syscall-гейт по-прежнему ENOSYS для новых номеров.
Второй коммит (тоже ещё без capture): abi::nr + обе таблицы (SUPPORTED_SYSCALLS и EXPECTED) + ветки dispatch_supported + wd_sys_name, реализующие SYS_SCHEME_CREATE/SYS_CALL как заглушки (ENOSYS/EINVAL) — это фиксирует контракт диспетчера, не включая функциональность.
3. capture_user на базе текущего VMM
Ключевое наблюдение: в обе стороны цель маппинга — вызывающий процесс (он же активный). При SYS_CALL активен сервер: чужие страницы клиента находятся через virt_to_phys_in(client_pml4, va), а мапятся в сервер через обычный vmm::map (активный CR3). При SYS_FMAP активен клиент: кадры сервера находятся через virt_to_phys_in(server_pml4, va), мапятся клиенту через vmm::map. То есть map_in(pml4, …) не обязателен для MVP — но page_flags_in(pml4, va) нужен (сейчас есть только virt_to_phys_in и page_flags по активному CR3).
Предлагаемая чистая/ядерная пара:
- src/ipc/pin.rs (или src/memory/pin.rs): чистая PinPlan — «страницы диапазона, размеры head/tail, bounce-страницы, флаги»; host-свойство на арифметику (переполнения, USER_ADDR_MAX, выравнивание).
- CapturedRange — ядерный RAII/release()-объект: список (client_va, frame, server_va, pinned, copied_head/tail), CopyInfo.
Алгоритм:
 1. Валидация: check_user_range + spanned_pages. Отказ EFAULT до любых побочных эффектов.
 2. Подпирание отсутствующих страниц: вызвать populate_user_in без удержания COMPAT_STATES (у функции это явное предусловие; инвариант §4 AGENTS — «извлечь, отпустить, блокирующий I/O, перехватить лок»).
 3. Резолв кадров клиента: virt_to_phys_in(client_pml4, page). Отвергать HUGE_PAGE (уже так делает virt_to_phys_in) и непокрытые страницы (EFAULT).
 4. Права: добавить page_flags_in(pml4, va); запрещать capture страниц PROT_NONE; для write-направления требовать writable. RO_BIT/COW_BIT — читать как есть.
 5. Пиннинг: для обычных RAM-кадров — pmm::cow_ref(frame) (это уже универсальный refcount, им же живут fork-COW, memfd и VT-поверхности). Для MMIO_BIT-кадров нельзя звать cow_ref/free_frame — это device-память; пиннинг = «заимствование на время вызова», освобождения нет.
 6. COW-нюанс: если страница помечена COW_BIT и клиент будет писать, зафиксируйте семантику заранее: либо capture read-only (серверу нельзя писать, пока не сделан cow_copy_page), либо принудительная приватизация через cow_copy_page до пина. Иначе сервер увидит не тот кадр, который потом изменит клиент. Для MVP проще: capture только read для COW/RO_BIT, write требовать на приватизированном листе.
 7. Маппинг в сервера: выделить VA в зарезервированном per-process «IPC-окне» (например, отдельный диапазон чуть ниже USER_ADDR_MAX, чтобы не пересечься с mmap-hint/стеком) и vmm::map(frame, server_va, leaf_flags | SHARED_BIT). SHARED_BIT здесь — маркер «кадр шарится, munmap не освобождает» (как у memfd, mem_sys.rs:452–527). TLB flush нужен только для активного (серверного) отображения — map это уже делает для активного CR3.
 8. Невыровненные голова/хвост: bounce-страница + копия байтов; в CopyInfo помнить, куда копировать назад при завершении (для направления «сервер пишет клиенту»).
 9. Лайфтайм: CallState в slab схемы держит CapturedRange между постановкой SQE и приходом CQE. На завершении (успех, ошибка, EINTR, смерть сервера/клиента) — один детерминированный release(): снять маппинги, сделать cow_unref только для реально запиненных RAM-кадров, не трогать MMIO. Не полагаться на Drop под спинлоком в no_std-пути; лучше явный вызов на всех ветках, как в release_user_leaf.
10. Безопасность: сервер не должен уметь подсунуть произвольный VA в ProvideMmap — ядро само ходит по PML4 сервера (virt_to_phys_in) и требует, чтобы page_count был покрыт и кадры принадлежали серверу; tag выдаёт только ядро; fd-passing — переиспользовать политику cmsg.rs (лимит числа fd, CLOEXEC, EBADF/ENOBUFS/EINVAL).
Где может понадобиться map_in: только для сценариев «ядро мапит в неактивного клиента» (например, асинхронная доставка mmap-ответа, DMA, интроспекция). Для MVP SYS_CALL/SYS_FMAP это не требуется; заложить в roadmap отдельным Mapper { root_pml4 } в vmm.rs, но не блокировать первый этап.
Тестирование (по правилам репозитория)
- Host: PinPlan — арифметика страниц/head-tail, переполнения, USER_ADDR_MAX, маски флагов; ABI round-trip.
- In-QEMU selftest (src/test.rs / selftest_lx): клиент делает mmap(MAP_ANONYMOUS), ядро capture’ит страницу в fake-сервер, сервер пишет через своё отображение — клиент видит байт; обратный write-back хвоста; COW/RO_BIT отказ; MMIO-кадр не освобождается; munmap при активном пине не роняет refcount; huge page отвергается.
- tools/check_safety.py: src/memory/vmm.rs уже под гейтом — любые новые unsafe { там обязаны иметь SAFETY: в пределах 6 строк; в новом src/ipc/pin.rs соблюдать тот же стиль добровольно.
Порядок работ (чтобы ничего не сломать)
1. src/ipc/abi.rs + src/ipc/README.md + host-свойство. Сборка/загрузка не меняются.
2. Номера syscall + обе таблицы abi.rs + заглушки в dispatch_supported; page_flags_in в vmm.rs (+ host-тест на маски битов, если удастся сделать чистую часть).
3. pml4 в CompatState/реестр процессов (найти адресное пространство клиента по pid); не ослабить as_refs.
4. capture_user/CapturedRange + in-QEMU selftest.
5. OpenObject::{Scheme,Channel,Dma,Irq} и FdEntry-права; SYS_SCHEME_CREATE/SYS_CALL (без fmap).
6. SYS_FMAP/FUNMAP (двухфазный ProvideMmap), затем IRQ/DMA.
Главные риски, которые стоит держать в голове: (а) map/unmap привязаны к активному CR3 — не «улучшайте» их вслепую, используйте virt_to_phys_in для чужого пространства; (б) refcount кадров уже перегружен под COW/memfd/VT — capture обязан вписаться в ту же дисциплину cow_ref/cow_unref и не освобождать MMIO; (в) любой блокирующий SYS_CALL не должен держать COMPAT_STATES; (г) новые syscall-номера — только вместе с SUPPORTED_SYSCALLS и EXPECTED, иначе тест abi.rs упадёт.
