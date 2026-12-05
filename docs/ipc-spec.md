Redox: ядро ↔ userspace-схемы, разбор по коду
Ниже — привязка к текущему дереву (85743b65, master). Важно: «схема» в Redox — это не модуль ядра, а userspace-процесс, владеющий файловым пространством имён. Ядро знает только про SchemeId → Weak<Context> и про то, что у файла есть (scheme_ref, number).
Ключевые файлы:
Компонент	Файл
Проксирование вызовов в userspace-схему	src/scheme/user.rs
Реестр схем и scheme: root	src/scheme/mod.rs
openat, dup, close, fmap	src/syscall/fs.rs, src/syscall/mod.rs
memory: (MMIO/DMA/трансляция адресов)	src/scheme/memory.rs
irq:	src/scheme/irq.rs, src/arch/x86_shared/interrupt/irq.rs
ABI сообщений	syscall/src/schemev2.rs
1. Схемы, VFS-маршрутизация и IPC
1.1. Что такое схема в ядре
Ядро не парсит net: или display:. Имя net: — это привязка в namespace-демоне (userspace). Ядро различает только:
// src/context/file.rs
pub struct FileDescription {
    pub scheme_ref: KernelSchemeRef, // Weak<UserInner> / Global / SchemeMgr
    pub number: usize,               // идентификатор файла внутри схемы
    pub flags: u32,
    pub internal_flags: InternalFlags,
}
То есть путь net:tcp/... резолвится так:
1. Клиент делает openat(ns_fd, "net:tcp/...").
2. Ядро вызывает kopenat у схемы, которой принадлежит ns_fd (обычно это namespace-сервер).
3. Namespace-сервер видит префикс net:, находит у себя ранее сохранённый fd схемы net, вызывает openat(net_fd, "tcp/...") и возвращает клиенту fd через SendFd/RespondWithFd.
4. Дальше клиент делает read/write/fmap уже на fd схемы net; ядро больше не участвует в разборе имён.
Поэтому file:, display:, net: — это не глобальные схемы ядра. Глобальные схемы ядра перечислены в ALL_KERNEL_SCHEMES: debug, event, memory, pipe, serio, irq, time, sys, proc, acpi, scheme.
1.2. Регистрация userspace-схемы
Схема создаётся через capability scheme: (внутри — SchemeCreationCapability, fd 0). Нужен root, потому что это создаёт новую точку монтирования в глобальном пространстве схем:
// userspace, libredox-подобный код
let root = File::open("scheme:")?;                 // SYS_OPENAT на глобальную схему SchemeList
let cap  = dup(&root, b"create-scheme")?;          // SYS_DUP_INTO с payload

// В ядре: SchemeList::kdup()
//   проверяет uid == 0
//   читает ровно b"create-scheme"
//   self.insert(context, token) -> SchemeId
//   возвращает OpenResult::SchemeLocal(scheme_id)
Ядро создаёт UserInner и кладёт в глобальную таблицу handles: BTreeMap<SchemeId, Handle>:
// src/scheme/mod.rs, упрощённо
pub struct UserInner {
    context: Weak<Context>,       // процесс-обработчик
    scheme_id: SchemeId,
    todo: WaitQueue<Sqe>,         // очередь запросов kernel -> server
    states: Mutex<Slab<State>>,   // tag -> состояние вызова
    next_id: AtomicU32,
}

enum State {
    Placeholder,
    Waiting { context: Weak<Context>, fds: Vec<Arc<LockedFileDescription>>, canceling: bool },
    Responded(Response),
    Fmap(Weak<Context>),
}
Привязка имени — уже политика namespace-демона:
// псевдокод: отправить fd схемы в nsd
send_fd(ns_fd, "net", cap.as_raw_fd())?;
Ядро при этом передаёт только fd — это аналог SCM_RIGHTS, реализованный через SqeOpcode::SendFd / CqeOpcode::ObtainFd.
1.3. Как ядро проксирует open/read/write/dup/close/fmap
Каждый syscall сначала находит FileDescription по fd, затем вызывает метод KernelScheme:
// src/syscall/fs.rs
fn file_op_generic<T>(
    fd: FileHandle,
    token: &mut CleanLockToken,
    op: impl FnOnce(&dyn KernelScheme, usize, &mut CleanLockToken) -> Result<T>,
) -> Result<T> {
    let (desc, scheme) = with_current_ctx(token, |context, token| {
        let file = context.get_file(fd, token).ok_or(Error::new(EBADF))?;
        let desc = file.description.read(token.token());
        Ok(((desc.number, desc.flags), desc.scheme_ref.upgrade()?))
    })?;
    ...
}
Соответствие вызовов:
Syscall	Метод KernelScheme	Что делает UserScheme
SYS_OPENAT_INTO2	kopenat	SQE Opcode::OpenAt, ждёт CQE
SYS_READ	kreadoff	SQE Opcode::Read, буфер клиента шарится в адресное пространство сервера
SYS_WRITE	kwriteoff	SQE Opcode::Write
SYS_DUP_INTO с пустым payload	—	просто Arc::clone(description), IPC нет
SYS_DUP_INTO с payload	kdup	SQE Opcode::Dup
SYS_CLOSE	close/Drop	SQE Opcode::Close только когда уничтожена последняя Arc
SYS_FMAP	kfmap	SQE Opcode::MmapPrep, ответ ProvideMmap
SYS_FEVENT	fevent	SQE Opcode::Fevent
SYS_CALL	kcall	SQE Opcode::Call, произвольный протокол
Пример реального проксирования openat:
// src/scheme/user.rs
fn kopenat(&self, file: usize, path: StrOrBytes, flags: usize,
           fcntl_flags: u32, ctx: CallerCtx,
           token: &mut CleanLockToken) -> Result<OpenResult> {
    // path копируется в хвост служебной страницы, а не в кучу ядра
    let mut address = self.inner.copy_and_capture_tail(path.as_bytes(), token)?;

    let result = self.inner.call(
        ctx,
        Vec::new(),
        Opcode::OpenAt,
        [file, address.base(), address.len(), flags, fcntl_flags as _],
        address.span(),
        token,
        DEF_ALLOW_DIRECT_SWITCH,
    );

    address.release(token)?;

    match result? {
        Response::Regular(res, fl, _) => Ok(OpenResult::SchemeLocal(res?, fl)),
        Response::File(fd) => Ok(OpenResult::External(fd)),
    }
}
SYS_DUP_INTO без payload вообще не ходит в сервер:
// src/syscall/fs.rs
fn duplicate_file(file: FileDescriptor, user_buf: UserSliceRo, ...) -> Result<FileDescriptor> {
    if user_buf.is_empty() {
        return Ok(FileDescriptor { description: Arc::clone(&file.description) });
    }
    // иначе -> scheme.kdup(...) -> Opcode::Dup
}
close — аналогично, только при последней ссылке:
// src/context/file.rs
if let Ok(file) = Arc::try_unwrap(self.description).map(RwLock::into_inner) {
    file.try_close(token)?; // внутри -> scheme.close(number)
}
Это важная оптимизация: dup, close, fcntl в основном не порождают IPC.
1.4. Packet vs Sqe/Cqe
Исторический redox_scheme::Packet (v1) — один плоский #[repr(C)]-пакет:
#[repr(C)]
pub struct Packet {
    pub id: u64,          // tag запроса
    pub pid: u32,
    pub uid: u32,
    pub gid: u32,
    pub fd: usize,        // scheme-local номер файла
    pub flags: u16,
    pub mode: u16,
    pub path: [u8; 4096],
    pub data: [u8; 4096],
}
В текущем master это заменено на schemev2: SQE на запрос и CQE на ответ, без фиксированных путей/данных — данные передаются указателями на захваченные страницы.
// syscall/src/schemev2.rs
#[repr(C)]
pub struct Sqe {
    pub opcode: u8,
    pub sqe_flags: SqeFlags,   // ONEWAY, MULTIPLE_IDS
    pub _rsvd: u16,
    pub tag: u32,              // индекс в Slab состояний ядра
    pub args: [u64; 6],        // fd, ptr, len, offset, flags...
    pub caller: u64,
}

#[repr(C)]
pub struct Cqe {
    pub flags: u8,             // CqeOpcode: RespondRegular / RespondWithFd / ...
    pub extra_raw: [u8; 3],
    pub tag: u32,
    pub result: u64,
}
Ключевой момент: Sqe.args содержит userspace-виртуальные адреса. Ядро не копирует буфер в промежуточную очередь; capture_user() закрепляет страницы клиента и временно маппит их в адресное пространство сервера. Копируются только невыровненные голова/хвост страниц (CopyInfo в CaptureGuard). Это уже zero-copy на уровне syscall payload.
1.5. Event loop сервера
Сервер не «читает сообщения» через read по одному. Есть один мультиплексирующий вызов SYS_CALL с metadata:
[verb = 0, num_cqe_to_write, num_sqe_to_read]
Он сначала разбирает CQE (ответы на прошлые запросы), затем отдаёт SQE:
// src/scheme/mod.rs, SchemeList::kcall
if flags.contains(CallFlags::WRITE) {
    let num_wrote = inner.write(cqe_buf, token)? / size_of::<Cqe>();
    wrote_all = num_wrote == num_write;
}
if wrote_all && flags.contains(CallFlags::READ) {
    let num_read = inner.read(sqe_buf, flags, token)? / size_of::<Sqe>();
}
Идиоматичный цикл обработчика:
// userspace, псевдокод на основе redox_scheme
let mut sq = [Sqe::default(); 64];
let mut cq = [Cqe::default(); 64];

loop {
    let n = scheme.call(
        &[],                        // без fd
        buf,                        // общий буфер под CQE+SQE
        CallFlags::READ | CallFlags::WRITE,
        &[0, 0, sq.len() as u64],   // [verb, write_cqes, read_sqes]
    )?;

    // 1. обработать CQE, которые сервер сам сгенерировал асинхронно
    for cqe in &cq[..written] {
        match cqe.opcode()? {
            CqeOpcode::SendFevent => event::trigger(...),
            CqeOpcode::ProvideMmap => { /* ядро уже сделало mapping */ }
            _ => {}
        }
    }

    // 2. обработать новые SQE
    for sqe in &sq[..read] {
        let tag = sqe.tag;
        let res = match Opcode::try_from_raw(sqe.opcode).unwrap() {
            Opcode::OpenAt => {
                let path = unsafe {
                    slice::from_raw_parts(sqe.args[1] as *const u8, sqe.args[2] as usize)
                };
                state.open(path, sqe.args[3] as usize)
            }
            Opcode::Read => state.read(sqe.args[0], sqe.args[1], sqe.args[2]),
            Opcode::Write => state.write(sqe.args[0], sqe.args[1], sqe.args[2]),
            Opcode::Close => state.close(sqe.args[0]),
            Opcode::Dup => state.dup(sqe.args[0]),
            Opcode::MmapPrep => state.mmap_prep(sqe.args[0], sqe.args[1], sqe.args[2]),
            _ => Err(Error::new(ENOSYS)),
        };
        cq.push(Cqe::respond_regular(tag, res));
    }

    // 3. отправить CQE обратно одним write
    scheme.write_cqes(&cq[..cq_len])?;
}
Реально redox_scheme скрывает это за Scheme::next_request() / Request::respond(), но семантика именно такая: один syscall SYS_CALL = drain CQ + fetch SQ.
Ядро при отправке SQE блокирует вызывающий поток:
// src/scheme/user.rs, call_inner
states[sqe.tag as usize] = State::Waiting {
    context: Arc::downgrade(&current_context),
    fds,
    canceling: false,
};
self.todo.send(sqe, token);
// -> блокировка до response.respond() -> wakeup_context()
Причём есть DEF_ALLOW_DIRECT_SWITCH = true: если сервер уже готов, ядро может передать ему timeslice напрямую, не ставя клиента в общую очередь планировщика. Это не меняет семантику — клиент всё равно блокируется до CQE.
2. Проброс железа в Ring 3: MMIO, DMA, IRQ
2.1. MMIO через memory:physical
Драйвер открывает специальный файл схемы memory: с суффиксами кэширования:
// userspace, драйвер
let mmio = File::open("memory:physical@uc")?; // uncacheable
// варианты: @wb (write-back), @wc (write-combining), @uc, @dev
Разбор пути в ядре:
// src/scheme/memory.rs
let (before_memty, memty_str) = path.split_once('@').unwrap_or((path, ""));
let (before_ty, type_str) = memty_str.split_once('?').unwrap_or((memty_str, ""));

let handle_ty = match before_memty {
    "" | "zeroed"  => HandleTy::Allocated,
    "physical"     => HandleTy::PhysBorrow,
    "translation"  => HandleTy::Translation,
    _ => return Err(Error::new(ENOENT)),
};
let mem_ty = match before_ty {
    "" | "wb" => MemoryType::Writeback,
    "wc"      => MemoryType::WriteCombining,
    "uc"      => MemoryType::Uncacheable,
    "dev"     => MemoryType::DeviceMemory,
    _ => return Err(Error::new(ENOENT)),
};
Затем fmap с Map { offset: bar_phys, size: bar_len, flags: PROT_READ|PROT_WRITE, .. }:
// src/scheme/memory.rs
HandleTy::PhysBorrow => Self::physmap(map.offset, map.size, map.flags, mem_ty, token),
physmap мапит физические страницы напрямую в адресное пространство драйвера, выставляя атрибуты:
match memory_type {
    MemoryType::Writeback      => (),
    MemoryType::WriteCombining => page_flags = page_flags.write_combining(true),
    MemoryType::Uncacheable    => page_flags = page_flags.uncacheable(true),
    MemoryType::DeviceMemory   => page_flags = page_flags.device_memory(true),
}
На x86_64 это настройка PAT-битов в page table entries; на ARM — MAIR. Это критично: MMIO-регистры нельзя мапить как write-back, иначе CPU может кэшировать значения и схлопывать записи.
Проверка доступа:
// src/scheme/memory.rs
if ctx.uid != 0
    && (!flags.is_empty()
        || !matches!((handle_ty, mem_ty),
                     (HandleTy::Allocated, MemoryType::Writeback)))
{
    return Err(Error::new(EACCES));
}
То есть memory:physical и @uc/@wc — только для root/привилегированного драйвера. В нормальной системе это должен быть отдельный device: брокер с capability на конкретный BAR.
2.2. DMA: физически непрерывная память
Для DMA-кольца (virtio, e1000, xHCI) нужно два свойства: физическая непрерывность и знание физического адреса.
Аллокация:
// userspace, драйвер
let dma = File::open("memory:zeroed@uc?phys_contiguous")?;

let virt = unsafe {
    fmap(&dma, Map {
        offset: 0,
        size: 0x10000,                  // 64 KiB ring
        flags: PROT_READ | PROT_WRITE,
        address: 0,
    })?
};
В ядре:
// src/scheme/memory.rs
let (handle_ty, mem_ty, flags) = ...;
HandleTy::Allocated => Self::fmap_anonymous(
    addr_space, map,
    flags.contains(HandleFlags::PHYS_CONTIGUOUS),
    mem_ty, token,
)
// src/context/memory.rs
pub fn zeroed_phys_contiguous(...) -> Result<Grant, Enomem> {
    let base = frame_allocator.allocate(FrameCount::new(span.count))?;
    for (i, page) in span.pages().enumerate() {
        let frame = base.next_by(i);
        mapper.map_phys(page.start_address(), frame.base(), flags, 0)?;
    }
    Ok(Grant { provider: Provider::Allocated { phys_contiguous: true, .. } })
}
Ограничение: phys_contiguous нельзя комбинировать с MAP_SHARED:
if is_phys_contiguous && map.flags.contains(MapFlags::MAP_SHARED) {
    return Err(Error::new(EOPNOTSUPP));
}
Это логично: непрерывный аллоцированный диапазон принадлежит одному адресному пространству; шарить его между процессами ядро пока не умеет.
2.3. Как драйвер узнаёт физический адрес
Есть отдельный handle memory:translation:
let tr = File::open("memory:translation")?;

let mut phys: usize = 0;
call(&[tr.as_raw_fd()], &mut phys.to_ne_bytes_mut(), CallFlags::READ | CallFlags::WRITE)?;
// phys теперь содержит физический адрес страницы, содержащей virt
В ядре:
// src/scheme/memory.rs, kcall
HandleTy::Translation => {
    let virt = VirtualAddress::new(payload.read_usize()?);
    let (phys, _) = addr.table.utable.translate(virt).ok_or(Error::new(ENOENT))?;
    payload.write_usize(phys.data())?;
    Ok(0) // 0, а не phys, чтобы не конфликтовать с кодами ошибок
}
Важно: транслируется только страница, содержащая virt. Поэтому DMA-буфер должен быть либо физически непрерывным (тогда достаточно одной трансляции), либо драйвер должен транслировать каждую страницу и строить scatter-gather список. Для phys_contiguous-аллокации достаточно одного вызова.
После получения phys драйвер пишет его в регистры устройства (например, базовый адрес descriptor ring в e1000/xHCI). CPU-виртуальный адрес и device-физический — разные вещи; в Redox их связывает именно translation.
2.4. IRQ без busy-wait
IRQ — это файл схемы irq::
let irq = File::open("irq:42")?; // или irq:msi/...
Ядро при открытии резервирует IRQ и маскирует его. Приход прерывания:
// src/arch/x86_shared/interrupt/irq.rs
unsafe fn trigger(irq: u8) {
    // маскируем линию/вектор, чтобы не потерять edge и не штормить
    if irq < 16 { ioapic_mask(irq); }
    irq_trigger(irq, &mut token);
}
// src/scheme/irq.rs
pub fn irq_trigger(irq: u8, token: &mut CleanLockToken) {
    COUNTS.lock()[irq as usize] += 1;

    for fd in handles_for_irq(irq) {
        event::trigger(GlobalSchemes::Irq.scheme_id(), fd, EVENT_READ, token);
    }
}
Драйвер не крутит while !(status & IRQ). Он держит irq fd в event loop:
// userspace, event loop
let mut event = Event { flags: EVENT_READ, .. };
fevent(&irq, &mut event)?; // или poll/epoll-подобный слой Redox

if event.flags.contains(EVENT_READ) {
    let mut count_buf = [0u8; size_of::<usize>()];
    read(&irq, &mut count_buf)?;
    let count = usize::from_ne_bytes(count_buf);

    // снять причину прерывания с устройства
    unsafe { dev.ack_interrupt() };

    // размаскировать IRQ в контроллере
    write(&irq, &count.to_ne_bytes())?;
}
Ядро принимает ack только если счётчик совпал:
// src/scheme/irq.rs, kwrite
let ack = buffer.read_usize()?;
let current = COUNTS.lock()[handle_irq as usize];
if ack != current {
    return Ok(0); // новое прерывание уже набежало — не размаскируем
}
handle_ack.store(ack, Ordering::SeqCst);
unsafe { acknowledge(handle_irq as usize); }
Это «counted ack»: драйвер подтверждает ровно то количество прерываний, которое он прочитал. Если за время обработки пришло ещё одно, ack != current, IRQ остаётся замаскированным, и драйвер должен дочитать/доподтвердить. Такая схема не теряет level-triggered IRQ и не требует busy-wait.
3. Zero-copy больших буферов
В Redox есть два разных механизма, и их важно не путать.
3.1. Payload syscall уже не копируется
SYS_READ/SYS_WRITE на userspace-схеме не копируют буфер в промежуточное ядро. UserInner::capture_user:
- закрепляет страницы клиента;
- мапит их в адресное пространство сервера;
- передаёт серверу (ptr, len) в SQE;
- копирует только невыровненные голова/хвост.
То есть для больших read/write уже действует zero-copy, но буфер валиден только на время обработки запроса и только для этого сервера. Это не shared memory: после ответа маппинг снимается.
3.2. fmap — долгоживущий shared mapping
fmap на файл userspace-схемы устроен как двухфазный протокол:
1. Клиент: SYS_FMAP(fd, Map { offset, size, flags, address }).
2. Ядро: kfmap → fmap_inner → SQE Opcode::MmapPrep серверу.
3. Сервер: выделяет/держит буфер у себя и отвечает ProvideMmap { base_addr, page_count } — виртуальным адресом в своём адресном пространстве.
4. Ядро: транслирует первую страницу base_addr в физический фрейм и мапит page_count физически непрерывных фреймов в адресное пространство клиента.
5. Клиент получает VA, указывающий на те же физические страницы.
Фрагмент:
// src/scheme/user.rs, fmap_inner
let response = self.call(
    ctx, Vec::new(), Opcode::MmapPrep,
    [file as u64, unaligned_size as u64, map.flags.bits() as u64, map.offset as u64],
    &mut PageSpan::empty(), token, DEF_ALLOW_DIRECT_SWITCH,
)?;

let base_page = response.into_regular()?; // VA сервера, выровненный на страницу
let file_ref = GrantFileRef { description: desc, base_offset: map.offset };

let (mut dst_guard, src) = match ... {
    // src = BorrowedFmapSource { addr_space сервера, base_page, ... }
};

Grant::borrow_fmap(
    dst_span, new_flags, file_ref, Some(src),
    &dst_addr_space, mapper, flusher,
)?;
Grant::borrow_fmap не копирует содержимое: он берёт те же Frame, увеличивает refcount и вставляет их в page table клиента с новыми правами/атрибутами. При funmap refcount уменьшается, и когда он доходит до нуля, страницы освобождаются.
Следствия:
- Для фреймбуфера сервер (display-схема) держит физически непрерывный буфер и отдаёт его клиентам через fmap — блиттинг/рисование идут напрямую в те же страницы.
- Для сетевых пакетов лучше не делать fmap на каждый пакет: это дорогой протокол. Вместо этого netd один раз выделяет shared ring (memory:zeroed@... с MAP_SHARED), раздаёт fd клиентам, и клиенты fmap-ят кольцо. Дескрипторы в кольце содержат смещения и длины, а не указатели. Драйвер и клиент синхронизируются через fence(Ordering::Acquire/Release) и doorbell.
- MAP_SHARED | PROT_WRITE — обязательное условие видимости записей. MAP_LAZY для userspace-схем сейчас принудительно отключён (mapping_is_lazy = false в fmap_inner), то есть маппинг создаётся сразу.
- Ограничение: ProvideMmap даёт только один физически непрерывный диапазон, начинающийся с переданного VA. Для произвольной (не непрерывной) памяти нужен объект memory: и его fmap, либо несколько вызовов.
4. Минимальный набор для собственного гибридного ядра (x86_64)
Цель: netd и USB-драйвер — в Ring 3; NVMe и планировщик — в Ring 0. Ниже — минимальный ABI, который воспроизводит паттерн Redox, но без лишнего.
4.1. Пять сисколлов
#	Syscall	Аргументы	Зачем
1	SYS_SCHEME_CREATE	flags, out_scheme_id	Создать userspace-схему, вернуть capability-fd. Аналог dup(scheme_root, "create-scheme").
2	SYS_OPENAT	dirfd, path*, flags, mode, out_fd	Маршрутизация пути через схему. dirfd определяет, какой сервер получит OpenAt.
3	SYS_CALL	scheme_fd, sqe*, cqe*, flags, meta*	Единый IPC: доставка SQE, приём CQE, передача fd, payload.
4	SYS_FMAP / SYS_FUNMAP	fd, MapReq*	Shared memory, MMIO, framebuffer, DMA-буферы.
5	SYS_DMA_ALLOC + SYS_IRQ_SUBSCRIBE/ACK	DmaReq*; irq, IrqReq*	Физически непрерывная память + событие прерывания.
dup/close можно не делать «схемными»: это операции над локальной fd-таблицей. dup = Arc::clone; close = decrement + при последней ссылке отправить серверу Close. Это не отдельные IPC-сисколлы.
Если хочется уложиться ровно в 5, SYS_DMA_ALLOC можно слить с SYS_FMAP, добавив флаг MAP_PHYS_CONTIGUOUS и возвращая phys в MapReq. Но отдельный вызов честнее: DMA-аллокация — это не маппинг файла, а выделение ресурса.
4.2. Структуры ABI
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CallerCtx {
    pub pid: u32,
    pub uid: u32,
    pub gid: u32,
    pub _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Sqe {
    pub opcode: u16,       // OpenAt, Read, Write, Close, Dup, MmapPrep, IrqAck...
    pub flags: u16,        // ONEWAY, MULTIPLE_IDS
    pub tag: u32,          // kernel-assigned, not trusted from user
    pub args: [u64; 6],    // fd, ptr, len, offset, flags, aux
    pub caller: CallerCtx,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Cqe {
    pub tag: u32,
    pub opcode: u16,       // Regular, WithFd, ProvideMmap, SendEvent
    pub flags: u16,
    pub result: i64,       // negative errno or value
    pub extra: [u64; 2],   // new fd flags, page count, event mask...
}

#[repr(C)]
pub struct MapReq {
    pub offset: u64,
    pub len: u64,
    pub prot: u32,         // READ/WRITE/EXEC
    pub flags: u32,        // SHARED, FIXED, PHYS_CONTIGUOUS, UNCACHEABLE, WC
    pub addr_hint: u64,
    pub out_addr: u64,
}

#[repr(C)]
pub struct DmaReq {
    pub len: u64,
    pub align: u64,
    pub cache: u32,        // WB / UC / WC
    pub out_virt: u64,
    pub out_phys: u64,
}

#[repr(C)]
pub struct IrqReq {
    pub irq: u32,
    pub flags: u32,        // EDGE/LEVEL, MSI-X vector...
    pub out_fd: u64,       // event fd или irq fd
    pub out_count: u64,
}
4.3. Объекты ядра
struct Scheme {
    id: SchemeId,
    owner: Weak<Process>,
    sq: WaitQueue<Sqe>,          // kernel -> server
    cq: Mutex<VecDeque<Cqe>>,    // server -> kernel
    calls: Mutex<Slab<CallState>>,
}

struct Fd {
    object: Arc<FdObject>,
    number: u64,                 // scheme-local
    flags: u32,
}

enum FdObject {
    Scheme(Arc<Scheme>),         // capability на схему
    File { scheme: Arc<Scheme>, number: u64 },
    Dma(Arc<DmaBuffer>),
    Irq(Arc<IrqHandle>),
}

struct CallState {
    caller: Weak<Process>,
    kind: CallKind,              // Open/Read/Write/Mmap/...
    pinned: PinnedRange,         // страницы клиента, временно замапленные серверу
}

struct DmaBuffer {
    frames: Vec<Frame>,          // физически непрерывные
    phys: PhysAddr,
    cache: CacheAttr,
}

struct IrqHandle {
    irq: u32,
    count: AtomicU64,
    acked: AtomicU64,
    event: Arc<EventFd>,
}
4.4. Поток для netd
1. Boot / probe. Ядро перечисляет PCI, включает bus-mastering, создаёт device-объект с ресурсами: BAR0 phys/len, IRQ, DMA-окно. netd получает capability на этот объект (не произвольный memory:physical).
2. MMIO. netd делает SYS_FMAP(dev_fd, MapReq { offset: bar_phys, len, prot: RW, flags: UNCACHEABLE|DEVICE }). Ядро мапит BAR в Ring 3.
3. DMA. SYS_DMA_ALLOC(DmaReq { len: ring_size, align: 4096, cache: UC }) возвращает virt и phys. netd пишет phys в регистры NIC.
4. IRQ. SYS_IRQ_SUBSCRIBE(irq) возвращает event fd. Ядро маскирует линию; при прерывании инкрементит count, сигналит event fd и маскирует до SYS_IRQ_ACK(count). netd в event loop: read event → обработать ring → ACK(count).
5. Пакеты. netd один раз выделяет shared packet ring (не phys-contiguous, MAP_SHARED), раздаёт fd клиентам через SYS_CALL с SendFd. Клиенты fmap-ят ring. Дескрипторы содержат offset/len, никаких копий через syscall. Doorbell — запись в MMIO BAR, затем fence(Release).
6. Файлы/сокеты. netd регистрирует схему net через SYS_SCHEME_CREATE, namespace-демон привязывает net:. Клиентский openat("net:tcp/...") приходит в netd как Opcode::OpenAt; ответ — number внутри схемы.
4.5. Поток для USB (xHCI)
- BAR0 — MMIO (UNCACHEABLE), xHCI capability registers.
- DCBAA, command ring, event ring, transfer rings — SYS_DMA_ALLOC с phys_contiguous, cache UC или WB в зависимости от контроллера (обычно xHCI требует coherent DMA; если IOMMU/coherent — можно WB).
- IRQ — SYS_IRQ_SUBSCRIBE; event ring обрабатывается в event loop, ERDP обновляется через MMIO.
- USB-классы (HID, mass storage) — отдельные userspace-серверы, общаются с xHCI-драйвером через SYS_CALL и shared transfer rings. Ядро не знает про USB-протокол.
4.6. Что оставить в ядре
- NVMe: контроллер, queue pairs, completion interrupts, block layer. Причина — высокая частота прерываний/IOPS и жёсткие latency-требования; вынос в Ring 3 добавляет IPC на каждый I/O. В Redox NVMe тоже может быть userspace-драйвером, но для гибрида разумно оставить в ядре.
- Планировщик: обязан быть в ядре, иначе нельзя безопасно переключать контексты и обрабатывать IPI.
- IOMMU/SMMU: программы DMA-доменов, изоляция устройств. Без IOMMU SYS_DMA_ALLOC должен давать физически непрерывную память и/или pin-ить страницы.
- PCI config space: выдача BAR/IRQ только через capability, а не через открытый memory:physical.
4.7. Грабли, которые видны в коде Redox
1. Не доверять tag. В UserInner::respond состояние проверяется через Slab; поддельный tag → EBADFD. В своём ядре tag должен выдавать только kernel, а не сервер.
2. Не доверять args. Все ptr/len/offset валидируются через UserSlice/PageSpan; иначе сервер сможет читать/писать чужую память.
3. close — refcount, а не syscall. Иначе каждый dup/close будет генерировать IPC.
4. fmap — это не mmap page cache. Для userspace-схемы это физический borrow страниц сервера; сервер обязан держать буфер живым до funmap.
5. Кэш и барьеры. MMIO — UC/WC; DMA-кольца — согласованный тип памяти; перед doorbell — fence(Release), после чтения status — fence(Acquire).
6. IRQ — counted ack. Маскировать при доставке, размаскировать только после обработки ровно того количества, которое прочитано. Иначе level-triggered IRQ либо штормит, либо теряется.
7. MAP_SHARED + phys_contiguous в текущем Redox запрещён. Если нужен shared DMA-буфер между процессами, придётся либо добавить поддержку, либо раздавать его через отдельный объект памяти с IOMMU-маппингом.
Итоговая формула
Redox-паттерн в одном абзаце: ядро даёт каждому серверу capability на схему и набор ресурсов (MMIO, DMA, IRQ), а все операции с файлами сводятся к (scheme_id, number) + SQE/CQE. read/write/open не копируют данные через ядро, а fmap разделяет физические страницы. Драйвер в Ring 3 получает MMIO через memory:physical@uc, DMA — через zeroed@...?phys_contiguous + translation, прерывания — через irq: с counted-ack. Для собственного гибридного ядра достаточно пяти примитивов: SCHEME_CREATE, OPENAT, CALL, FMAP, DMA_ALLOC + IRQ_SUBSCRIBE/ACK.
