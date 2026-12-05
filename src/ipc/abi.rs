//! Плоский ABI гибридного IPC (kernel ↔ userspace-схемы), этап S1.
//!
//! Только `core`, без аллокаций и без `unsafe`: этот модуль общий с крейтом
//! `host-tests` (подключается через `#[path]`), поэтому здесь нет ни ядерных
//! зависимостей, ни разыменования пользовательских указателей. Всё, что делает
//! модуль, — описывает раскладку `#[repr(C)]` записей и проверяет её *чистыми*
//! функциями.
//!
//! Границы этапа S1 (см. `docs/hybrid-integration-plan.md`, шаг 1):
//!   * номера сисколлов `SYS_*` объявлены, но **не** добавлены в диспетчер и
//!     `SUPPORTED_SYSCALLS`;
//!   * `Sqe`/`Cqe`/`MapReq`/`DmaReq`/`IrqReq` — только структуры и кодек;
//!   * ни одна функция ядра (схемы, каналы, пиннинг страниц) здесь не живёт.
//!
//! Инвариант доверия (спека §4.7): поля `tag` и `caller` в [`Sqe`] назначает
//! только ядро. [`decode_sqe`] поэтому обнуляет оба поля, а заполняет их
//! [`bind_caller`] уже после того, как ядро выделило слот и узнало личность
//! вызывающего. Неизвестный опкод или неизвестный бит флагов — это `EINVAL`,
//! а не «пропустим и посмотрим».

#![allow(dead_code)]

/// Начало приватного диапазона номеров сисколлов гибридного IPC.
///
/// Выше максимального номера Linux x86_64 (`nr::*` не превышает нескольких
/// сотен) и заведомо не пересекается с существующими `nr::*`. На этапе S1
/// номера только объявлены — диспетчер их ещё не знает.
pub const IPC_SYSCALL_BASE: u32 = 0x5000;

/// Создать userspace-схему; `args = [flags, out_scheme_id, …]`.
pub const SYS_SCHEME_CREATE: u32 = IPC_SYSCALL_BASE;
/// Маршрутизировать путь через схему; `args = [dirfd, path*, flags, mode, out_fd, …]`.
pub const SYS_OPENAT: u32 = IPC_SYSCALL_BASE + 1;
/// Единый IPC: доставить SQE, принять CQE, передать fd/payload.
pub const SYS_CALL: u32 = IPC_SYSCALL_BASE + 2;
/// Разделить/отобразить память (файл, MMIO, framebuffer, DMA-буфер).
pub const SYS_FMAP: u32 = IPC_SYSCALL_BASE + 3;
/// Снять отображение, созданное `SYS_FMAP`.
pub const SYS_FUNMAP: u32 = IPC_SYSCALL_BASE + 4;
/// Выделить физически непрерывную память под DMA.
pub const SYS_DMA_ALLOC: u32 = IPC_SYSCALL_BASE + 5;
/// Подписаться на прерывание.
pub const SYS_IRQ_SUBSCRIBE: u32 = IPC_SYSCALL_BASE + 6;
/// Подтвердить (counted ack) обработанное прерывание.
pub const SYS_IRQ_ACK: u32 = IPC_SYSCALL_BASE + 7;

/// Опкоды [`Sqe`].
pub const SQE_OP_OPENAT: u16 = 1;
pub const SQE_OP_READ: u16 = 2;
pub const SQE_OP_WRITE: u16 = 3;
pub const SQE_OP_CLOSE: u16 = 4;
pub const SQE_OP_DUP: u16 = 5;
pub const SQE_OP_MMAP_PREP: u16 = 6;
pub const SQE_OP_IRQ_ACK: u16 = 7;
pub const SQE_OP_CALL: u16 = 8;
pub const SQE_OP_FEVENT: u16 = 9;
pub const SQE_OP_SEND_FD: u16 = 10;

/// `Sqe.flags`: запрос без ожидания ответа (one-way).
pub const SQE_FLAG_ONEWAY: u16 = 1 << 0;
/// `Sqe.flags`: запрос адресует несколько scheme-local id.
pub const SQE_FLAG_MULTIPLE_IDS: u16 = 1 << 1;
/// Маска всех определённых битов `Sqe.flags`.
pub const SQE_FLAGS_KNOWN: u16 = SQE_FLAG_ONEWAY | SQE_FLAG_MULTIPLE_IDS;

/// Опкоды [`Cqe`].
pub const CQE_OP_REGULAR: u16 = 1;
pub const CQE_OP_WITH_FD: u16 = 2;
pub const CQE_OP_PROVIDE_MMAP: u16 = 3;
pub const CQE_OP_SEND_EVENT: u16 = 4;
/// На этапе S1 у `Cqe.flags` нет определённых битов; любой ненулевой — `EINVAL`.
pub const CQE_FLAGS_KNOWN: u16 = 0;

/// `MapReq.prot`: страница читаема.
pub const PROT_READ: u32 = 1 << 0;
/// `MapReq.prot`: страница записываема.
pub const PROT_WRITE: u32 = 1 << 1;
/// `MapReq.prot`: страница исполняема.
pub const PROT_EXEC: u32 = 1 << 2;
pub const PROT_KNOWN: u32 = PROT_READ | PROT_WRITE | PROT_EXEC;

/// `MapReq.flags`: общий маппинг (не COW-копия).
pub const MAP_SHARED: u32 = 1 << 0;
/// `MapReq.flags`: отобразить по `addr_hint`, а не по выбранному адресу.
pub const MAP_FIXED: u32 = 1 << 1;
/// `MapReq.flags`: буфер физически непрерывен.
pub const MAP_PHYS_CONTIGUOUS: u32 = 1 << 2;
/// `MapReq.flags`: отобразить некэшируемо (MMIO).
pub const MAP_UNCACHEABLE: u32 = 1 << 3;
/// `MapReq.flags`: отобразить write-combined (framebuffer).
pub const MAP_WC: u32 = 1 << 4;
pub const MAP_FLAGS_KNOWN: u32 =
    MAP_SHARED | MAP_FIXED | MAP_PHYS_CONTIGUOUS | MAP_UNCACHEABLE | MAP_WC;

/// `DmaReq.cache`: write-back (обычная когерентная память).
pub const DMA_CACHE_WB: u32 = 0;
/// `DmaReq.cache`: uncached.
pub const DMA_CACHE_UC: u32 = 1;
/// `DmaReq.cache`: write-combined.
pub const DMA_CACHE_WC: u32 = 2;
pub const DMA_CACHE_KNOWN_MAX: u32 = DMA_CACHE_WC;

/// `IrqReq.flags`: фронт-триггер.
pub const IRQ_EDGE: u32 = 1 << 0;
/// `IrqReq.flags`: уровень.
pub const IRQ_LEVEL: u32 = 1 << 1;
pub const IRQ_FLAGS_KNOWN: u32 = IRQ_EDGE | IRQ_LEVEL;

/// `EINVAL` в форме, которую возвращает syscall (`rax` = отрицательный errno).
pub const EINVAL: i32 = -22;

/// Контекст вызывающего. Заполняется ядром, а не пользователем.
///
/// `_pad` держит запись 16-байтной и оставляет место под версию/расширение ABI
/// без изменения размера структуры. Пользовательское значение этого поля
/// игнорируется (см. [`decode_sqe`]).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallerCtx {
    pub pid: u32,
    pub uid: u32,
    pub gid: u32,
    pub _pad: u32,
}

impl CallerCtx {
    /// Пустой контекст; `decode_sqe` возвращает именно его до [`bind_caller`].
    pub const ZERO: CallerCtx = CallerCtx {
        pid: 0,
        uid: 0,
        gid: 0,
        _pad: 0,
    };
}

/// Запрос userspace-клиента к схеме.
///
/// `args` — `[fd, ptr, len, offset, flags, aux]`. `tag` и `caller` назначает
/// ядро: из пользовательского буфера они не принимаются.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sqe {
    pub opcode: u16,
    pub flags: u16,
    pub tag: u32,
    pub args: [u64; 6],
    pub caller: CallerCtx,
}

/// Ответ схемы клиенту.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cqe {
    pub tag: u32,
    pub opcode: u16,
    pub flags: u16,
    pub result: i64,
    pub extra: [u64; 2],
}

/// Запрос `SYS_FMAP`/`SYS_FUNMAP`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MapReq {
    pub offset: u64,
    pub len: u64,
    pub prot: u32,
    pub flags: u32,
    pub addr_hint: u64,
    pub out_addr: u64,
}

/// Запрос `SYS_DMA_ALLOC`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DmaReq {
    pub len: u64,
    pub align: u64,
    pub cache: u32,
    pub out_virt: u64,
    pub out_phys: u64,
}

/// Запрос `SYS_IRQ_SUBSCRIBE`/`SYS_IRQ_ACK`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IrqReq {
    pub irq: u32,
    pub flags: u32,
    pub out_fd: u64,
    pub out_count: u64,
}

/// Размер `CallerCtx` на проводе.
pub const CALLER_CTX_SIZE: usize = 16;
/// Размер `Sqe` на проводе.
pub const SQE_SIZE: usize = 72;
/// Размер `Cqe` на проводе.
pub const CQE_SIZE: usize = 32;
/// Размер `MapReq` на проводе.
pub const MAP_REQ_SIZE: usize = 40;
/// Размер `DmaReq` на проводе.
pub const DMA_REQ_SIZE: usize = 40;
/// Размер `IrqReq` на проводе.
pub const IRQ_REQ_SIZE: usize = 24;

// Раскладка зафиксирована: `#[repr(C)]` плюс эти проверки не дают молча
// изменить ABI, поменяв тип поля или порядок. Проверки выполняются на этапе
// компиляции и в host-свойстве P69.
const _: () = assert!(core::mem::size_of::<CallerCtx>() == CALLER_CTX_SIZE);
const _: () = assert!(core::mem::align_of::<CallerCtx>() == 4);
const _: () = assert!(core::mem::size_of::<Sqe>() == SQE_SIZE);
const _: () = assert!(core::mem::align_of::<Sqe>() == 8);
const _: () = assert!(core::mem::size_of::<Cqe>() == CQE_SIZE);
const _: () = assert!(core::mem::align_of::<Cqe>() == 8);
const _: () = assert!(core::mem::size_of::<MapReq>() == MAP_REQ_SIZE);
const _: () = assert!(core::mem::align_of::<MapReq>() == 8);
const _: () = assert!(core::mem::size_of::<DmaReq>() == DMA_REQ_SIZE);
const _: () = assert!(core::mem::align_of::<DmaReq>() == 8);
const _: () = assert!(core::mem::size_of::<IrqReq>() == IRQ_REQ_SIZE);
const _: () = assert!(core::mem::align_of::<IrqReq>() == 8);

/// Известен ли опкод [`Sqe`].
pub const fn sqe_opcode_known(opcode: u16) -> bool {
    matches!(
        opcode,
        SQE_OP_OPENAT
            | SQE_OP_READ
            | SQE_OP_WRITE
            | SQE_OP_CLOSE
            | SQE_OP_DUP
            | SQE_OP_MMAP_PREP
            | SQE_OP_IRQ_ACK
            | SQE_OP_CALL
            | SQE_OP_FEVENT
            | SQE_OP_SEND_FD
    )
}

/// Известен ли опкод [`Cqe`].
pub const fn cqe_opcode_known(opcode: u16) -> bool {
    matches!(
        opcode,
        CQE_OP_REGULAR | CQE_OP_WITH_FD | CQE_OP_PROVIDE_MMAP | CQE_OP_SEND_EVENT
    )
}

/// Проверить опкод и флаги запроса. Неизвестное — [`EINVAL`].
pub fn validate_sqe(sqe: &Sqe) -> Result<(), i32> {
    if !sqe_opcode_known(sqe.opcode) {
        return Err(EINVAL);
    }
    if sqe.flags & !SQE_FLAGS_KNOWN != 0 {
        return Err(EINVAL);
    }
    Ok(())
}

/// Проверить опкод и флаги ответа. Неизвестное — [`EINVAL`].
pub fn validate_cqe(cqe: &Cqe) -> Result<(), i32> {
    if !cqe_opcode_known(cqe.opcode) {
        return Err(EINVAL);
    }
    if cqe.flags & !CQE_FLAGS_KNOWN != 0 {
        return Err(EINVAL);
    }
    Ok(())
}

/// Проверить `prot`/`flags` запроса `SYS_FMAP`; неизвестный бит — [`EINVAL`].
pub fn validate_map_req(req: &MapReq) -> Result<(), i32> {
    if req.prot & !PROT_KNOWN != 0 || req.flags & !MAP_FLAGS_KNOWN != 0 {
        return Err(EINVAL);
    }
    Ok(())
}

/// Проверить `cache`/`align` запроса `SYS_DMA_ALLOC`.
///
/// `align == 0` означает «выравнивание по умолчанию»; иначе оно обязано быть
/// степенью двойки. Неизвестный режим кэша — [`EINVAL`].
pub fn validate_dma_req(req: &DmaReq) -> Result<(), i32> {
    if req.cache > DMA_CACHE_KNOWN_MAX {
        return Err(EINVAL);
    }
    if req.align != 0 && !req.align.is_power_of_two() {
        return Err(EINVAL);
    }
    Ok(())
}

/// Проверить `flags` запроса прерывания; неизвестный бит — [`EINVAL`].
pub fn validate_irq_req(req: &IrqReq) -> Result<(), i32> {
    if req.flags & !IRQ_FLAGS_KNOWN != 0 {
        return Err(EINVAL);
    }
    Ok(())
}

/// Прочитать `Sqe` из пользовательских байтов.
///
/// `tag` и `caller` **обнуляются**: их назначает ядро через [`bind_caller`].
/// Неверная длина или неизвестный опкод/флаг — [`EINVAL`], без паник на
/// произвольных байтах.
pub fn decode_sqe(bytes: &[u8]) -> Result<Sqe, i32> {
    if bytes.len() != SQE_SIZE {
        return Err(EINVAL);
    }
    let mut args = [0u64; 6];
    let mut i = 0;
    while i < 6 {
        args[i] = get_u64(bytes, 8 + i * 8);
        i += 1;
    }
    let sqe = Sqe {
        opcode: get_u16(bytes, 0),
        flags: get_u16(bytes, 2),
        tag: 0,
        args,
        caller: CallerCtx::ZERO,
    };
    validate_sqe(&sqe)?;
    Ok(sqe)
}

/// Записать `Sqe` в буфер ровно [`SQE_SIZE`] байт.
pub fn encode_sqe(sqe: &Sqe, out: &mut [u8]) -> Result<(), i32> {
    if out.len() != SQE_SIZE {
        return Err(EINVAL);
    }
    put_u16(out, 0, sqe.opcode);
    put_u16(out, 2, sqe.flags);
    put_u32(out, 4, sqe.tag);
    let mut i = 0;
    while i < 6 {
        put_u64(out, 8 + i * 8, sqe.args[i]);
        i += 1;
    }
    put_u32(out, 56, sqe.caller.pid);
    put_u32(out, 60, sqe.caller.uid);
    put_u32(out, 64, sqe.caller.gid);
    put_u32(out, 68, sqe.caller._pad);
    Ok(())
}

/// Назначить ядро-принадлежащие поля запроса после декодирования.
pub fn bind_caller(sqe: &mut Sqe, tag: u32, caller: CallerCtx) {
    sqe.tag = tag;
    sqe.caller = caller;
}

/// Прочитать `Cqe` из байтов; неизвестный опкод/флаг — [`EINVAL`].
pub fn decode_cqe(bytes: &[u8]) -> Result<Cqe, i32> {
    if bytes.len() != CQE_SIZE {
        return Err(EINVAL);
    }
    let cqe = Cqe {
        tag: get_u32(bytes, 0),
        opcode: get_u16(bytes, 4),
        flags: get_u16(bytes, 6),
        result: get_u64(bytes, 8) as i64,
        extra: [get_u64(bytes, 16), get_u64(bytes, 24)],
    };
    validate_cqe(&cqe)?;
    Ok(cqe)
}

/// Записать `Cqe` в буфер ровно [`CQE_SIZE`] байт.
pub fn encode_cqe(cqe: &Cqe, out: &mut [u8]) -> Result<(), i32> {
    if out.len() != CQE_SIZE {
        return Err(EINVAL);
    }
    put_u32(out, 0, cqe.tag);
    put_u16(out, 4, cqe.opcode);
    put_u16(out, 6, cqe.flags);
    put_u64(out, 8, cqe.result as u64);
    put_u64(out, 16, cqe.extra[0]);
    put_u64(out, 24, cqe.extra[1]);
    Ok(())
}

/// Прочитать `MapReq` из байтов ровно [`MAP_REQ_SIZE`].
pub fn decode_map_req(bytes: &[u8]) -> Result<MapReq, i32> {
    if bytes.len() != MAP_REQ_SIZE {
        return Err(EINVAL);
    }
    let req = MapReq {
        offset: get_u64(bytes, 0),
        len: get_u64(bytes, 8),
        prot: get_u32(bytes, 16),
        flags: get_u32(bytes, 20),
        addr_hint: get_u64(bytes, 24),
        out_addr: get_u64(bytes, 32),
    };
    validate_map_req(&req)?;
    Ok(req)
}

/// Записать `MapReq` в буфер ровно [`MAP_REQ_SIZE`] байт.
pub fn encode_map_req(req: &MapReq, out: &mut [u8]) -> Result<(), i32> {
    if out.len() != MAP_REQ_SIZE {
        return Err(EINVAL);
    }
    put_u64(out, 0, req.offset);
    put_u64(out, 8, req.len);
    put_u32(out, 16, req.prot);
    put_u32(out, 20, req.flags);
    put_u64(out, 24, req.addr_hint);
    put_u64(out, 32, req.out_addr);
    Ok(())
}

/// Прочитать `DmaReq` из байтов ровно [`DMA_REQ_SIZE`].
pub fn decode_dma_req(bytes: &[u8]) -> Result<DmaReq, i32> {
    if bytes.len() != DMA_REQ_SIZE {
        return Err(EINVAL);
    }
    let req = DmaReq {
        len: get_u64(bytes, 0),
        align: get_u64(bytes, 8),
        cache: get_u32(bytes, 16),
        out_virt: get_u64(bytes, 24),
        out_phys: get_u64(bytes, 32),
    };
    validate_dma_req(&req)?;
    Ok(req)
}

/// Записать `DmaReq` в буфер ровно [`DMA_REQ_SIZE`] байт (байты 20..24 — паддинг).
pub fn encode_dma_req(req: &DmaReq, out: &mut [u8]) -> Result<(), i32> {
    if out.len() != DMA_REQ_SIZE {
        return Err(EINVAL);
    }
    out.fill(0);
    put_u64(out, 0, req.len);
    put_u64(out, 8, req.align);
    put_u32(out, 16, req.cache);
    put_u64(out, 24, req.out_virt);
    put_u64(out, 32, req.out_phys);
    Ok(())
}

/// Прочитать `IrqReq` из байтов ровно [`IRQ_REQ_SIZE`].
pub fn decode_irq_req(bytes: &[u8]) -> Result<IrqReq, i32> {
    if bytes.len() != IRQ_REQ_SIZE {
        return Err(EINVAL);
    }
    let req = IrqReq {
        irq: get_u32(bytes, 0),
        flags: get_u32(bytes, 4),
        out_fd: get_u64(bytes, 8),
        out_count: get_u64(bytes, 16),
    };
    validate_irq_req(&req)?;
    Ok(req)
}

/// Записать `IrqReq` в буфер ровно [`IRQ_REQ_SIZE`] байт.
pub fn encode_irq_req(req: &IrqReq, out: &mut [u8]) -> Result<(), i32> {
    if out.len() != IRQ_REQ_SIZE {
        return Err(EINVAL);
    }
    put_u32(out, 0, req.irq);
    put_u32(out, 4, req.flags);
    put_u64(out, 8, req.out_fd);
    put_u64(out, 16, req.out_count);
    Ok(())
}

fn get_u16(bytes: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([bytes[off], bytes[off + 1]])
}

fn get_u32(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
}

fn get_u64(bytes: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        bytes[off],
        bytes[off + 1],
        bytes[off + 2],
        bytes[off + 3],
        bytes[off + 4],
        bytes[off + 5],
        bytes[off + 6],
        bytes[off + 7],
    ])
}

fn put_u16(out: &mut [u8], off: usize, v: u16) {
    out[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn put_u32(out: &mut [u8], off: usize, v: u32) {
    out[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn put_u64(out: &mut [u8], off: usize, v: u64) {
    out[off..off + 8].copy_from_slice(&v.to_le_bytes());
}
