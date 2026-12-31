//! Привязка имён и маршрутизация `NAME:NUMBER` до обычного пути VFS.

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::sync::Arc;

use super::{lookup, Scheme, SchemeId};
use crate::arch::x86_64::linux::{errno::Errno, io_sys};
use crate::sync::spinlock::Spinlock;
use crate::task::{
    compat,
    fd::{OpenObject, O_CLOEXEC, O_RDWR},
};

/// Namespace схем: имя (`net`, `display`, …) → `SchemeId`.
///
/// Привязка хранит только id. Время жизни схемы определяют её дескрипторы.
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
    let path = io_sys::read_user_cstr(path_ptr)?;
    if let Some((name, rest)) = path.split_once(':') {
        if let Some(scheme) = lookup_name(name) {
            let number = rest
                .split('/')
                .next()
                .unwrap_or("")
                .parse::<u64>()
                .map_err(|_| Errno::ENOENT)?;
            let fd = compat::with_current_compat(|cs| {
                cs.fds
                    .lock()
                    .alloc_with_flags(OpenObject::SchemeLocal { scheme, number }, O_RDWR)
            })
            .ok_or(Errno::ESRCH)??;
            if flags & O_CLOEXEC != 0 {
                compat::with_current_compat(|cs| cs.fds.lock().set_cloexec(fd, true));
            }
            return Ok(fd as u64);
        }
    }
    io_sys::sys_openat(dirfd, path_ptr, flags, mode)
}
