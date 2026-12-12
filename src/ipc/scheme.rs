//! Userspace-scheme objects and their registry (гибридный IPC, этап S5).
//!
//! Ядро хранит только `SchemeId -> Weak<Scheme>`: владеет схемой дескриптор
//! (`OpenObject::Scheme`), а реестр не продлевает её жизнь. Очереди `sq`/`cq`
//! и назначение `tag` живут в объекте; доставку SQE и ожидание CQE делает
//! `SYS_CALL` (S5b).

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use core::sync::atomic::{AtomicU32, Ordering};

use crate::arch::x86_64::linux::errno::Errno;
use crate::ipc::abi::{Cqe, Sqe};
use crate::sync::spinlock::Spinlock;
use crate::task::fd::OpenObject;
use crate::task::{compat, scheduler};

/// Идентификатор схемы в реестре (не fd и не capability сам по себе).
pub type SchemeId = u32;

/// Userspace-схема: сервер владеет ею через fd, ядро маршрутизирует вызовы.
pub struct Scheme {
    id: SchemeId,
    /// pid процесса-сервера, создавшего схему.
    owner: u64,
    /// kernel -> server: запросы, ждущие обработки.
    sq: Spinlock<VecDeque<Sqe>>,
    /// server -> kernel: ответы.
    cq: Spinlock<VecDeque<Cqe>>,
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

    /// Забрать запрос сервером (S5b).
    pub fn pop_sqe(&self) -> Option<Sqe> {
        self.sq.lock().pop_front()
    }

    /// Ответить клиенту.
    pub fn push_cqe(&self, cqe: Cqe) {
        self.cq.lock().push_back(cqe);
    }

    /// Забрать ответ клиентом (S5b).
    pub fn pop_cqe(&self) -> Option<Cqe> {
        self.cq.lock().pop_front()
    }

    /// Есть ли готовый ответ (для poll/блокирующего ожидания).
    pub fn cq_ready(&self) -> bool {
        !self.cq.lock().is_empty()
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
