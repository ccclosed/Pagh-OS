# `ipc/` — гибридный IPC (kernel ↔ userspace-схемы)

Этапы **S2–S5d**: ABI и чистая валидация из S1 подключены к диспетчеру
сисколлов, обход чужого PML4 получил `memory::vmm::page_flags_in`,
`CompatState` публикует PML4 клиента (`task::space`, `compat::compat_pml4`),
`capture::capture_user` пинит и временно мапит диапазон клиента в адресное
пространство сервера, `scheme.rs` добавил объект схемы, реестр
`SchemeId → Weak<Scheme>`, `OpenObject::Scheme`, реальные `SYS_SCHEME_CREATE`
и `SYS_CALL` (доставка SQE серверу, захват payload, ответ CQE клиенту,
блокирующий клиентский submit), а также namespace-префиксы и долгоживущий
fmap. Реестр схем полноценно работает через гибридный IPC; следующие шаги —
`docs/hybrid-integration-plan.md`.

## Что лежит

| Файл | Содержимое |
|---|---|
| `mod.rs` | `pub mod abi;` + реэкспорт |
| `abi.rs` | `#[repr(C)]` структуры, константы, кодек и валидаторы |
| `pin.rs` | `core`-only план страниц/head/tail и политика прав листа (S4) |
| `window.rs` | first-fit аллокатор VA IPC-окна сервера (S4) |
| `capture.rs` | ядерный `capture_user`/`CapturedRange`: populate, пиннинг, bounce, release (S4) |
| `scheme.rs` | объект `Scheme`, реестр, очереди SQE/CQE, `SYS_SCHEME_CREATE`, `SYS_CALL`, namespace и fmap (S5a–S5d) |

`abi.rs` — `core`-only модуль без аллокаций и без разыменования пользовательских
указателей. Он общий с крейтом `host-tests` (подключается через `#[path]`), поэтому
любая ядерная зависимость здесь сломала бы host-сборку.

## ABI

Плоские little-endian записи (см. `docs/ipc-spec.md` §4.2):

| Тип | Размер | Поля |
|---|---|---|
| `CallerCtx` | 16 | `pid`, `uid`, `gid`, `_pad` |
| `Sqe` | 72 | `opcode:u16`, `flags:u16`, `tag:u32`, `args:[u64;6]`, `caller:CallerCtx` |
| `Cqe` | 32 | `tag:u32`, `opcode:u16`, `flags:u16`, `result:i64`, `extra:[u64;2]` |
| `MapReq` | 40 | `offset`, `len`, `prot`, `flags`, `addr_hint`, `out_addr` |
| `DmaReq` | 40 | `len`, `align`, `cache`, `out_virt`, `out_phys` (20..24 — паддинг) |
| `IrqReq` | 24 | `irq`, `flags`, `out_fd`, `out_count` |

Размеры и выравнивание закреплены `const _: () = assert!(…)` в `abi.rs` и
повторно проверяются host-свойством P69: смена типа или порядка поля не пройдёт
молча.

## Доверие и валидация

* `decode_sqe` **обнуляет** `tag` и `caller`: пользовательские значения этих
  полей не принимаются (спека §4.7). Ядро заполняет их через `bind_caller` уже
  после выделения слота и определения личности вызывающего.
* Неизвестный опкод (`sqe_opcode_known`/`cqe_opcode_known`), неизвестный бит
  `flags`, `prot`, `MAP_*`, `cache` или `IRQ_*` — это `EINVAL` (`-22`), а не
  «пропустим и посмотрим». `validate_*` — чистые функции без побочных эффектов.
* `DmaReq.align == 0` означает выравнивание по умолчанию; иначе значение обязано
  быть степенью двойки.
* Кодек никогда не паникует на произвольных байтах: неверная длина даёт
  `EINVAL`, индексация выполняется только после проверки длины.

## Номера сисколлов

`SYS_SCHEME_CREATE`/`SYS_OPENAT`/`SYS_CALL`/`SYS_FMAP`/`SYS_FUNMAP`/
`SYS_DMA_ALLOC`/`SYS_IRQ_SUBSCRIBE`/`SYS_IRQ_ACK` занимают приватный диапазон
`0x5000+` (выше Linux `nr::*`). На этапе S2 они уже входят в
`abi::SUPPORTED_SYSCALLS` и независимый `EXPECTED`-литерал, а `dispatch_supported`
имеет по ветке на каждый номер; все ветки пока возвращают `-ENOSYS`. Значения
продублированы в `arch/x86_64/linux/abi.rs::nr` литералами (этот файл общий с
`host-tests` и не может зависеть от `crate::ipc`).

## Адресное пространство клиента (S3)

`CompatState.pml4` хранит физический PML4 процесса, а `compat::compat_pml4(pid)`
— единственный читатель для IPC: `Tcb.cr3` в обработчике сисколла недоступен
(он живёт только в ready/stopped/pending-reap задачах). Слот заполняют четыре
перехода: запуск образа, `fork` (свежий PML4 ребёнка), `CLONE_VM`-поток
(общий PML4, сверенный с активным CR3) и `execve` (PML4 нового образа).
Публикуется только ненулевой выровненный неядерный адрес; всё остальное
`compat_pml4` отвергает, чтобы `capture_user` не пошёл по физическому нулю.
Политика — `src/task/space.rs` (host-свойство P71), реестр — `src/task/compat.rs`.

## Захват диапазона (S4)

`capture::capture_user(client_pid, start, len, access)` находит PML4 клиента через
`compat_pml4`, подпирает отсутствующие ленивые страницы его `brk`/анонимных `mmap`
(временное переключение CR3 на PML4 клиента), проверяет присутствие и права листа
и пиннит RAM-кадры через `memory::pin`: `pmm::free_frame` откладывает возврат
запиненного кадра в битмап до последнего `unpin_frame`, поэтому `munmap`/exit
клиента во время вызова не освобождают память под сервером и не теряют её.

Страницы мапятся в окно сервера (`CompatState.ipc_window`,
`IPC_WINDOW_BASE..IPC_WINDOW_END`) с маркером `vmm::IPC_BIT`; невыровненные
голова/хвост идут через bounce-страницу, которая копируется обратно при записи.
`CapturedRange::release` снимает отображения, копирует хвосты, отпускает пинны и
возвращает VA в окно. `IPC_BIT` заставляет fork/exec-клонирование не наследовать
временное отображение, а снос адресного пространства сервера отпускает пинн, но
никогда не освобождает кадр клиента сам. Контракт S4: диапазон освобождается
ровно один раз до конца обработки вызова, клиент жив; владение вызовом возьмёт на
себя `CallState` следующего этапа.

## Схемы (S5a)

`scheme::create(owner)` регистрирует схему по `SchemeId` и возвращает
`Arc<Scheme>`; реестр держит `Weak`, поэтому время жизни определяет
capability-fd (`OpenObject::Scheme`), а не глобальная таблица.
`SYS_SCHEME_CREATE(flags, out_scheme_id)` создаёт схему текущего процесса,
кладёт fd в `FdTable` и пишет id в пользовательский `out` (0 — не писать).
Ненулевые `flags` и невалидный `out` отвергаются; при ошибке записи fd
откатывается.

## Вызовы (S5b–S5c)

`scheme::submit` назначает tag и `caller` и ставит SQE в очередь.
`SYS_CALL(fd, sqe*, cqe*, flags, meta*)`:

* `flags == 0` — сервер забирает SQE: `recv` захватывает payload и CQE-слот
  клиента в адресное пространство сервера, `args[1]` становится серверным
  указателем;
* `CALL_FLAG_RESPOND` — `respond` пишет CQE в захваченный слот, освобождает
  оба захвата и отмечает tag готовым;
* `CALL_FLAG_SUBMIT` — клиент отправляет SQE (`sqe*` входной) и блокируется в
  `submit_and_wait`, пока tag не станет готовым; слот CQE захватывается
  сервером в `recv`, потому что маппинг обязан жить в его адресном
  пространстве.

Направление задаёт опкод: `READ` — сервер пишет клиенту (release копирует
обратно), `WRITE` — сервер читает. Пустая очередь — `EAGAIN`, неизвестный tag
— `EINVAL`.

## Namespace и fmap (S5d)

`SYS_SCHEME_CREATE` с `SCHEME_CREATE_BIND` привязывает имя (`[A-Za-z0-9_-]{1,64}`)
в namespace (`name → SchemeId`, запись не держит схему). `SYS_OPENAT` с путём
`<name>:<number>[/…]` находит схему и возвращает `OpenObject::SchemeLocal
{ scheme, number }`; неизвестный префикс уходит в обычный VFS-`openat`.

`SYS_CALL` с `SQE_OP_MMAP_PREP` (`args[1]` = байты, `args[2]` = prot) резервирует
fmap-вызов. Сервер отвечает `CQE_OP_PROVIDE_MMAP`, где `extra[0]` — его VA; ядро
мапит эти кадры в IPC-окно клиента как `SHARED_BIT`-листья (MMIO-кадры не
пиннятся и не освобождаются) и возвращает клиентский VA в `result`. `munmap`
этого диапазона снимает PTE и отпускает взятую ссылку, но никогда не освобождает
кадр сервера: его отображение в сервере остаётся.

## Проверка

* Host-свойство `host-tests/src/properties/p69.rs`: round-trip SQE/CQE и
  Map/Dma/Irq, размеры/выравнивание, отказ на неизвестных опкодах и флагах,
  отсутствие паник на произвольных байтах.
* Host-свойство `host-tests/src/properties/p70.rs`: чистая часть обхода
  таблиц страниц (`memory/pte_walk.rs`), на которой стоит
  `memory::vmm::page_flags_in` — уровень листа 4 КиБ/2 МиБ/1 ГиБ, границы
  страницы и `AND`-семантика флагов.
* Host-свойство `host-tests/src/properties/p71.rs`: политика адресного
  пространства (`task/space.rs`) — публикация только ненулевого выровненного
  PML4, fork/exec заменяют слот свежим адресом, `CLONE_VM`-поток делит ровно
  активный PML4 создателя.
* Host-свойство `host-tests/src/properties/p72.rs`: план захвата (разбиение
  диапазона, head/tail, сумма байт, отсутствие паник) и матрица прав листа
  (`huge`/COW/RO/MMIO/направление).
* Host-свойство `host-tests/src/properties/p73.rs`: first-fit аллокатор
  IPC-окна против постраничной модели, выравнивание, слияние соседей, отказ на
  двойном освобождении и отсутствие утечки.
* Host-свойство `host-tests/src/properties/p74.rs`: учёт пиннинга — освобождение
  откладывается, пока есть пинны, и происходит ровно один раз.
* In-QEMU рутина `ipc: scheme registry and SYS_SCHEME_CREATE (S5a)`: fd
  является capability схемы, реестр находит id, закрытие fd уничтожает схему,
  а неизвестные флаги и плохой `out`-указатель отвергаются с откатом fd.
* In-QEMU рутина `ipc: SQE/CQE round trip through a scheme (S5b)`: `SYS_CALL`
  доставляет SQE серверу, payload захватывается в серверное окно, CQE
  попадает в слот клиента, а `READ` копирует серверную запись обратно клиенту;
  пинны отпускаются.
* In-QEMU рутина `ipc: client SYS_CALL waits for the server response (S5c)`:
  клиентский `submit_and_wait` блокируется, поток-сервер в другом адресном
  пространстве принимает вызов, пишет payload и отвечает; клиент видит запись
  и CQE в своём слоте.
* In-QEMU рутины `ipc: namespace prefix routes NAME:NUMBER to a scheme (S5d)` и
  `ipc: fmap shares server pages into the client (S5d)`: привязка/резолв имени,
  `SchemeLocal`-дескриптор, откат на VFS, маппинг кадров сервера клиенту,
  двусторонняя видимость записи и `munmap` без освобождения серверного кадра.
* In-QEMU `selftest`: рутина `ipc: CompatState publishes the client PML4 (S3)`
  проверяет публикацию, отказ на невыровненном/ядерном адресе и наследование
  fork/clone; рутина `ipc: capture_user pins, maps and releases a client range
  (S4)` проверяет выровненное чтение, bounce head/tail с копией обратно при
  записи, подпирание ленивой страницы, `munmap` под пинном и COW-политику на
  живых таблицах страниц. Реестра схем и вызовов по-прежнему нет: заглушки
  возвращают `-ENOSYS`.
