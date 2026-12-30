//! Userspace-scheme objects and their registry (гибридный IPC, этапы S5a–S5b).
//!
//! Ядро хранит только `SchemeId -> Weak<Scheme>`: владеет схемой дескриптор
//! (`OpenObject::Scheme`), а реестр не продлевает её жизнь. Объект держит
//! очереди SQE/CQE, kernel-assigned tag и состояния вызовов (захваченный payload
//! и CQE-слот клиента).

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::string::{String, ToString};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use x86_64::structures::paging::PageTableFlags;

use crate::arch::x86_64::linux::errno::Errno;
use crate::arch::x86_64::linux::validate::{check_user_range, PtrCheck};
use crate::ipc::abi::{self, bind_caller, CallerCtx, Cqe, Sqe, CQE_SIZE, SQE_SIZE};
use crate::ipc::capture::{capture_user, CapturedRange};
use crate::ipc::pin::{CaptureAccess, PAGE_SIZE};
use crate::memory::{pmm, vmm};
use crate::sync::spinlock::Spinlock;
use crate::task::fd::OpenObject;
use crate::task::{compat, scheduler};

/// Идентификатор схемы в реестре (не fd и не capability сам по себе).
pub type SchemeId = u32;

/// Один вызов в полёте.
struct Call {
    /// pid клиента: чьё адресное пространство захватывать.
    client: u64,
    /// Пользовательский адрес CQE-слота клиента.
    cqe_va: u64,
    /// CQE-слот, захваченный сервером на запись (наполняется в `recv`).
    cqe: Option<CapturedRange>,
    /// Payload-диапазон клиента, если опкод его несёт.
    payload: Option<CapturedRange>,
    /// `MMAP_PREP`: (длина, prot) запрошенного долгоживущего маппинга.
    mmap: Option<(u64, u32)>,
}

/// Userspace-схема: сервер владеет ею через fd, ядро маршрутизирует вызовы.
pub struct Scheme {
    id: SchemeId,
    /// pid процесса-сервера, создавшего схему.
    owner: u64,
    /// kernel -> server: запросы, ждущие обработки.
    sq: Spinlock<VecDeque<Sqe>>,
    /// server -> kernel: ответы (для асинхронного клиента).
    cq: Spinlock<VecDeque<Cqe>>,
    /// Вызовы по tag: пока сервер не ответил, payload и CQE-слот закреплены.
    calls: Spinlock<BTreeMap<u32, Call>>,
    /// Ответы, уже записанные в CQE-слот клиента: клиент забирает свой tag.
    completed: Spinlock<BTreeSet<u32>>,
    /// Следующий kernel-assigned tag (пользователь его не задаёт, ABI §4.7).
    next_tag: AtomicU32,
}

impl Scheme {
    pub fn id(&self) -> SchemeId {
        self.id
    }

    pub fn owner(&self) -> u64 {
        self.owner
    }

    /// Выдать следующий tag для SQE.
    pub fn next_tag(&self) -> u32 {
        self.next_tag.fetch_add(1, Ordering::Relaxed)
    }

    /// Поставить запрос в очередь сервера.
    pub fn push_sqe(&self, sqe: Sqe) {
        self.sq.lock().push_back(sqe);
    }

    /// Забрать запрос сервером.
    pub fn pop_sqe(&self) -> Option<Sqe> {
        self.sq.lock().pop_front()
    }

    /// Ответить клиенту (асинхронная половина; `respond` доставляет адресно).
    pub fn push_cqe(&self, cqe: Cqe) {
        self.cq.lock().push_back(cqe);
    }

    /// Забрать ответ клиентом.
    pub fn pop_cqe(&self) -> Option<Cqe> {
        self.cq.lock().pop_front()
    }

    /// Есть ли готовый ответ (для poll/блокирующего ожидания).
    pub fn cq_ready(&self) -> bool {
        !self.cq.lock().is_empty()
    }

    /// Число вызовов в полёте (диагностика/self-test).
    pub fn calls_in_flight(&self) -> usize {
        self.calls.lock().len()
    }
}

static NEXT_SCHEME_ID: AtomicU32 = AtomicU32::new(1);
static SCHEMES: Spinlock<BTreeMap<SchemeId, Weak<Scheme>>> = Spinlock::new(BTreeMap::new());

/// Создать схему, принадлежащую `owner`, и зарегистрировать её.
pub fn create(owner: u64) -> Arc<Scheme> {
    let id = loop {
        let id = NEXT_SCHEME_ID.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            break id;
        }
    };
    let scheme = Arc::new(Scheme {
        id,
        owner,
        sq: Spinlock::new(VecDeque::new()),
        cq: Spinlock::new(VecDeque::new()),
        calls: Spinlock::new(BTreeMap::new()),
        completed: Spinlock::new(BTreeSet::new()),
        next_tag: AtomicU32::new(1),
    });
    SCHEMES.lock().insert(id, Arc::downgrade(&scheme));
    scheme
}

/// Найти живую схему по id; мёртвые записи вычищаются на чтении.
pub fn lookup(id: SchemeId) -> Option<Arc<Scheme>> {
    let mut map = SCHEMES.lock();
    let upgraded = map.get(&id).and_then(Weak::upgrade);
    if upgraded.is_none() {
        map.remove(&id);
    }
    upgraded
}

/// Вычистить записи, чьи схемы уже уничтожены (диагностика/self-test).
pub fn prune() {
    SCHEMES.lock().retain(|_, w| w.strong_count() > 0);
}

/// Число живых записей реестра (диагностика/self-test).
pub fn tracked() -> usize {
    SCHEMES.lock().len()
}

/// Взять схему из fd вызывающего.
fn scheme_from_fd(fd: u32) -> Result<Arc<Scheme>, Errno> {
    compat::with_current_compat(|cs| match cs.fds.lock().get(fd) {
        Some(OpenObject::Scheme(s)) => Some(Arc::clone(s)),
        _ => None,
    })
    .flatten()
    .ok_or(Errno::EBADF)
}

/// Payload-диапазон SQE и направление захвата.
fn payload_request(sqe: &Sqe) -> Option<(u64, u64, CaptureAccess)> {
    match sqe.opcode {
        // Сервер пишет клиенту: захваченное отображение сервера writable, при
        // release байты копируются обратно.
        abi::SQE_OP_READ => Some((sqe.args[1], sqe.args[2], CaptureAccess::Write)),
        // Сервер читает буфер клиента.
        abi::SQE_OP_WRITE => Some((sqe.args[1], sqe.args[2], CaptureAccess::Read)),
        _ => None,
    }
}

/// Поставить вызов от `client` в очередь схемы и захватить его CQE-слот.
///
/// Это клиентская половина до появления file-fd маршрутизации: kernel-API для
/// тестов и будущего `openat`-пути. `sqe` получает kernel-assigned tag и
/// `caller`; пользовательские значения этих полей не принимаются.
pub fn submit(
    scheme: &Arc<Scheme>,
    client: u64,
    sqe: &mut Sqe,
    cqe_ptr: u64,
) -> Result<u32, Errno> {
    let tag = scheme.next_tag();
    let creds = compat::creds_of(client).unwrap_or(crate::arch::x86_64::linux::cred::Creds::ROOT);
    bind_caller(
        sqe,
        tag,
        CallerCtx {
            pid: client as u32,
            uid: creds.uid,
            gid: creds.gid,
            _pad: 0,
        },
    );
    scheme.sq.lock().push_back(*sqe);
    scheme.calls.lock().insert(
        tag,
        Call {
            client,
            cqe_va: cqe_ptr,
            cqe: None,
            payload: None,
            mmap: None,
        },
    );
    Ok(tag)
}

/// Серверная половина: забрать SQE и захватить payload и CQE-слот клиента
/// в ТЕКУЩЕЕ адресное пространство сервера.
pub fn recv(scheme: &Arc<Scheme>, sqe_out: &mut Sqe) -> Result<u32, Errno> {
    let mut sqe = scheme.sq.lock().pop_front().ok_or(Errno::EAGAIN)?;
    let tag = sqe.tag;
    let mut call = match scheme.calls.lock().remove(&tag) {
        Some(c) => c,
        None => {
            scheme.sq.lock().push_front(sqe);
            return Err(Errno::EINVAL);
        }
    };
    if let Some((ptr, len, access)) = payload_request(&sqe) {
        match capture_user(call.client, ptr, len, access) {
            Ok(cap) => {
                sqe.args[1] = cap.user_ptr();
                call.payload = Some(cap);
            }
            Err(e) => {
                scheme.calls.lock().insert(tag, call);
                scheme.sq.lock().push_front(sqe);
                return Err(e);
            }
        }
    }
    if sqe.opcode == abi::SQE_OP_MMAP_PREP {
        // args[1] = bytes, args[2] = prot. Нулевая длина бессмысленна для fmap.
        if sqe.args[1] == 0 {
            if let Some(payload) = call.payload.take() {
                payload.release();
            }
            scheme.calls.lock().insert(tag, call);
            scheme.sq.lock().push_front(sqe);
            return Err(Errno::EINVAL);
        }
        call.mmap = Some((sqe.args[1], sqe.args[2] as u32));
    }
    match capture_user(
        call.client,
        call.cqe_va,
        CQE_SIZE as u64,
        CaptureAccess::Write,
    ) {
        Ok(cap) => call.cqe = Some(cap),
        Err(e) => {
            if let Some(payload) = call.payload.take() {
                payload.release();
            }
            scheme.calls.lock().insert(tag, call);
            scheme.sq.lock().push_front(sqe);
            return Err(e);
        }
    }
    scheme.calls.lock().insert(tag, call);
    *sqe_out = sqe;
    Ok(tag)
}

/// Отобразить страницы сервера `[server_va, server_va + pages*4096)` клиенту
/// `client` в его IPC-окно как долгоживущий shared-маппинг.
///
/// Кадры берутся из PML4 сервера (не активного для клиента), мапятся под
/// временным CR3 клиента и учитываются `cow_ref`: их держат оба адресных
/// пространства до `munmap` клиента. Возвращает базовый VA клиента.
fn map_server_pages_into_client(
    client: u64,
    server_va: u64,
    pages: u64,
    writable: bool,
) -> Result<u64, Errno> {
    if server_va & (PAGE_SIZE - 1) != 0 || pages == 0 {
        return Err(Errno::EINVAL);
    }
    let server_pid = scheduler::current_pid();
    let server_pml4 = compat::compat_pml4(server_pid).ok_or(Errno::ESRCH)?;
    let client_pml4 = compat::compat_pml4(client).ok_or(Errno::ESRCH)?;
    let window =
        compat::with_pid_compat(client, |cs| Arc::clone(&cs.ipc_window)).ok_or(Errno::ESRCH)?;
    let span = pages.checked_mul(PAGE_SIZE).ok_or(Errno::ENOMEM)?;
    let base = window.lock().alloc(span, PAGE_SIZE).ok_or(Errno::ENOMEM)?;

    let mut flags = PageTableFlags::PRESENT
        | PageTableFlags::USER_ACCESSIBLE
        | PageTableFlags::NO_EXECUTE
        | vmm::SHARED_BIT;
    if writable {
        flags |= PageTableFlags::WRITABLE;
    }

    let mut done: u64 = 0;
    let mut fail: Option<Errno> = None;
    let caller_cr3 = vmm::current_pml4_phys();
    crate::arch::cpu::without_interrupts(|| {
        for i in 0..pages {
            let Some(phys) = vmm::virt_to_phys_in(server_pml4, server_va + i * PAGE_SIZE) else {
                fail = Some(Errno::EFAULT);
                break;
            };
            let frame = phys & !(PAGE_SIZE - 1);
            let mmio = vmm::leaf_flags_in(server_pml4, server_va + i * PAGE_SIZE)
                .map(|f| f.contains(vmm::MMIO_BIT))
                .unwrap_or(false);
            if !mmio {
                pmm::cow_ref(frame);
            }
            let page_flags = if mmio { flags | vmm::MMIO_BIT } else { flags };
            // SAFETY: client_pml4 принадлежит живущему клиенту (он блокирован
            // в ожидании ответа), верхняя половина таблиц ядерная; прерывания
            // замаскированы, исходный CR3 восстанавливается ниже.
            let mapped = unsafe {
                vmm::load_cr3(client_pml4);
                let r = vmm::map(frame, base + i * PAGE_SIZE, page_flags);
                vmm::load_cr3(caller_cr3);
                r
            };
            if mapped.is_err() {
                // Кадр остаётся за сервером: отпускаем только нашу ссылку.
                if !mmio {
                    let _ = pmm::cow_unref(frame);
                }
                fail = Some(Errno::ENOMEM);
                break;
            }
            done += 1;
        }
    });
    if let Some(e) = fail {
        // Откат: снять уже установленные маппинги, не освобождая кадры сервера.
        crate::arch::cpu::without_interrupts(|| {
            // SAFETY: та же дисциплина, что выше.
            unsafe {
                vmm::load_cr3(client_pml4);
                for i in 0..done {
                    drop_borrowed_mapping(base + i * PAGE_SIZE);
                }
                vmm::load_cr3(caller_cr3);
            }
        });
        window.lock().free(base, span);
        return Err(e);
    }
    Ok(base)
}

/// Снять временное IPC-отображение, отпустив только ссылку, взятую при fmap:
/// кадр принадлежит серверу и не может быть освобождён здесь.
fn drop_borrowed_mapping(va: u64) {
    if let Some(pte) = vmm::walk_pte(va) {
        let flags = pte.flags();
        let frame = pte.addr().as_u64();
        let _ = vmm::unmap(va);
        if !flags.contains(vmm::MMIO_BIT) {
            let _ = pmm::cow_unref(frame);
        }
    }
}

/// Серверная половина: ответить по tag, скопировать CQE в слот клиента и
/// отпустить захваты.
pub fn respond(scheme: &Arc<Scheme>, cqe: &Cqe) -> Result<(), Errno> {
    let call = scheme.calls.lock().remove(&cqe.tag).ok_or(Errno::EINVAL)?;
    let cqe_map = call.cqe.ok_or(Errno::EINVAL)?;
    let mut cqe = *cqe;
    if let Some((len, prot)) = call.mmap {
        if cqe.opcode != abi::CQE_OP_PROVIDE_MMAP {
            if let Some(payload) = call.payload {
                payload.release();
            }
            cqe_map.release();
            return Err(Errno::EINVAL);
        }
        let pages = len.div_ceil(PAGE_SIZE);
        let writable = prot & abi::PROT_WRITE != 0;
        match map_server_pages_into_client(call.client, cqe.extra[0], pages, writable) {
            Ok(va) => {
                cqe.result = va as i64;
                cqe.extra[1] = pages;
            }
            Err(e) => {
                if let Some(payload) = call.payload {
                    payload.release();
                }
                cqe_map.release();
                return Err(e);
            }
        }
    }
    // Payload первым: для write-направления release копирует данные клиенту.
    if let Some(payload) = call.payload {
        payload.release();
    }
    let ptr = cqe_map.user_ptr();
    // SAFETY: ptr — живое отображение в текущем (серверном) адресном
    // пространстве, удерживаемое захватом; CQE пишется целиком в 32 байта,
    // которые покрывает диапазон.
    unsafe {
        core::ptr::copy_nonoverlapping(&cqe as *const Cqe as *const u8, ptr as *mut u8, CQE_SIZE);
    }
    cqe_map.release();
    scheme.completed.lock().insert(cqe.tag);
    Ok(())
}

/// Забрать отметку о готовом ответе (для блокирующего клиента).
pub fn take_completed(scheme: &Arc<Scheme>, tag: u32) -> bool {
    scheme.completed.lock().remove(&tag)
}

/// Клиентская половина: отправить SQE и ждать, пока сервер ответит.
///
/// Спит по тикам, поэтому сервер успевает выполняться; остановка/убийство
/// клиента в ожидании обрабатывается обычным путём планировщика.
pub fn submit_and_wait(
    scheme: &Arc<Scheme>,
    client: u64,
    sqe: &mut Sqe,
    cqe_ptr: u64,
) -> Result<u32, Errno> {
    let tag = submit(scheme, client, sqe, cqe_ptr)?;
    while !take_completed(scheme, tag) {
        scheduler::sleep_ticks(1);
    }
    Ok(tag)
}

/// `SYS_CALL(fd, sqe*, cqe*, flags, meta*)`.
///
/// `flags == 0` — сервер принимает запрос (`sqe*` — выходной буфер SQE).
/// `flags & CALL_FLAG_RESPOND` — сервер отвечает (`cqe*` — входной буфер CQE).
/// `flags & CALL_FLAG_SUBMIT` — клиент отправляет SQE (`sqe*` входной) и
/// блокируется до CQE в своём `cqe*`-слоте.
pub fn sys_call(fd: u64, sqe_ptr: u64, cqe_ptr: u64, flags: u64, meta: u64) -> Result<u64, Errno> {
    let scheme = scheme_from_fd(fd as u32)?;
    if flags & !abi::CALL_FLAGS_KNOWN != 0 || meta != 0 {
        return Err(Errno::EINVAL);
    }
    if flags & abi::CALL_FLAG_SUBMIT != 0 {
        if flags & abi::CALL_FLAG_RESPOND != 0 || sqe_ptr == 0 || cqe_ptr == 0 {
            return Err(Errno::EINVAL);
        }
        crate::arch::x86_64::linux::mem_sys::populate_user_in(sqe_ptr, SQE_SIZE as u64)?;
        let bytes = checked_user_bytes(sqe_ptr, SQE_SIZE as u64)?;
        let mut sqe = abi::decode_sqe(&bytes).map_err(|_| Errno::EINVAL)?;
        abi::validate_sqe(&sqe).map_err(|_| Errno::EINVAL)?;
        if check_user_range(cqe_ptr, CQE_SIZE as u64) != PtrCheck::Ok {
            return Err(Errno::EFAULT);
        }
        let tag = submit_and_wait(&scheme, scheduler::current_pid(), &mut sqe, cqe_ptr)?;
        return Ok(tag as u64);
    }
    if flags & abi::CALL_FLAG_RESPOND != 0 {
        if sqe_ptr != 0 || cqe_ptr == 0 {
            return Err(Errno::EINVAL);
        }
        crate::arch::x86_64::linux::mem_sys::populate_user_in(cqe_ptr, CQE_SIZE as u64)?;
        let bytes = checked_user_bytes(cqe_ptr, CQE_SIZE as u64)?;
        let cqe = abi::decode_cqe(&bytes).map_err(|_| Errno::EINVAL)?;
        respond(&scheme, &cqe)?;
        return Ok(0);
    }
    if cqe_ptr != 0 || sqe_ptr == 0 {
        return Err(Errno::EINVAL);
    }
    let mut sqe = Sqe::default();
    let tag = recv(&scheme, &mut sqe)?;
    let mut bytes = [0u8; SQE_SIZE];
    abi::encode_sqe(&sqe, &mut bytes).map_err(|_| Errno::EINVAL)?;
    crate::arch::x86_64::linux::mem_sys::populate_user_out(sqe_ptr, SQE_SIZE as u64)?;
    crate::arch::x86_64::linux::io_sys::copy_out_checked(sqe_ptr, &bytes)?;
    Ok(tag as u64)
}

/// Проверить диапазон и прочитать его из памяти вызывающего.
fn checked_user_bytes(ptr: u64, len: u64) -> Result<Vec<u8>, Errno> {
    if check_user_range(ptr, len) != PtrCheck::Ok {
        return Err(Errno::EFAULT);
    }
    Ok(crate::arch::x86_64::linux::io_sys::copy_in_pub(ptr, len))
}

/// Namespace схем: имя (`net`, `display`, …) → `SchemeId`.
///
/// Привязка живёт, пока имя не перепривязано: запись не держит схему, а
/// `lookup` вычищает мёртвые id.
static NAMESPACE: Spinlock<BTreeMap<String, SchemeId>> = Spinlock::new(BTreeMap::new());

/// Максимальная длина имени схемы.
pub const NAME_MAX: u64 = 64;

/// Допустимое имя схемы: `[A-Za-z0-9_-]{1,64}`.
pub fn name_is_valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() as u64 <= NAME_MAX
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Привязать имя схемы в namespace; `false` для недопустимого имени.
pub fn bind_name(name: &str, scheme: &Arc<Scheme>) -> bool {
    if !name_is_valid(name) {
        return false;
    }
    NAMESPACE.lock().insert(name.to_string(), scheme.id());
    true
}

/// Найти схему по имени (мёртвые id вычищаются через [`lookup`]).
pub fn lookup_name(name: &str) -> Option<Arc<Scheme>> {
    let id = *NAMESPACE.lock().get(name)?;
    let scheme = lookup(id);
    if scheme.is_none() {
        NAMESPACE.lock().remove(name);
    }
    scheme
}

/// Снять привязку имени.
pub fn unbind_name(name: &str) {
    NAMESPACE.lock().remove(name);
}

/// Число привязанных имён (диагностика/self-test).
pub fn bound_names() -> usize {
    NAMESPACE.lock().len()
}

/// `SYS_OPENAT(dirfd, path*, flags, mode)`: namespace-префикс перед VFS.
///
/// Путь вида `<name>:<number>[/…]` с привязанным `<name>` открывает «файл»
/// схемы: дескриптор несёт `(scheme, number)`, а не узел VFS. Любой другой путь
/// (в том числе неизвестный префикс) идёт обычным `openat`.
pub fn sys_ipc_openat(dirfd: u64, path_ptr: u64, flags: u64, mode: u64) -> Result<u64, Errno> {
    let path = crate::arch::x86_64::linux::io_sys::read_user_cstr(path_ptr)?;
    if let Some((name, rest)) = path.split_once(':') {
        if let Some(scheme) = lookup_name(name) {
            let number = rest
                .split('/')
                .next()
                .unwrap_or("")
                .parse::<u64>()
                .map_err(|_| Errno::ENOENT)?;
            let fd = compat::with_current_compat(|cs| {
                cs.fds.lock().alloc_with_flags(
                    OpenObject::SchemeLocal { scheme, number },
                    crate::task::fd::O_RDWR,
                )
            })
            .ok_or(Errno::ESRCH)??;
            if flags & crate::task::fd::O_CLOEXEC != 0 {
                compat::with_current_compat(|cs| cs.fds.lock().set_cloexec(fd, true));
            }
            return Ok(fd as u64);
        }
    }
    crate::arch::x86_64::linux::io_sys::sys_openat(dirfd, path_ptr, flags, mode)
}

/// `SYS_SCHEME_CREATE(flags, out_scheme_id, name*, name_len)`: создать схему
/// текущего процесса, вернуть capability-fd и (если `out != 0`) записать id.
///
/// `SCHEME_CREATE_BIND` дополнительно привязывает имя (`name*`, `name_len`) в
/// namespace. Неизвестные флаги, недопустимое имя и невалидный `out`
/// отвергаются; fd откатывается на любой ошибке после установки.
pub fn sys_scheme_create(flags: u64, out: u64, name_ptr: u64, name_len: u64) -> Result<u64, Errno> {
    if flags & !abi::SCHEME_CREATE_FLAGS_KNOWN != 0 {
        return Err(Errno::EINVAL);
    }
    let bind = flags & abi::SCHEME_CREATE_BIND != 0;
    let name = if bind {
        if name_ptr == 0 || name_len == 0 || name_len > NAME_MAX {
            return Err(Errno::EINVAL);
        }
        let bytes = checked_user_bytes(name_ptr, name_len)?;
        let name = String::from_utf8(bytes).map_err(|_| Errno::EINVAL)?;
        if !name_is_valid(&name) {
            return Err(Errno::EINVAL);
        }
        Some(name)
    } else {
        if name_ptr != 0 || name_len != 0 {
            return Err(Errno::EINVAL);
        }
        None
    };
    let owner = scheduler::current_pid();
    let scheme = create(owner);
    let id = scheme.id() as u64;
    let fd = compat::with_current_compat(|cs| {
        cs.fds.lock().alloc(OpenObject::Scheme(Arc::clone(&scheme)))
    })
    .ok_or(Errno::ESRCH)??;
    if let Some(name) = name.as_deref() {
        if !bind_name(name, &scheme) {
            let _ = compat::with_current_compat(|cs| cs.fds.lock().close(fd));
            return Err(Errno::EINVAL);
        }
    }
    if out != 0 {
        if let Err(e) = crate::arch::x86_64::linux::io_sys::copy_out_checked(out, &id.to_ne_bytes())
        {
            if let Some(name) = name.as_deref() {
                unbind_name(name);
            }
            let _ = compat::with_current_compat(|cs| cs.fds.lock().close(fd));
            return Err(e);
        }
    }
    Ok(fd as u64)
}
