//! Проверка готовности дескрипторов для poll, ppoll, select и pselect6.

use super::*;
use crate::arch::x86_64::linux::signal;

const POLLIN: i16 = 0x001;
const POLLOUT: i16 = 0x004;
const POLLERR: i16 = 0x008;
const POLLHUP: i16 = 0x010;
const POLLNVAL: i16 = 0x020;

fn poll_revents(fd: i32, events: i16) -> i16 {
    if fd < 0 {
        return 0;
    }
    match resolve_fd(fd as u32) {
        None => POLLNVAL,
        Some(Resolved::InetTcp(t)) => t.readiness(events as u32) as i16,
        Some(Resolved::InetUdp(u)) => u.readiness(events as u32) as i16,
        Some(Resolved::PipeRead(e)) => {
            let mut o = if e.read_ready() { events & POLLIN } else { 0 };
            if e.peer_closed() {
                o |= POLLHUP
            }
            o
        }
        Some(Resolved::PipeWrite(e)) => {
            let mut o = if e.write_ready() { events & POLLOUT } else { 0 };
            if e.peer_closed() {
                o |= POLLERR
            }
            o
        }
        Some(Resolved::Socket { rx, tx }) => {
            let mut o = 0i16;
            if rx.read_ready() {
                o |= events & POLLIN
            }
            if tx.write_ready() {
                o |= events & POLLOUT
            }
            if rx.peer_closed() {
                o |= POLLHUP
            }
            o
        }
        Some(Resolved::Stdin) => {
            if stdin_input_available() {
                events & POLLIN
            } else {
                0
            }
        }
        Some(Resolved::Console) => events & POLLOUT,
        Some(Resolved::Signalfd(mask)) => {
            if crate::task::compat::signalfd_readable(mask) {
                events & POLLIN
            } else {
                0
            }
        }
        Some(Resolved::Timerfd(state)) => {
            if state.lock().pending(crate::task::scheduler::ticks()) > 0 {
                events & POLLIN
            } else {
                0
            }
        }
        Some(Resolved::Eventfd { val, .. }) => {
            let v = val.lock();
            if *v > 0 {
                events & POLLIN
            } else {
                0
            }
        }
        Some(Resolved::Epoll) => 0,
        Some(Resolved::File { node, .. }) => {
            if let Some(q) = node.notifications() {
                return if q.ready() { events & POLLIN } else { 0 };
            }
            if node.is_evdev() {
                // evdev: POLLIN ровно когда в очереди есть событие.
                if crate::drivers::evdev::has_events() {
                    events & POLLIN
                } else {
                    0
                }
            } else if node.is_uevent() {
                // uevent: POLLIN ровно когда ring непуст.
                if crate::drivers::usb_uevent::has_events() {
                    events & POLLIN
                } else {
                    0
                }
            } else if node.is_fbdev() {
                // Фреймбуфер всегда готов к записи (mmap — отдельный путь).
                events & POLLOUT
            } else {
                events & (POLLIN | POLLOUT)
            }
        }
        Some(Resolved::Dir) => events & (POLLIN | POLLOUT),
    }
}
/// Опубликовать ядерную копию массива pollfd в пользовательский указатель,
/// ПОЧЕМУ: `poll`/`ppoll` могут блокироваться на неограниченное время; массив
fn publish_pollfds(fds: u64, bytes: u64, kfds: &[u8]) -> Result<(), Errno> {
    check_user_ptr_writable(fds, bytes)?;
    copy_out(fds, kfds)
}

pub fn sys_poll(fds: u64, nfds: u64, timeout: u64) -> Result<u64, Errno> {
    const SZ: u64 = 8;
    if nfds > 1024 {
        return Err(Errno::EINVAL);
    }
    let bytes = nfds.checked_mul(SZ).ok_or(Errno::EINVAL)?;
    check_user_ptr(fds, bytes)?;
    // Массив pollfd — память пользователя, и каждая итерация ожидания раньше
    let mut kfds = copy_in(fds, bytes)?;
    let ms = timeout as i64;
    let deadline = if ms < 0 {
        None
    } else {
        Some(crate::task::scheduler::ticks().saturating_add((ms as u64).saturating_add(9) / 10))
    };
    loop {
        // Проверка живости после каждой уступки CPU (и до первого сканирования):
        // syscall не должен блокироваться на буфере, которым вызывающий уже не
        // владеет. Диапазон, снятый соседним потоком, — это -EFAULT, точно как
        check_user_ptr(fds, bytes)?;
        let mut ready = 0;
        for i in 0..nfds {
            let off = (i * SZ) as usize;
            // `off + 8 <= kfds.len()` по построению (`nfds * 8` байт).
            let fd = i32::from_ne_bytes([kfds[off], kfds[off + 1], kfds[off + 2], kfds[off + 3]]);
            let ev = i16::from_ne_bytes([kfds[off + 4], kfds[off + 5]]);
            let rev = poll_revents(fd, ev);
            kfds[off + 6..off + 8].copy_from_slice(&rev.to_ne_bytes());
            if rev != 0 {
                ready += 1
            }
        }
        if ready != 0 || ms == 0 {
            publish_pollfds(fds, bytes, &kfds)?;
            return Ok(ready);
        }
        if let Some(end) = deadline {
            if crate::task::scheduler::ticks() >= end {
                // Таймаут: Linux оставляет все поля revents нулевыми — именно это
                publish_pollfds(fds, bytes, &kfds)?;
                return Ok(0);
            }
        }
        if signal::has_deliverable_current() {
            return Err(Errno::EINTR);
        }
        crate::task::scheduler::yield_current()
    }
}

// ---------------------------------------------------------------------------
const FDSET_WORDS: usize = 16; // 1024 fd, как FD_SETSIZE

fn select_ready(fd: u64, want_write: bool) -> bool {
    match resolve_fd(fd as u32) {
        None => true, // сообщить готовность; следующая операция вернёт EBADF
        Some(Resolved::InetTcp(t)) => {
            t.readiness(if want_write { POLLOUT } else { POLLIN } as u32) != 0
        }
        Some(Resolved::InetUdp(u)) => want_write || u.next_len().is_some(),
        Some(Resolved::Stdin) => !want_write && stdin_input_available(),
        Some(Resolved::Console) => true,
        Some(Resolved::PipeRead(e)) => !want_write && (e.read_ready() || e.peer_closed()),
        Some(Resolved::PipeWrite(e)) => want_write && (e.write_ready() || e.peer_closed()),
        Some(Resolved::Socket { rx, tx }) => {
            if want_write {
                tx.write_ready() || tx.peer_closed()
            } else {
                rx.read_ready() || rx.peer_closed()
            }
        }
        Some(Resolved::Signalfd(mask)) => {
            !want_write && crate::task::compat::signalfd_readable(mask)
        }
        Some(Resolved::Timerfd(state)) => {
            !want_write && state.lock().pending(crate::task::scheduler::ticks()) > 0
        }
        Some(Resolved::Eventfd { val, .. }) => {
            !want_write && {
                let v = val.lock();
                *v > 0
            }
        }
        Some(Resolved::Epoll) => false,
        Some(Resolved::File { node, .. }) => {
            if let Some(q) = node.notifications() {
                return !want_write && q.ready();
            }
            if node.is_evdev() {
                !want_write && crate::drivers::evdev::has_events()
            } else if node.is_uevent() {
                !want_write && crate::drivers::usb_uevent::has_events()
            } else {
                true
            }
        }
        Some(Resolved::Dir) => true,
    }
}

fn load_fdset(ptr: u64, nfds: u64) -> Result<[u64; FDSET_WORDS], Errno> {
    let mut set = [0u64; FDSET_WORDS];
    if ptr == 0 {
        return Ok(set);
    }
    let words = ((nfds + 63) / 64) as usize;
    check_user_ptr(ptr, (words as u64) * 8)?;
    for w in 0..words {
        set[w] = unsafe { *((ptr + (w as u64) * 8) as *const u64) };
    }
    Ok(set)
}

/// Записать один результирующий fdset по указателю, который УЖЕ проверен
fn store_fdset(ptr: u64, nfds: u64, set: &[u64; FDSET_WORDS]) {
    if ptr == 0 {
        return;
    }
    let words = ((nfds + 63) / 64) as usize;
    for w in 0..words {
        unsafe { *((ptr + (w as u64) * 8) as *mut u64) = set[w] };
    }
}

/// Опубликовать три результирующих fdset `select(2)`, заново проверив каждый
/// ПОЧЕМУ: `select`/`pselect6` блокируются на неограниченное время, уступая
fn check_fdsets_out(nfds: u64, readfds: u64, writefds: u64, exceptfds: u64) -> Result<(), Errno> {
    let bytes = ((nfds + 63) / 64) * 8;
    for ptr in [readfds, writefds, exceptfds] {
        if ptr != 0 {
            check_user_ptr(ptr, bytes)?;
        }
    }
    Ok(())
}

fn store_fdsets(
    nfds: u64,
    readfds: u64,
    writefds: u64,
    exceptfds: u64,
    got_r: &[u64; FDSET_WORDS],
    got_w: &[u64; FDSET_WORDS],
) -> Result<(), Errno> {
    check_fdsets_out(nfds, readfds, writefds, exceptfds)?;
    store_fdset(readfds, nfds, got_r);
    store_fdset(writefds, nfds, got_w);
    // Исключительных условий на этом слое не бывает; сообщаем пустой набор.
    store_fdset(exceptfds, nfds, &[0u64; FDSET_WORDS]);
    Ok(())
}

fn do_select(
    nfds: u64,
    readfds: u64,
    writefds: u64,
    exceptfds: u64,
    timeout_ms: Option<i64>,
) -> Result<u64, Errno> {
    let nfds = nfds.min(1024);
    let want_r = load_fdset(readfds, nfds)?;
    let want_w = load_fdset(writefds, nfds)?;
    let _ = load_fdset(exceptfds, nfds)?; // исключительные условия здесь не срабатывают
    let deadline = match timeout_ms {
        None => None,
        Some(ms) if ms <= 0 => Some(0), // просканировать раз, затем таймаут
        Some(ms) => Some(
            crate::task::scheduler::ticks().saturating_add(((ms as u64).saturating_add(9)) / 10),
        ),
    };
    loop {
        // Проверка живости после каждой уступки CPU: цикл работает с ядерными
        // fdset, обязан превратиться в -EFAULT на следующей итерации, а не в
        check_fdsets_out(nfds, readfds, writefds, exceptfds)?;
        let mut got_r = [0u64; FDSET_WORDS];
        let mut got_w = [0u64; FDSET_WORDS];
        let mut ready = 0u64;
        for fd in 0..nfds {
            let (w, b) = ((fd / 64) as usize, 1u64 << (fd % 64));
            if want_r[w] & b != 0 && select_ready(fd, false) {
                got_r[w] |= b;
                ready += 1;
            }
            if want_w[w] & b != 0 && select_ready(fd, true) {
                got_w[w] |= b;
                ready += 1;
            }
        }
        let timed_out = match deadline {
            Some(end) => crate::task::scheduler::ticks() >= end,
            None => false,
        };
        if ready != 0 || timed_out {
            // Перепроверить выходы после (возможно, долгого) ожидания выше —
            store_fdsets(nfds, readfds, writefds, exceptfds, &got_r, &got_w)?;
            return Ok(ready);
        }
        if signal::has_deliverable_current() {
            return Err(Errno::EINTR);
        }
        crate::task::scheduler::yield_current();
    }
}

/// `pselect6` (270): таймаут — `struct timespec`; sigmask игнорируется
pub fn sys_pselect6(
    nfds: u64,
    readfds: u64,
    writefds: u64,
    exceptfds: u64,
    timeout: u64,
    _sigmask: u64,
) -> Result<u64, Errno> {
    let ms = if timeout == 0 {
        None
    } else {
        check_user_ptr(timeout, 16)?;
        let sec = unsafe { *(timeout as *const i64) };
        let nsec = unsafe { *((timeout + 8) as *const i64) };
        Some(sec.saturating_mul(1000).saturating_add(nsec / 1_000_000))
    };
    do_select(nfds, readfds, writefds, exceptfds, ms)
}

/// `select` (23): таймаут — `struct timeval`.
pub fn sys_select(
    nfds: u64,
    readfds: u64,
    writefds: u64,
    exceptfds: u64,
    timeout: u64,
) -> Result<u64, Errno> {
    let ms = if timeout == 0 {
        None
    } else {
        check_user_ptr(timeout, 16)?;
        let sec = unsafe { *(timeout as *const i64) };
        let usec = unsafe { *((timeout + 8) as *const i64) };
        Some(sec.saturating_mul(1000).saturating_add(usec / 1_000))
    };
    do_select(nfds, readfds, writefds, exceptfds, ms)
}

/// `ppoll` (271): `poll` с таймаутом `struct timespec`; sigmask игнорируется.
pub fn sys_ppoll(fds: u64, nfds: u64, ts: u64, _sigmask: u64) -> Result<u64, Errno> {
    let ms: i64 = if ts == 0 {
        -1
    } else {
        check_user_ptr(ts, 16)?;
        let sec = unsafe { *(ts as *const i64) };
        let nsec = unsafe { *((ts + 8) as *const i64) };
        sec.saturating_mul(1000).saturating_add(nsec / 1_000_000)
    };
    sys_poll(fds, nfds, ms as u64)
}
