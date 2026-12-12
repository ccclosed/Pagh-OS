//! Userspace-scheme objects and their registry (гибридный IPC, этапы S5a–S5b).
//!
//! Ядро хранит только `SchemeId -> Weak<Scheme>`: владеет схемой дескриптор
//! (`OpenObject::Scheme`), а реестр не продлевает её жизнь. Объект держит
//! очереди SQE/CQE, kernel-assigned tag и состояния вызовов (захваченный payload
//! и CQE-слот клиента).

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::arch::x86_64::linux::errno::Errno;
use crate::arch::x86_64::linux::validate::{check_user_range, PtrCheck};
use crate::ipc::abi::{self, bind_caller, CallerCtx, Cqe, Sqe, CQE_SIZE, SQE_SIZE};
use crate::ipc::capture::{capture_user, CapturedRange};
use crate::ipc::pin::CaptureAccess;
use crate::sync::spinlock::Spinlock;
use crate::task::fd::OpenObject;
use crate::task::{compat, scheduler};

/// Идентификатор схемы в реестре (не fd и не capability сам по себе).
pub type SchemeId = u32;

/// Один вызов в полёте.
struct Call {
    /// CQE-слот клиента, захваченный на запись: ядро пишет ответ прямо в него.
    cqe: CapturedRange,
    /// Payload-диапазон клиента, если опкод его несёт.
    payload: Option<CapturedRange>,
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
    compat::with_current_compat(|cs| match cs.fds.get(fd) {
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
    let cqe = capture_user(client, cqe_ptr, CQE_SIZE as u64, CaptureAccess::Write)?;
    scheme.sq.lock().push_back(*sqe);
    scheme.calls.lock().insert(tag, Call { cqe, payload: None });
    Ok(tag)
}

/// Серверная половина: забрать SQE и захватить его payload в текущее
/// адресное пространство сервера.
pub fn recv(scheme: &Arc<Scheme>, sqe_out: &mut Sqe) -> Result<u32, Errno> {
    let mut sqe = scheme.sq.lock().pop_front().ok_or(Errno::EAGAIN)?;
    if let Some((ptr, len, access)) = payload_request(&sqe) {
        match capture_user(sqe.caller.pid as u64, ptr, len, access) {
            Ok(cap) => {
                sqe.args[1] = cap.user_ptr();
                let mut calls = scheme.calls.lock();
                match calls.get_mut(&sqe.tag) {
                    Some(call) => call.payload = Some(cap),
                    None => {
                        drop(calls);
                        cap.release();
                        scheme.sq.lock().push_front(sqe);
                        return Err(Errno::EINVAL);
                    }
                }
            }
            Err(e) => {
                scheme.sq.lock().push_front(sqe);
                return Err(e);
            }
        }
    }
    *sqe_out = sqe;
    Ok(sqe.tag)
}

/// Серверная половина: ответить по tag, скопировать CQE клиенту и отпустить
/// захваты.
pub fn respond(scheme: &Arc<Scheme>, cqe: &Cqe) -> Result<(), Errno> {
    let call = scheme.calls.lock().remove(&cqe.tag).ok_or(Errno::EINVAL)?;
    // Payload первым: для write-направления release копирует данные клиенту.
    if let Some(payload) = call.payload {
        payload.release();
    }
    let ptr = call.cqe.user_ptr();
    // SAFETY: ptr — живое отображение в текущем (серверном) адресном
    // пространстве, удерживаемое захватом; CQE пишется целиком в 32 байта,
    // которые покрывает диапазон.
    unsafe {
        core::ptr::copy_nonoverlapping(cqe as *const Cqe as *const u8, ptr as *mut u8, CQE_SIZE);
    }
    call.cqe.release();
    Ok(())
}

/// `SYS_CALL(fd, sqe*, cqe*, flags, meta*)`.
///
/// `flags == 0` — сервер принимает запрос (`sqe*` — выходной буфер SQE).
/// `flags & CALL_FLAG_RESPOND` — сервер отвечает (`cqe*` — входной буфер CQE).
pub fn sys_call(fd: u64, sqe_ptr: u64, cqe_ptr: u64, flags: u64, _meta: u64) -> Result<u64, Errno> {
    let scheme = scheme_from_fd(fd as u32)?;
    if flags & !abi::CALL_FLAGS_KNOWN != 0 {
        return Err(Errno::EINVAL);
    }
    if flags & abi::CALL_FLAG_RESPOND != 0 {
        if sqe_ptr != 0 {
            return Err(Errno::EINVAL);
        }
        crate::arch::x86_64::linux::mem_sys::populate_user_in(cqe_ptr, CQE_SIZE as u64)?;
        let bytes = checked_user_bytes(cqe_ptr, CQE_SIZE as u64)?;
        let cqe = abi::decode_cqe(&bytes).map_err(|_| Errno::EINVAL)?;
        respond(&scheme, &cqe)?;
        return Ok(0);
    }
    if cqe_ptr != 0 {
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

/// `SYS_SCHEME_CREATE(flags, out_scheme_id)`: создать схему текущего процесса,
/// вернуть capability-fd и (если `out != 0`) записать id по указателю.
///
/// `flags` пока не определены: ненулевое значение — `EINVAL`, а не «на будущее».
pub fn sys_scheme_create(flags: u64, out: u64) -> Result<u64, Errno> {
    if flags != 0 {
        return Err(Errno::EINVAL);
    }
    let owner = scheduler::current_pid();
    let scheme = create(owner);
    let id = scheme.id() as u64;
    let fd = compat::with_current_compat(|cs| cs.fds.alloc(OpenObject::Scheme(scheme)))
        .ok_or(Errno::ESRCH)??;
    if out != 0 {
        if let Err(e) = crate::arch::x86_64::linux::io_sys::copy_out_checked(out, &id.to_ne_bytes())
        {
            let _ = compat::with_current_compat(|cs| cs.fds.close(fd));
            return Err(e);
        }
    }
    Ok(fd as u64)
}
