# `src/task/` — планировщик, процессы, fd-таблица

Вытесняющий round-robin планировщик, контекст-свитчи на asm, создание ring-3 процессов,
загрузка Linux-бинарей, per-pid состояние совместимости и файловые дескрипторы.

Важно: **syscall-диспетчер и Linux compat layer живут не здесь** — в
`src/arch/x86_64/syscall.rs` и `src/arch/x86_64/linux/`. ELF-загрузчик — в `src/vfs/elf.rs`.
Все три являются основными контрагентами `task/`.

## Файлы

| Файл | Роль |
|---|---|
| `mod.rs` | Корень: реэкспорт субмодулей (`compat`, `fd`, `fd_alloc`, `fpu`, `process`, `scheduler`, `space`, `stack`, `stack_map`, `stat`, `switch`) |
| `scheduler.rs` | Round-Robin: `Tcb`, ready-queue, вытеснение по тику (`scheduler_tick_irq`), кооперативный yield, exit/reap, idle-задача, tripwire'ы повреждения фрейма; остановленное состояние — `STOPPED_TASKS` (pid → сохранённые rsp+cr3) и `STOP_REQUESTED` (обе точки requeue паркуют фрейм вместо ротации); на тике перед решением о requeue вызывается `signal::tick_action(current_rsp)` — доставка сигнала задаче, которая не заходит в syscall (`Kill` → drop + reap со своим cr3, `Park` → парковка, `Delivered` → фрейм перезаписан на месте) |
| `switch.rs` | Контекст-свитч на asm: раскладка сохранённого фрейма, `yield_switch()`, `irq32_stub`, `kernel_thread_trampoline`, `scheduler_exit_thread` |
| `process.rs` | Создание user-процессов: ring-3 стартовые фреймы, `create_user_process`, `run_linux_binary`, `exec_linux_image`, `fork_linux_process`, `spawn_linux_thread` |
| `compat.rs` | Per-pid реестр `CompatState` (`COMPAT_STATES`): fd-таблица, VM-состояние, TLS, tid/tgid/ppid/**pgid**, cwd, umask, rlimits, exit-коды, зомби (`EXITED_CHILDREN`), сигнальное состояние (pending/blocked/dispositions) и флаг **`tty_job`** — «терминал передан этому процессу как заданию» (терминальный SIGTTIN/SIGTTOU применяется только к job'ам; наследуется fork/clone) |
| `space.rs` | Чистая политика адресного пространства `Compat_Process` (гибридный IPC S3): что считается опубликованным PML4 и как его заменяют `fork`/`exec` или делят `CLONE_VM`-потоки; `core`-only, шарится в host-tests (P71) |
| `fd.rs` | Ядровая fd-таблица: `OpenObject` (консоль, файл, dir, pipes, сокеты, epoll, eventfd), `FdTable` с per-fd open/status flags (для `fdinfo`), `PipeEndpoint`, plumbing AF_UNIX-слушателей; `holds_read_end`/`holds_inet_tcp` — на каждой уступке CPU отвечают блокирующему чтению, жив ли ещё его дескриптор |
| `fd_alloc.rs` | Чистая bookkeeping fd-слотов (`FdSlots<T>`, `lowest_free_index`); core+alloc, шарится в host-tests |
| `fpu.rs` | FPU/SSE per-task: eager FXSAVE/FXRSTOR (`FxArea`, 512 B, align 64) |
| `stack.rs` | Чистый энкодер стартового стека System V + auxv (`build_initial_stack`, `AuxInputs`); хост-тестируемый |
| `stack_map.rs` | Эффектная половина: `map_initial_stack` маппит user-стек под user CR3 и копирует образ |

## Ключевые символы

- `scheduler`: `Tcb { pid, kernel_rsp, cr3, deferred }`, `spawn(tcb)`, `schedule()`, `requeue(tcb)`,
  `scheduler_tick_irq(rsp) -> rsp`, `scheduler_yield_switch(rsp, defer) -> rsp`,
  `kernel_thread_spawn(entry: fn())`, `yield_current()`, `exit_current() -> !`,
  `request_exit(pid)`, `next_pid()/current_pid()/set_current_pid()`, `ticks()/tick()`,
  `sleep_ticks(n)`, `check_frame(who, pid, rsp)`, `IDLE_PID=0`.
  Новый kernel thread получает `kernel_pml4_phys`, а не текущий временный CR3
  вызывающего. В IPC selftest сервер входит в тестовый user PML4 под
  `without_interrupts`, возвращается на kernel CR3 **до** sleep/exit и публикует
  `SERVER_DONE` только после этого; владелец ждёт завершения/reap потока, снимает
  compat-ссылку и освобождает PML4 один раз. Отдельная selftest-задача может владеть
  scratch PML4 и через sleep: тик сохраняет её CR3, но дочерние kernel-потоки его
  не наследуют. In-QEMU регрессия: `scheduler::kernel thread spawn uses kernel PML4`.
- `process`: `create_user_process(elf_data)`, `spawn_test_user_process()`,
  `run_linux_binary(path, argv, envp) -> Result<u64, RunError>`, `fork_linux_process(regs, clear_child_tid)`,
  `spawn_linux_thread(regs, user_rsp)`, `RunError::{ArgsTooLarge, NotFound, LoadFailed, StackFailed}`.
- `compat`: `CompatState`, `install_compat/remove_compat/with_current_compat`,
  `compat_pml4(pid)` (опубликованный PML4 клиента для гибридного IPC),
  `fork_current_compat/clone_current_compat`, `finish_compat_exit`, `reap_child/has_child`,
  `compat_is_raw(pid)`, `compat_lock_held()`, `thread_group_pids(tgid)` (снапшот живых
  тредов группы — источник `/proc/<pid>/task`, тот же набор, из которого `/proc/<pid>/status`
  считает `Threads`).
- `fd`: `OpenObject::{Console, Stdin, InetTcp, InetUdp, File, PipeRead/PipeWrite, Eventfd, Socket, UnixListener, UnixSocketUnbound, Epoll, Dir}`,
  `FdTable::{alloc, alloc_with_flags, get, close, dup, dup_min, dup_to, pipe, socketpair, set_cloexec, fdinfo_flags}`,
  `PipeEndpoint` c `PipeReadResult`/`PipeWriteResult`.
- `OpenObject::Dir` держит `Arc<VfsNode>` самого каталога вместе с путём и снимком
  детей: `dup`/`fork` сохраняют узел для `*at`-операций установщика. Его одно-компонентные
  обращения продолжают использовать открытый каталог после замены исходного имени.
- `socketpair(AF_UNIX, SOCK_SEQPACKET)` для канала ошибок `fork`/`exec` Rust:
  `write` публикует непустой пакет целиком (до 64 КиБ), `read` получает один
  пакет и отбрасывает хвост при коротком буфере. `SO_TYPE` возвращает 5.
  Ограничения: нет пустых пакетов, `MSG_TRUNC` и объединения нескольких iovec
  в один пакет для `readv`/`writev`. Блокирующий `read` пустого pipe возвращает
  `EINTR` при доставляемом сигнале (в частности, `SIGUSR1` от jobserver Cargo).
- `fpu`: `FxArea`, `area_for(pid)`, `save_if_user/restore_if_user`.
- `stack`: auxv-теги `at::*`, `build_initial_stack(...)`, `StackImage`. Для прямого
  запуска из ядра `arg_gate` допускает ≤256 аргументов и ≤4096 байт. Для `execve`
  `exec_gate` позволяет до 1024 элементов в каждом из argv и envp. Общий бюджет
  128 КиБ включает путь и все завершающие NUL, путь занимает до 4096 байт с NUL.
  Это позволяет Cargo передать rustc списки `--extern` и окружение сборки (P19).

## Как работает

POSIX-блокировками `fcntl` владеет таблица fd (`lock_owner`). При `CLONE_FILES`
владелец общий, при копировании таблицы у fork он новый, закрытие любого fd
того же inode снимает блокировки владельца, включая замену `dup2`/`dup3` и
`FD_CLOEXEC`. Drop таблицы снимает оставшиеся блокировки. Лок таблицы берётся
перед реестром блокировок; ожидание и чтение размера файла идут вне обоих.

### Планировщик
- Одно CPU, строгий Round-Robin. Глобальный `READY_QUEUE: Spinlock<VecDeque<Tcb>>`.
  Запущенная задача представлена только `CURRENT_PID` + RSP CPU; `Tcb` пересобирается
  из `current_rsp` каждый тик.
- `enqueue` проверяет уникальность PID и регистрирует фрейм под локом очереди.
  Только `Spawn` создаёт область FPU и увеличивает `processes`. Тик ставит
  текущую задачу в очередь до выбора следующей, `yield` сначала выбирает
  преемника. Оба пути используют `park_or_requeue` и `restore_task` (стек,
  FS.base, CR3, FPU, проверка фрейма). Восстановление idle выделено в `restore_idle`.
- `sleep_ticks` передаёт `defer=1` через RSI по SysV без изменения раскладки фрейма.
  Спящий поток остаётся в очереди с `deferred=true` до ближайшего IRQ таймера:
  `schedule` пропускает его, `stop`/`exit` и учёт CR3 по-прежнему видят его фрейм.
  При пустом наборе готовых задач CPU получает idle. После пробуждения поток
  повторно проверяет срок сна. `ready_count` исключает отложенные потоки, число
  живых задач в `/proc/loadavg` их учитывает.
- Linux-compat-состояние сознательно НЕ на `Tcb` — единственный источник правды `COMPAT_STATES`.
- Тик: LAPIC-таймер, вектор 32 (`irq32_stub`), `TICK_HZ=1000` (1 мс). От неё считаются
  `sleep_ticks`, таймауты futex, watchdog (зависший syscall ≥ 500 тиков = 5 c).
- **Загрузочный поток ≠ idle-задача.** До `halt_loop()` в `boot::kernel_main` текущий pid
  равен `IDLE_PID=0`, но стек принадлежит загрузочному потоку. Тик в этом окне трактует его
  как idle (`save_idle_rsp`) и уходит на всегда готовые shell/net-потоки — а загрузочный поток
  после этого не восстанавливается, потому что ready-queue никогда не пустеет. Поэтому тик
  **не должен** случаться до конца загрузки: `linux_dispatch` размаскирует IF только когда
  вызывающий передал ненулевой `reentry_allowed` — это делают оба входных стаба
  (`syscall_entry` через SFMASK и `int 0x80` через interrupt gate входят с замаскированной IF,
  поэтому решение принимается по ВЫЗЫВАЮЩЕМУ, а не по текущей IF: проверка текущей IF всегда
  видела бы ноль и не размаскировала бы ничего). Прямой вызов из boot-selftest'а передаёт 0 и
  оставляет IF как была.

### Контекст-свитч: один канонический 21-словный фрейм
Все три пути (spawn / кооперативный / вытесняющий) используют одну раскладку (low→high):
```
[rsp+0]     RFLAGS для popfq (IF=0)
[+8..+120]  r15..rax (15 GPR)
[+128] RIP  [+136] CS  [+144] RFLAGS  [+152] RSP  [+160] SS   (iretq-фрейм)
```
- Кооперативный: `yield_current` → `switch::yield_switch` (asm) → `scheduler_yield_switch`.
  Задача возвращается в очередь **между** сохранением фрейма и переключением стека
  (иначе clone-треды вечно висели в FUTEX_WAIT).
- Вытесняющий: `irq32_stub` (CPU уже пушнул iret-фрейм; стаб пушит 15 GPR + pushfq) →
  `scheduler_tick_irq`: реап минимум одной exit-задачи за тик, EOI, выбор следующего,
  `activate_task` (TSS RSP0 + зеркало syscall-стека + FS base: свой у compat-задачи,
  0 у задачи без compat-состояния), `vmm::load_cr3` (заодно TLB flush),
  FPU restore, возврат нового RSP.
- Long-mode грабля: `iretq` ВСЕГДА попает 5 слов даже ring0→ring0; синтетические 3-словные
  фреймы ловили фолт на guard-странице.
- Kernel-стек per-pid: `memory::layout::kernel_stack_for_pid(pid)` — 64 страницы + 1 guard.
- Exit: `exit_current` помечает `EXITING_PIDS`; следующий тик выкидывает задачу и ставит
  `PENDING_REAPS`; тик позже освобождает kernel-стек, приватный user PML4 (только при
  эксклюзивном владении — шареный CR3 = треды) и FPU-область. Реап отложен на тик,
  потому что дропающий тик исполняется НА стеке умирающей задачи.
- `request_exit(pid)` снимает готовую/остановленную задачу и передаёт реаперу **её**
  CR3, не CR3 убийцы. Удаление compat и снятие из очереди — без вытеснения: нельзя
  вернуть задачу в ring 3 после удаления её TLS. Активный CR3 и пространство,
  которое ещё держат ready/stopped/pending-reap задачи, реапер не освобождает.

### Ring 3
- `build_ring3_frame` пишет iretq-фрейм с user CS/SS (`user_code/user_data | 3`),
  RFLAGS `0x202`, entry RIP, user RSP; смену привилегии делает `iretq`.
- Ring 3 → ring 0 приходит через TSS RSP0 (`int 0x80`, таймер) или зеркало
  `SYSCALL_KERNEL_RSP` (`syscall` не переключает стек автоматически).

### Linux-процессы
- `run_linux_binary` → `exec_linux_image`: чтение файла, ELF-загрузка (`vfs::elf::ElfLoader::load_linux`,
  ET_EXEC и ET_DYN/static-PIE с bias), поиск интерпретатора (`/lib64/ld-linux-x86-64.so.2`
  с фоллбэком в merged-usr пути), маппинг стека через `stack_map::map_initial_stack`.
- `sys_clone` (в `arch/.../linux/process_sys.rs`) различает три формы: тред
  (`CLONE_VM|CLONE_THREAD` → общий CR3, `spawn_linux_thread`), fork (→
  `fork_linux_process`, COW через `vmm::fork_user_space_cow`, с eager-фоллбэком при
  huge pages) и vfork/`posix_spawn` (`CLONE_VM|CLONE_VFORK` без `CLONE_THREAD` → тот же
  COW-fork с явным `child_stack`, `process::vfork_linux_process`; родитель ждёт
  `execve`/выхода ребёнка через `scheduler::vfork_wait`, ребёнок будит его из
  `sys_execve` и reap-пути). Совместная память vfork намеренно заменена копией:
  `posix_spawn` передаёт статус через pipe, а не через общую память, поэтому копия
  ненаблюдаема и безопаснее. `CLONE_VM` без обоих `CLONE_THREAD`/`CLONE_VFORK` —
  по-прежнему ENOSYS.
- Зомби: `finish_compat_exit` кладёт детей в `EXITED_CHILDREN`; `sys_wait4` опрашивает
  `reap_child`, уступая между проверками. Удаление живого ребёнка и публикация
  exit-статуса выполняются без вытеснения (один CPU), иначе `wait4` мог бы вернуть
  ложный `ECHILD` в промежутке и оставить поздно опубликованного зомби.
  Уведомление родителя и уничтожение fd/VM идут уже вне этого короткого перехода.
  Регрессия: `e2e.py pagh-sh`, `examples/reap_probe.rs` — повторные spawn/wait и
  строгий `waitpid(-1, WNOHANG) == -1/ECHILD` из самого родителя.
- Треды: `clone_current_compat` регистрирует тред под его pid с общим `tgid` и общим
  `Arc`-ом сигнальной таблицы; `/proc/<pid>/task` (`src/vfs/procfs.rs`, срез 6) листает
  живые треды группы через `compat::thread_group_pids(tgid)`, а `task/<tid>` — это тот
  же VFS-объект, что `/proc/<tid>` (контракт `docs/procfs.md` §13).
- `CompatState.fds` — `Arc<Spinlock<FdTable>>`: `clone(CLONE_FILES)` разделяет
  таблицу, в том числе новые open/close и FD_CLOEXEC, а clone без этого бита и
  обычный fork копируют её. `close_range(CLOSE_RANGE_UNSHARE)` отделяет общую
  таблицу до установки флагов или закрытия fd. Exec сначала отделяет таблицу, затем применяет
  close-on-exec; выход одного потока не закрывает fd выживших. Порядок локов
  `COMPAT_STATES -> fds`; guarded `OpenObject` не выходит из замыкания, I/O/yield
  выполняются после отпускания обоих локов. Это не исправляет историческое
  отклонение dup/fork: offset обычного файла в **разных** таблицах пока копируется,
  а не разделяется через Linux open-file-description. In-QEMU регрессия —
  `task::CLONE_FILES shared table and private fork lifetime`.
- `vfork` (58) использует механизм `clone(CLONE_VM|CLONE_VFORK)` с сохранённым
  RSP родителя. Родитель ждёт exec/exit ребёнка, память на этом пути пока COW:
  изменения ребёнка до exec не видны родителю. `wait4` ищет детей по TGID,
  поэтому отдельный поток может собирать статус процесса.
- Адресное пространство (гибридный IPC S3): `CompatState.pml4` публикует физический
  PML4 процесса, `compat::compat_pml4(pid)` отдаёт его только для ненулевого
  выровненного неядерного адреса (иначе `None` — отказ, а не обход физического нуля).
  Слот заполняют `run_linux_binary`, `fork_current_compat` (свежий PML4 ребёнка),
  `clone_current_compat` (общий PML4 потока, сверенный с активным CR3) и
  `exec_linux_image` (PML4 нового образа). `Tcb.cr3` для поиска пространства по pid
  не годится: он живёт только в ready/stopped/pending-reap задачах. Окно сервера под
  временные IPC-отображения (`CompatState.ipc_window`, `IPC_WINDOW_BASE..IPC_WINDOW_END`,
  S4) делится `CLONE_VM`-потоками, копируется при fork и сбрасывается при exec.
- Креденшелы: `CompatState.creds` (шесть id, `Creds::ROOT` по умолчанию) — единственный
  владелец личности процесса; fork/clone наследуют, execve сохраняет (setuid-бинарей
  нет). Проверки прав — в syscall-слое (`arch/.../linux/cred.rs` +
  `io_sys`/`process_sys`/`signal`), не в VFS; контракт `docs/security-model.md`.

## Реализованные Linux syscall'ы (кратко)

Полный список — в `dispatch_supported` (`arch/x86_64/linux/mod.rs`):
I/O (read/write/writev, open/openat, lseek, rename, stat/fstat/newfstatat/statx, ioctl, poll/select, pipe,
getdents64, getcwd/chdir, dup/fcntl, socketpair), память (brk, mmap, munmap, mremap, mprotect),
сокеты AF_UNIX и AF_INET/6 (TCP/UDP), epoll/eventfd, время (clock_gettime, nanosleep,
gettimeofday), процессы (getpid/getppid/gettid, wait4, clone, execve, exit/exit_group,
futex WAIT/WAKE, arch_prctl, set_tid_address, robust list, prlimit64, umask, getrandom,
sched_yield, tgkill и др.).

## ELF-загрузчик — `src/vfs/elf.rs`

Используется `task::process`. Валидирует ELF64/LSB/`EM_X86_64`, отвергает user VA ≥
`USER_ADDR_MAX = 0x0000_8000_0000_0000`, маппит `PT_LOAD` в свежий user PML4
(высшая половина ядра — по ссылке). Два входа: `ElfLoader::load` (нативный, только `ET_EXEC`)
и `ElfLoader::load_linux` (+ static-PIE через `vfs::elf_classify::{classify_elf, choose_bias}`).
`map_interpreter` резервирует PT_INTERP на `INTERP_BASE = 0x0000_7000_0000_0000`.

## Константы

| Константа | Значение |
|---|---|
| `IDLE_PID` | 0 (boot/main-поток, всегда runnable) |
| `FIRST_DYNAMIC_FD` | 3 (0/1/2 — stdin/консоль/консоль) |
| `PIPE_CAPACITY` | 64 KiB |
| FXSAVE | 512 B, align 64, `FCW_INIT=0x037F`, `MXCSR_INIT=0x1F80`, eager-политика |
| `cwd`/`umask` по умолчанию | `/mnt`, `0o022` |

## Грабли

- `COMPAT_STATES` спинлок **нереентерабелен**: замыкания `with_current_compat` не должны
  блокироваться на device I/O и не должны реэнтерить реестр; page-fault-обработчик
  проверяет `compat_lock_held()` — «внутри ли замыкания ЭТА задача», а не «глубина > 0
  на CPU» (учёт `compat_guard::CompatEntry` хранит pid владельца и его глубину), чтобы
  не дедлокнуться: `epoll_wait`→`poll_fd` уже держит реестр, поэтому signalfd-ветка
  читает `sig_pending`/`sig_blocked` из уже захваченного `CompatState`, а не зовёт
  `signalfd_readable()` (тот теперь debug-assert'ит, что реестр не удерживается).
  Голый счётчик глубины был дефектом: тик, вытеснивший задачу между `enter` и `lock()`
  или между снятием guard'а и `exit` (IF уже восстановлен, лок уже свободен), оставлял
  глубину >0, пока CPU исполнял ДРУГУЮ задачу: её законный ленивый отказ отвергался
  (SIGSEGV), а kill-путь сбрасывал чужую глубину — возобновившийся владелец вычитал из
  нуля (underflow) и отравлял guard для всех последующих отказов. Kill-путь исключений (#PF/#GP/синхронные)
  отвечает `compat_exists_for_exit` без входа в реестр, а `abandon_held_registry`
  аварийно отпускает лок **только у настоящего владельца** учёта, прежде чем завершить
  задачу.
- **fd-таблица ограничена `NOFILE_MAX`/`FD_TABLE_LIMIT` = 1024** (см. `SECURITY.md`):
  `dup2`/`dup3` отвергают `newfd >= предела` с `EBADF`, `fcntl(F_DUPFD/F_DUPFD_CLOEXEC)` —
  `EINVAL` до аллокации; `FdSlots::alloc`/`try_alloc`/`try_set` независимо не дают вектору
  вырасти за предел (`EMFILE`), поэтому `open`/`pipe`/`socketpair` на полной таблице
  возвращают `EMFILE`, а `pipe` освобождает первый конец, если второй не помещается.
- **Координаты байтового потока в `PipeState` — одна шкала, и двигают её ОБА
  пути записи.** `written_total` — координата, в которой `write_scm` регистрирует
  `SCM_RIGHTS`; `read_total` — сколько байт потока уже потреблено, и `read_scm`
  выбрасывает cmsg с `pos < read_total` как «пройденную» (семантика `read(2)`,
  который ancillary data не принимает). Поэтому `PipeEndpoint::write` обязан
  двигать `written_total` ровно так же, как `write_scm`: без этого первое
  `sendmsg` с fd после любой обычной записи получает `pos = 0`, fd молча
  теряется, а `recvmsg` возвращает данные без cmsg. Именно так `SHM_OFFER`
  терял memfd (`hello`/`create` уходят `write(2)`, memfd — следующим
  `sendmsg`), клиент получал `EPIPE`, а окно навсегда оставалось с
  плейсхолдером; same-process selftest этого не видел, потому что весь его
  трафик идёт через `sendmsg`/`recvmsg`. Регрессия —
  `desktop-b::SCM_RIGHTS after plain write (SHM_OFFER shape)`.
- `spawn`/`requeue` дропают дубликат уже стоящего в очереди pid (лог `[SCHED] DOUBLE ENQUEUE`).
- `setup_task_kernel_stack` перепрограммирует единственный глобальный слот RSP0/syscall-стека —
  fork/clone обязаны вернуть его на РОДИТЕЛЯ перед возвратом.
- CR3-чувствительные шаги запуска — внутри `without_interrupts` (тик, увидевший чужой CR3,
  ломает планирование); ext2-чтения до guard'а, потому что могут блокироваться.
- Файл exec/interpreter ограничен общим с загрузчиком `elf_classify::MAX_IMAGE_BYTES`
  (320 МиБ, включая ~258-МиБ OpenCode Linux/musl). С 32 МиБ снимок
  `ImageBytes` сначала запрашивает непрерывные кадры PMM через HHDM: повторный
  exec не зависит от фрагментации кучи. Запасной путь — `try_reserve_exact`;
  сумма `PT_LOAD` проверяется до создания PML4. Короткое чтение — ошибка.
  Снимок живёт до освобождения последнего региона или вытеснения из кэша ext2.
  Страницы Linux ELF создаются по обращению; стек по-прежнему выделяется целиком.
- futex-очереди — тикетные, кооперативные, ключ `(pml4_phys, uaddr)`.
