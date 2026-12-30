//! POSIX-блокировки обычных файлов. Порядок локов: compat → fds → STATE.
//! Чтение размера, доступ к памяти пользователя и сон выполняются без них.

use super::record_lock::{
    self, FileId, Lock, Locks, Range, FLOCK_SIZE, F_GETLK, F_RDLCK, F_SETLKW, F_UNLCK, F_WRLCK,
};
use super::{check_user_ptr, check_user_ptr_writable, errno::Errno, io_sys, mem_sys, signal};
use crate::sync::spinlock::Spinlock;
use crate::task::{compat, fd::OpenObject, scheduler};
use alloc::collections::BTreeMap;
use alloc::sync::Arc;

struct State {
    held: Locks,
    /// tid → (таблица ожидающего, таблица держателя).
    waits: BTreeMap<u64, (u64, u64)>,
}
static STATE: Spinlock<State> = Spinlock::new(State {
    held: Locks::new(),
    waits: BTreeMap::new(),
});

pub(crate) fn release(owner: u64, file: Option<FileId>) {
    let mut state = STATE.lock();
    state.held.release(owner, file);
    if file.is_none() {
        state.waits.retain(|_, (a, b)| *a != owner && *b != owner);
    }
}

pub(crate) fn cancel_wait(tid: u64) {
    STATE.lock().waits.remove(&tid);
}

pub(super) fn fcntl(fd: u32, cmd: u64, arg: u64) -> Result<u64, Errno> {
    let (node, offset, flags, owner, pid) = compat::with_current_compat(|cs| {
        let table = cs.fds.lock();
        let Some(OpenObject::File { node, offset, .. }) = table.get(fd) else {
            return Err(Errno::EBADF);
        };
        Ok((
            Arc::clone(node),
            *offset,
            table.open_flags(fd).ok_or(Errno::EBADF)?,
            table.lock_owner,
            cs.tgid as i32,
        ))
    })
    .ok_or(Errno::EBADF)??;
    let file = node.lock_identity().ok_or(Errno::EOPNOTSUPP)?;
    mem_sys::populate_user_in(arg, FLOCK_SIZE as u64)?;
    let mut raw = crate::arch::cpu::without_interrupts(|| -> Result<_, Errno> {
        check_user_ptr(arg, FLOCK_SIZE as u64)?;
        // SAFETY: все 32 байта проверены, без вытеснения поток CLONE_VM не
        // может снять отображение между проверкой и невыровненным чтением.
        Ok(unsafe { core::ptr::read_unaligned(arg as *const [u8; FLOCK_SIZE]) })
    })?;
    let size = if i16::from_ne_bytes([raw[2], raw[3]]) == 2 {
        node.size()
    } else {
        0
    };
    let range = Range::decode(&raw, offset, size)?;
    let req = Lock {
        file,
        owner,
        pid,
        range,
    };
    if cmd == F_GETLK {
        if range.kind == F_UNLCK {
            return Err(Errno::EINVAL);
        }
        check_user_ptr_writable(arg, FLOCK_SIZE as u64)?;
        let conflict = STATE.lock().held.conflict(req);
        record_lock::report(&mut raw, conflict);
        crate::arch::cpu::without_interrupts(|| io_sys::copy_out_checked(arg, &raw))?;
        return Ok(0);
    }
    match (range.kind, flags & 3) {
        (F_RDLCK, 1 | 3) | (F_WRLCK, 0 | 3) => return Err(Errno::EBADF),
        _ => {}
    }
    let tid = scheduler::current_pid();
    loop {
        // Проверить, что соседний поток не закрыл или не подменил fd во время
        // ожидания. Проверка и захват неразрывны относительно close/dup2.
        let acquired = compat::with_current_compat(|cs| {
            let table = cs.fds.lock();
            if table.lock_owner != owner || !matches!(table.get(fd), Some(OpenObject::File {node: live,..}) if Arc::ptr_eq(&node, live)) {
                return Err(Errno::EBADF);
            }
            let mut state = STATE.lock();
            match state.held.set(req) {
                Err(Errno::EAGAIN) if cmd == F_SETLKW => {
                    let holder = state.held.conflict(req).ok_or(Errno::EAGAIN)?.owner;
                    let mut blocker = holder;
                    // Как в Linux, ограничиваем глубину поиска цикла ожидания.
                    for _ in 0..10 {
                        if blocker == owner { return Err(Errno::EDEADLK); }
                        let Some(&(_, next)) = state.waits.values().find(|(from,_)| *from == blocker) else { break };
                        blocker = next;
                    }
                    state.waits.insert(tid, (owner, holder));
                    Ok(false)
                }
                other => other.map(|_| true),
            }
        }).ok_or(Errno::EBADF)??;
        if acquired {
            return Ok(0);
        }
        if signal::has_deliverable_current() {
            cancel_wait(tid);
            return Err(Errno::EINTR);
        }
        scheduler::sleep_ticks(1);
        cancel_wait(tid);
    }
}
