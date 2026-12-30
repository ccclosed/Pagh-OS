//! Эффективные обработчики файловых I/O syscall'ов Linux.
//! держат этот лок во время вызова VFS: дескриптор резолвится (клонируется
//! `Arc<dyn VfsNode>`, снимается смещение) под локом, лок отпускается,
//! выполняется I/O, затем лок ненадолго берётся снова для фиксации смещения.
#![allow(dead_code)]

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use crate::task::compat;
use crate::task::fd::{OpenObject, PipeEndpoint, PipeReadResult, PipeWriteResult};
use crate::vfs::memfd::MemFd;
use crate::vfs::{self, VfsNode};

use super::cred::{Access, Creds};
use super::dirent::{d_type_for, dirent_reclen, encode_dirent64};
use super::errno::Errno;
use super::io::{plan_lseek, plan_read};
use super::net_if_sys;
use super::rand_clock::FileTimeUpdate;
use super::{check_user_ptr, check_user_ptr_bounds, check_user_ptr_writable};
// Два ioctl foreground-группы (`tcgetpgrp`/`tcsetpgrp`), как и бит `TOSTOP`,
use super::stat::{encode_stat, LinuxStat, S_IFDIR, S_IFLNK, S_IFREG};
use super::tty::{TIOCGPGRP, TIOCSPGRP, TOSTOP};
use super::unix_sock;

/// Биты типа `st_mode` для символьного устройства (консоль/stdin), чтобы
const S_IFCHR: u32 = 0o020000;
const S_IFBLK: u32 = 0o060000;

/// Биты типа `st_mode` для сокета (концы socketpair).
const S_IFSOCK: u32 = 0o140000;

/// Максимум байт, принимаемый `read`/`write`, как `int` в Linux (R2.2,
const COUNT_MAX: u64 = 0x7FFF_FFFF;

/// Сентинел «текущий рабочий каталог» для dir fd в `openat`.
const AT_FDCWD: u64 = (-100i64) as u64;
/// Флаг `faccessat`: проверять по effective id, а не по real id.
const AT_EACCESS: u64 = 0x200;

/// Флаг `newfstatat`: не разыменовывать конечную символическую ссылку (`lstat`).
const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
/// Флаг `unlinkat`: удалить каталог, а не файл.
const AT_REMOVEDIR: u64 = 0x200;

/// Права по умолчанию для regular-файла на ext2. Всё работает под root
const DEFAULT_FILE_PERMS: u32 = 0o755;

/// Дескриптор, сведённый к конкретной цели и отвязанный от лока
/// `COMPAT_STATES`, чтобы последующий (возможно, блокирующий) I/O шёл без лока.
enum Resolved {
    /// fd 1/2 — консоль ядра.
    Console,
    /// fd 0 — стандартный ввод (не для записи).
    Stdin,
    /// Regular-файл на ext2: клонированный узел и смещение на момент резолва.
    File {
        node: Arc<dyn VfsNode>,
        offset: u64,
    },
    PipeRead(Arc<PipeEndpoint>),
    PipeWrite(Arc<PipeEndpoint>),
    /// Один конец AF_UNIX socketpair (rx — входящий, tx — исходящий).
    Socket {
        rx: Arc<PipeEndpoint>,
        tx: Arc<PipeEndpoint>,
    },
    /// Экземпляр timerfd.
    Timerfd(Arc<crate::sync::spinlock::Spinlock<crate::task::fd::TimerfdState>>),
    /// Экземпляр signalfd и снимок его маски.
    Signalfd(u64),
    /// Счётчик eventfd.
    Eventfd {
        val: Arc<crate::sync::spinlock::Spinlock<u64>>,
        semaphore: bool,
    },
    /// Экземпляр epoll (напрямую через read/write не читается и не пишется).
    Epoll,
    /// AF_INET TCP поверх собственного стека (данные — через примитивы net::).
    InetTcp(Arc<crate::arch::x86_64::linux::inet_sock::InetTcp>),
    /// AF_INET UDP поверх собственного стека.
    InetUdp(Arc<crate::arch::x86_64::linux::inet_sock::InetUdp>),
    /// Открытый каталог (не байтовый поток): read/write/pread/pwrite отклоняются.
    Dir,
}

pub(crate) fn copy_in_pub(buf: u64, count: u64) -> alloc::vec::Vec<u8> {
    // Мелкие фиксированные записи соседних модулей (sigset 8, timespec 32,
    let mut out = vec![0u8; count as usize];
    if count > 0 {
        // SAFETY: диапазон проверен вызывающим (`check_user_ptr`), а активный
        // CR3 — user PML4 вызывающего процесса, поэтому источник читаем.
        unsafe {
            core::ptr::copy_nonoverlapping(buf as *const u8, out.as_mut_ptr(), count as usize);
        }
    }
    out
}
pub(crate) fn copy_out_pub(buf: u64, data: &[u8]) -> Result<(), Errno> {
    copy_out(buf, data)
}

/// Повторно проверить `ptr` на `src.len()` байт и скопировать `src` наружу.
/// ПОЧЕМУ: если проверить буфер один раз на входе, а затем блокироваться в
/// цикле `yield_current()`, остаётся окно TOCTOU — соседний поток `CLONE_VM`
pub(crate) fn copy_out_checked(ptr: u64, src: &[u8]) -> Result<(), Errno> {
    check_user_ptr_writable(ptr, src.len() as u64)?;
    copy_out(ptr, src)
}

/// Опубликовать `src` в пользовательский приёмник `read(2)`/`readv(2)`/
/// ПОЧЕМУ не `copy_out_checked` напрямую: приёмник `read(2)` у реальных
/// TOCTOU-контракт сохраняется: страница, ставшая read-only или исчезнувшая,
pub(super) fn publish_read(ptr: u64, src: &[u8]) -> Result<(), Errno> {
    super::mem_sys::populate_user_out(ptr, src.len() as u64)?;
    copy_out_checked(ptr, src)
}

/// Свести ошибку записи в VFS к errno.
fn write_errno(e: crate::vfs::VfsError) -> Errno {
    match e {
        crate::vfs::VfsError::ReadOnly => Errno::EROFS,
        crate::vfs::VfsError::NotSupported => Errno::EACCES,
        // `/dev/full`: Linux отвечает ENOSPC, и POSIX-программы полагаются на
        crate::vfs::VfsError::NoSpace => Errno::ENOSPC,
        _ => Errno::EINVAL,
    }
}

/// Человекочитаемый вид дескриптора для watchdog/телеметрии.
pub(crate) fn fd_kind(fd: u64) -> &'static str {
    match resolve_fd(fd as u32) {
        None => "closed",
        Some(Resolved::Stdin) => "stdin",
        Some(Resolved::Console) => "console",
        Some(Resolved::Dir) => "dir",
        Some(Resolved::InetTcp(_)) => "inet-tcp",
        Some(Resolved::InetUdp(_)) => "inet-udp",
        Some(Resolved::PipeRead(_)) => "pipe-r",
        Some(Resolved::PipeWrite(_)) => "pipe-w",
        Some(Resolved::Socket { .. }) => "sock",
        Some(Resolved::Eventfd { .. }) => "eventfd",
        Some(Resolved::Timerfd(_)) => "timerfd",
        Some(Resolved::Signalfd(_)) => "signalfd",
        Some(Resolved::Epoll) => "epoll",
        Some(Resolved::File { .. }) => "file",
    }
}

/// Клонирует узел, чтобы отпустить лок `COMPAT_STATES` до I/O VFS.
fn resolve_fd(fd: u32) -> Option<Resolved> {
    compat::with_current_compat(|cs| {
        cs.fds.lock().get(fd).map(|obj| match obj {
            OpenObject::Console => Resolved::Console,
            OpenObject::Stdin => Resolved::Stdin,
            OpenObject::PipeRead(e) => Resolved::PipeRead(Arc::clone(e)),
            OpenObject::PipeWrite(e) => Resolved::PipeWrite(Arc::clone(e)),
            OpenObject::Socket { rx, tx } => Resolved::Socket {
                rx: Arc::clone(rx),
                tx: Arc::clone(tx),
            },
            OpenObject::File { node, offset, .. } => Resolved::File {
                node: Arc::clone(node),
                offset: *offset,
            },
            OpenObject::Dir { .. } => Resolved::Dir,
            OpenObject::Timerfd(state) => Resolved::Timerfd(Arc::clone(state)),
            OpenObject::Signalfd { mask } => Resolved::Signalfd(*mask.lock()),
            OpenObject::Eventfd { val, semaphore } => Resolved::Eventfd {
                val: Arc::clone(val),
                semaphore: *semaphore,
            },
            // Не байтовые потоки — те же отказы read/write/seek, что у epoll-fd.
            OpenObject::InetTcp(t) => Resolved::InetTcp(Arc::clone(&t)),
            OpenObject::InetUdp(u) => Resolved::InetUdp(Arc::clone(&u)),
            OpenObject::UnixListener(_) => Resolved::Epoll,
            OpenObject::UnixSocketUnbound { .. } => Resolved::Epoll,
            OpenObject::Epoll { .. } => Resolved::Epoll,
            // S5a: схема — non-byte-stream, как epoll; доступ к ней идёт через
            // SYS_CALL, а не read/write.
            OpenObject::Scheme(_) | OpenObject::SchemeLocal { .. } => Resolved::Epoll,
        })
    })
    .flatten()
}

/// Клонировать узел VFS, стоящий за открытым regular-дескриптором, для
/// вызывающих вне этого модуля, которым нужны байты файла без лока compat
pub fn file_node_for_fd(fd: u32) -> Option<Arc<dyn VfsNode>> {
    match resolve_fd(fd) {
        Some(Resolved::File { node, .. }) => Some(node),
        _ => None,
    }
}

/// Узел, стоящий за открытым дескриптором, **и путь VFS, с которым его
pub fn file_backing_for_fd(fd: u32) -> Option<(Arc<dyn VfsNode>, String, u64)> {
    compat::with_current_compat(|cs| {
        let fds = cs.fds.lock();
        match fds.get(fd) {
            Some(OpenObject::File { node, path, .. }) => {
                Some((Arc::clone(node), path.clone(), fds.open_flags(fd)?))
            }
            _ => None,
        }
    })
    .flatten()
}

/// `f_flags` открытого дескриптора (или `None`, если fd закрыт): нужен
pub fn fd_open_flags(fd: u32) -> Option<u64> {
    compat::with_current_compat(|cs| cs.fds.lock().open_flags(fd)).flatten()
}

/// Зафиксировать новое смещение открытого дескриптора (no-op, если это сейчас
fn set_fd_offset(fd: u32, new_off: u64) {
    compat::with_current_compat(|cs| {
        if let Some(OpenObject::File { offset, .. }) = cs.fds.lock().get_mut(fd) {
            *offset = new_off;
        }
    });
}

/// Записать `slice` в консоль ядра, используя тот же путь serial-консоли, что и
fn console_write(slice: &[u8]) {
    use crate::drivers::Console;
    let console = crate::drivers::serial::console();
    // Дублировать каждый байт stdout/stderr (и эхо stdin) ещё и в
    diag_count(
        &DIAG_CONSOLE_BYTES,
        "console bytes",
        slice.len() as u64,
        8192,
    );
    crate::drivers::vt::write(slice);
    match core::str::from_utf8(slice) {
        Ok(s) => {
            console.write_str(s);
        }
        Err(e) => {
            let valid_up_to = e.valid_up_to();
            // SAFETY: `from_utf8` гарантирует, что `slice[..valid_up_to]` — валидный UTF-8.
            let prefix = unsafe { core::str::from_utf8_unchecked(&slice[..valid_up_to]) };
            console.write_str(prefix);
            for &byte in &slice[valid_up_to..] {
                let mut tmp = [0u8; 4];
                let s = (byte as char).encode_utf8(&mut tmp);
                console.write_str(s);
            }
        }
    }
}

/// `len` нулевых байт под копию пользовательских данных, либо `ENOMEM`.
/// ПОЧЕМУ не `vec![0u8; len]`: `len` выводится из пользовательского `count`
/// аллокация в `no_std` паникует, `panic = "abort"` останавливает машину —
/// больше не требует резидентности всех страниц заранее). Отказ обязан быть
pub(super) fn try_user_buf(len: u64) -> Result<Vec<u8>, Errno> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(len as usize)
        .map_err(|_| Errno::ENOMEM)?;
    buf.resize(len as usize, 0);
    Ok(buf)
}

/// Скопировать `len` проверенных пользовательских байт по `ptr` в свой буфер.
/// ПРЕДУСЛОВИЕ: `[ptr, ptr+len)` уже прошёл [`check_user_ptr`]. Нехватка
fn copy_in(ptr: u64, len: u64) -> Result<Vec<u8>, Errno> {
    let mut buf = try_user_buf(len)?;
    if len > 0 {
        // SAFETY: диапазон проверен (в границах, все страницы отображены), а
        // активный CR3 — user PML4 вызывающего процесса, поэтому источник читаем.
        unsafe {
            core::ptr::copy_nonoverlapping(ptr as *const u8, buf.as_mut_ptr(), len as usize);
        }
    }
    Ok(buf)
}

/// Скопировать `src` наружу в пользовательский буфер по `ptr`.
/// записи сохраняет контракт syscall-слоя: отказ валидации никогда не трогает
fn copy_out(ptr: u64, src: &[u8]) -> Result<(), Errno> {
    if src.is_empty() {
        return Ok(());
    }
    check_user_ptr_writable(ptr, src.len() as u64)?;
    // SAFETY: диапазон проверен выше (включая право записи/COW); активный CR3 —
    // user PML4 вызывающего, поэтому приёмник доступен на запись.
    unsafe {
        core::ptr::copy_nonoverlapping(src.as_ptr(), ptr as *mut u8, src.len());
    }
    Ok(())
}

/// Прочитать NUL-терминированную строку пути из памяти пользователя, проверяя
pub(crate) fn read_user_cstr(ptr: u64) -> Result<String, Errno> {
    const PATH_MAX: usize = 4096;
    let mut bytes: Vec<u8> = Vec::new();
    let mut addr = ptr;
    for _ in 0..PATH_MAX {
        check_user_ptr(addr, 1)?;
        // SAFETY: одиночный байт по `addr` только что проверен как отображённый/в диапазоне.
        let b = unsafe { *(addr as *const u8) };
        if b == 0 {
            return String::from_utf8(bytes).map_err(|_| Errno::EINVAL);
        }
        bytes.push(b);
        addr += 1;
    }
    Err(Errno::EINVAL)
}

/// Блокирующее/неблокирующее чтение конца очереди (pipe или AF_UNIX-сокета).
/// перепроверяется владение очередью: закрытый из соседнего потока дескриптор
fn read_pipe(e: &PipeEndpoint, dst: &mut [u8]) -> Result<usize, Errno> {
    // `SO_RCVTIMEO` читается ОДИН раз на входе: пока спим, соседний поток может
    let deadline = super::sock_wait::Deadline::from_ticks(
        crate::arch::x86_64::apic::ms_to_ticks(e.rcv_timeout_ms()),
        crate::task::scheduler::ticks(),
    );
    loop {
        match e.read(dst) {
            PipeReadResult::Data(n) => return Ok(n),
            PipeReadResult::Eof => return Ok(0),
            PipeReadResult::WouldBlock if e.nonblocking() => return Err(Errno::EAGAIN),
            PipeReadResult::WouldBlock => {
                let referenced = unix_sock::endpoint_reads_queue(e);
                let timed_out = deadline
                    .as_ref()
                    .is_some_and(|d| d.expired(crate::task::scheduler::ticks()));
                match super::sock_wait::read_step(referenced, e.writers(), timed_out) {
                    // Сон, а не `yield_current()`: уступка оставляет задачу
                    // витке брал глобальный compat-лок. `hlt` до тика — 1 мс.
                    super::sock_wait::ReadStep::Sleep => crate::task::scheduler::sleep_ticks(1),
                    super::sock_wait::ReadStep::TimedOut => return Err(Errno::EAGAIN),
                    super::sock_wait::ReadStep::Eof => return Ok(0),
                    super::sock_wait::ReadStep::Ebadf => return Err(Errno::EBADF),
                }
            }
        }
    }
}
fn write_pipe(e: &PipeEndpoint, src: &[u8]) -> Result<usize, Errno> {
    // Симметрично `read_pipe`: `SO_SNDTIMEO` фиксируется на входе.
    let deadline = super::sock_wait::Deadline::from_ticks(
        crate::arch::x86_64::apic::ms_to_ticks(e.snd_timeout_ms()),
        crate::task::scheduler::ticks(),
    );
    loop {
        match e.write(src) {
            PipeWriteResult::Data(n) => return Ok(n),
            PipeWriteResult::Broken => return Err(Errno::EPIPE),
            PipeWriteResult::WouldBlock if e.nonblocking() => return Err(Errno::EAGAIN),
            PipeWriteResult::WouldBlock => {
                // Зеркало `read_pipe`: закрытие ПИШУЩЕГО fd из соседнего
                // владения этот `write` спал бы вечно.
                let referenced = unix_sock::endpoint_writes_queue(e);
                let timed_out = deadline
                    .as_ref()
                    .is_some_and(|d| d.expired(crate::task::scheduler::ticks()));
                match super::sock_wait::write_step(referenced, timed_out) {
                    super::sock_wait::WriteStep::Sleep => crate::task::scheduler::sleep_ticks(1),
                    super::sock_wait::WriteStep::TimedOut => return Err(Errno::EAGAIN),
                    super::sock_wait::WriteStep::Ebadf => return Err(Errno::EBADF),
                }
            }
        }
    }
}

/// `read(2)` на `/dev/input/event0`: одно 24-байтное `struct input_event` за
/// читается ДО цикла ожидания: compat-лок нельзя держать, пока уступаем CPU.
fn read_evdev_event(fd: u32, buf: u64, count: u64) -> Result<u64, Errno> {
    const EV_SIZE: u64 = crate::drivers::evdev::EVENT_SIZE as u64;
    if count < EV_SIZE {
        return Err(Errno::EINVAL);
    }
    check_user_ptr_writable(buf, EV_SIZE)?;
    let nonblock = fd_open_flags(fd)
        .map(|f| f & crate::task::fd::O_NONBLOCK != 0)
        .unwrap_or(false);
    let mut event = [0u8; crate::drivers::evdev::EVENT_SIZE];
    loop {
        if crate::drivers::evdev::read_event(&mut event) {
            // Повторная проверка приёмника: буфер мог исчезнуть, пока вызов
            // уступал CPU (тот же TOCTOU-контракт, что у pipe/read).
            copy_out_checked(buf, &event)?;
            return Ok(EV_SIZE);
        }
        if nonblock {
            return Err(Errno::EAGAIN);
        }
        if super::signal::has_deliverable_current() {
            return Err(Errno::EINTR);
        }
        crate::task::scheduler::yield_current();
    }
}

/// `read(2)` с `/dev/uevent`: ровно одна запись v2 (144 байта).
/// перепроверкой сигнала (тот же контракт, что у evdev).
fn read_uevent_record(fd: u32, buf: u64, count: u64) -> Result<u64, Errno> {
    const RECORD: u64 = crate::drivers::usb_uevent_abi::RECORD_SIZE as u64;
    if count < RECORD {
        return Err(Errno::EINVAL);
    }
    check_user_ptr_writable(buf, RECORD)?;
    let nonblock = fd_open_flags(fd)
        .map(|f| f & crate::task::fd::O_NONBLOCK != 0)
        .unwrap_or(false);
    let mut record = [0u8; crate::drivers::usb_uevent_abi::RECORD_SIZE];
    loop {
        if crate::drivers::usb_uevent::pop(&mut record) {
            // Повторная проверка приёмника: буфер мог исчезнуть, пока вызов
            // уступал CPU (тот же TOCTOU-контракт, что у pipe/read).
            copy_out_checked(buf, &record)?;
            return Ok(RECORD);
        }
        if nonblock {
            return Err(Errno::EAGAIN);
        }
        if super::signal::has_deliverable_current() {
            return Err(Errno::EINTR);
        }
        crate::task::scheduler::yield_current();
    }
}

/// `ioctl` `/dev/uevent`: только `PUEV_IOC_SNAPSHOT`; прочее — `ENOTTY`.
fn uevent_ioctl(request: u64) -> Result<u64, Errno> {
    if crate::drivers::usb_uevent::ioctl(request) {
        Ok(0)
    } else {
        Err(Errno::ENOTTY)
    }
}

/// `read(2)` с `/dev/vtconsole0`: один целостный снимок shared-поверхности.
fn read_snapshot_dev(fd: u32, buf: u64, count: u64) -> Result<u64, Errno> {
    let (node, offset) = match resolve_fd(fd) {
        Some(Resolved::File { node, offset }) => (node, offset),
        _ => return Err(Errno::EBADF),
    };
    let (copied, _) = plan_read(node.size(), offset, count);
    if copied == 0 {
        return Ok(0);
    }
    super::mem_sys::populate_user_out(buf, copied)?;
    let mut kbuf = vec![0u8; copied as usize];
    let n = node.read(offset, &mut kbuf).map_err(|e| {
        crate::error!(
            "[linux] device snapshot read failed: {:?} off={} len={}",
            e,
            offset,
            copied
        );
        Errno::EIO
    })?;
    // Повторная проверка на единственном choke point'е копирования наружу:
    copy_out_checked(buf, &kbuf[..n])?;
    set_fd_offset(fd, offset + n as u64);
    Ok(n as u64)
}

pub fn sys_inotify_init1(flags: u64) -> Result<u64, Errno> {
    const CLOEXEC: u64 = 0x80000;
    if flags & !(CLOEXEC | O_NONBLOCK) != 0 {
        return Err(Errno::EINVAL);
    }
    let instance = crate::vfs::notify::Instance::new();
    let obj = OpenObject::File {
        node: instance,
        path: String::from("anon_inode:inotify"),
        offset: 0,
    };
    compat::with_current_compat(|cs| {
        let mut fds = cs.fds.lock();
        let fd = fds.alloc_with_flags(obj, flags & O_NONBLOCK)?;
        fds.set_cloexec(fd, flags & CLOEXEC != 0);
        Ok(fd as u64)
    })
    .ok_or(Errno::EBADF)?
}

pub fn sys_inotify_add_watch(fd: u64, ptr: u64, mask: u32) -> Result<u64, Errno> {
    use crate::vfs::notify::AddError;
    let node = open_vfs_node(fd)?;
    let instance = node.notifications().ok_or(Errno::EINVAL)?;
    if mask & 0xfff == 0 || mask & !0xb700_0fff != 0 || mask & 0x3000_0000 == 0x3000_0000 {
        return Err(Errno::EINVAL);
    }
    let name = read_user_cstr(ptr)?;
    if name.is_empty() {
        return Err(Errno::ENOENT);
    }
    let target = walk(&resolve_path(&name), mask & 0x0200_0000 == 0)?;
    if mask & 0x0100_0000 != 0 && !target.is_directory() {
        return Err(Errno::ENOTDIR);
    }
    check_node_access(&target, Access::Read)?;
    let key = target.watch_key().ok_or(Errno::EOPNOTSUPP)?;
    instance
        .add(key, target, mask)
        .map(|wd| wd as u64)
        .map_err(|e| match e {
            AddError::Exists => Errno::EEXIST,
            AddError::Full => Errno::ENOSPC,
        })
}

pub fn sys_inotify_rm_watch(fd: u64, wd: i32) -> Result<u64, Errno> {
    let node = open_vfs_node(fd)?;
    if node.notifications().is_some_and(|q| q.remove_watch(wd)) {
        Ok(0)
    } else {
        Err(Errno::EINVAL)
    }
}

/// `read` (0): скопировать до `count` байт файла с текущего смещения в буфер
pub fn sys_read(fd: u64, buf: u64, count: u64) -> Result<u64, Errno> {
    if count > COUNT_MAX {
        return Err(Errno::EINVAL);
    }
    // evdev читает одно событие (24 байта), поэтому полный `count` ему не
    // обязан быть отображён: Linux проверяет только `sizeof(input_event)`.
    if let Some(Resolved::File { node, .. }) = resolve_fd(fd as u32) {
        if let Some(queue) = node.notifications() {
            let nb = fd_open_flags(fd as u32).ok_or(Errno::EBADF)? & O_NONBLOCK != 0;
            check_user_ptr_bounds(buf, count)?;
            loop {
                if let Some(bytes) = queue.take(count as usize) {
                    if bytes.is_empty() {
                        return Err(Errno::EINVAL);
                    }
                    copy_out_checked(buf, &bytes)?;
                    return Ok(bytes.len() as u64);
                }
                if nb {
                    return Err(Errno::EAGAIN);
                }
                if super::signal::has_deliverable_current() {
                    return Err(Errno::EINTR);
                }
                crate::task::scheduler::yield_current();
            }
        }
        if node.is_vtinput() {
            return Err(Errno::EBADF);
        }
        if node.is_evdev() {
            return read_evdev_event(fd as u32, buf, count);
        }
        if node.is_uevent() {
            return read_uevent_record(fd as u32, buf, count);
        }
        if node.is_vtconsole() || node.vtfb_session().is_some() {
            return read_snapshot_dev(fd as u32, buf, count);
        }
    }
    // PRESENT больше не требуется от всего `count`: `read(2)` копирует
    // проверка (не пользовательский адрес/переполнение → `EFAULT`), а
    check_user_ptr_bounds(buf, count)?;

    match resolve_fd(fd as u32) {
        None => Err(Errno::EBADF),
        // Stdin теперь интерактивен — блокирующее построчное чтение с
        Some(Resolved::Console) | Some(Resolved::Stdin) => {
            // Контроль доступа к терминалу: фоновый JOB, читающий терминал,
            crate::drivers::tty::check_access(super::tty::TtyAccess::Read)?;
            let raw = crate::task::compat::with_current_compat(|cs| cs.raw_mode).unwrap_or(false);
            if raw {
                read_stdin_raw(buf, count)
            } else {
                read_stdin_line(buf, count)
            }
        }
        Some(Resolved::Dir) => Err(Errno::EISDIR),
        Some(Resolved::PipeWrite(_)) => Err(Errno::EBADF),
        Some(Resolved::Signalfd(mask)) => {
            return super::signalfd::read_signalfd(mask, buf, count);
        }
        Some(Resolved::Timerfd(state)) => {
            if count < 8 {
                return Err(Errno::EINVAL);
            }
            super::mem_sys::populate_user_out(buf, 8)?;
            loop {
                let due = state.lock().take(crate::task::scheduler::ticks());
                if due > 0 {
                    // Цикл выше уступает CPU: повторная проверка перед публикацией
                    copy_out_checked(buf, &due.to_le_bytes())?;
                    return Ok(8);
                }
                if state.lock().nonblocking {
                    return Err(Errno::EAGAIN);
                }
                if super::signal::has_deliverable_current() {
                    return Err(Errno::EINTR);
                }
                crate::task::scheduler::yield_current();
            }
        }
        Some(Resolved::Eventfd { val, semaphore }) => {
            // чтение eventfd: блокируется, пока val > 0, затем возвращает u64 и сбрасывает счётчик.
            if count < 8 {
                return Err(Errno::EINVAL);
            }
            super::mem_sys::populate_user_out(buf, 8)?;
            check_user_ptr_writable(buf, 8)?;
            loop {
                let mut v = val.lock();
                if *v > 0 {
                    let out = if semaphore {
                        *v -= 1;
                        1u64
                    } else {
                        let r = *v;
                        *v = 0;
                        r
                    };
                    drop(v);
                    // Цикл ожидания уступает CPU: повторная проверка перед публикацией
                    copy_out_checked(buf, &out.to_ne_bytes())?;
                    return Ok(8);
                }
                drop(v);
                if fd_open_flags(fd as u32).ok_or(Errno::EBADF)? & O_NONBLOCK != 0 {
                    return Err(Errno::EAGAIN);
                }
                if super::signal::has_deliverable_current() {
                    return Err(Errno::EINTR);
                }
                crate::task::scheduler::yield_current();
            }
        }
        Some(Resolved::Epoll) => Err(Errno::EINVAL),
        Some(Resolved::InetTcp(t)) => {
            // `count` — пользовательский: буфер ядра ограничен кучей, OOM → ENOMEM.
            let mut data = try_user_buf(count)?;
            let n = crate::arch::x86_64::linux::inet_sock::tcp_read(fd, &mut data)?;
            publish_read(buf, &data[..n])?;
            return Ok(n as u64);
        }
        Some(Resolved::InetUdp(_)) => Err(Errno::ENOTCONN), // только recvfrom
        Some(Resolved::PipeRead(e)) => {
            let mut data = try_user_buf(count)?;
            let n = read_pipe(&e, &mut data)?;
            if n > 0 {}
            publish_read(buf, &data[..n])?;
            Ok(n as u64)
        }
        Some(Resolved::Socket { rx, .. }) => {
            let mut data = try_user_buf(count)?;
            let n = read_pipe(&rx, &mut data)?;
            if n > 0 {
                diag_count(&DIAG_SOCK_R, "sock read", n as u64, 16384);
            }
            publish_read(buf, &data[..n])?;
            Ok(n as u64)
        }
        Some(Resolved::File { node, offset }) => {
            let size = node.size();
            let (copied, _) = plan_read(size, offset, count);
            if copied == 0 {
                return Ok(0);
            }
            // Подпереть приёмник ДО чтения: копируется ровно `copied` =
            super::mem_sys::populate_user_out(buf, copied)?;
            let mut kbuf = try_user_buf(copied)?;
            let n = node.read(offset, &mut kbuf).map_err(|e| {
                // Настоящая ошибка чтения VFS/ext2 — не «неверный аргумент»:
                crate::error!(
                    "[linux] file read failed: {:?} ino={} off={} len={}",
                    e,
                    node.fs_ino(),
                    offset,
                    copied
                );
                Errno::EIO
            })?;
            copy_out_checked(buf, &kbuf[..n])?;
            let new_off = offset + n as u64;
            set_fd_offset(fd as u32, new_off);
            Ok(n as u64)
        }
    }
}

/// `write` (1): записать `count` пользовательских байт в дескриптор. fd 1/2

/// `copy_file_range` (326): скопировать диапазон байт между двумя regular-файлами.
/// Оба дескриптора должны быть regular-файлами; `flags` должен быть 0. Каждый
pub fn sys_copy_file_range(
    fd_in: u64,
    off_in: u64,
    fd_out: u64,
    off_out: u64,
    len: u64,
    flags: u64,
) -> Result<u64, Errno> {
    if flags != 0 || len > COUNT_MAX {
        return Err(Errno::EINVAL);
    }
    let (input_node, input_current) = match resolve_fd(fd_in as u32) {
        Some(Resolved::File { node, offset }) => (node, offset),
        _ => return Err(Errno::EINVAL),
    };
    let (output_node, output_current) = match resolve_fd(fd_out as u32) {
        Some(Resolved::File { node, offset }) => (node, offset),
        _ => return Err(Errno::EINVAL),
    };
    let mut read_and_advance = |ptr: u64, current: u64| -> Result<u64, Errno> {
        if ptr == 0 {
            return Ok(current);
        }
        check_user_ptr(ptr, 8)?;
        let raw = copy_in_pub(ptr, 8);
        Ok(u64::from_le_bytes(raw[..8].try_into().unwrap_or([0; 8])))
    };
    let mut in_off = read_and_advance(off_in, input_current)?;
    let mut out_off = read_and_advance(off_out, output_current)?;
    let mut total = 0u64;
    let mut buf = [0u8; 8192];
    while total < len {
        let want = (len - total).min(buf.len() as u64) as usize;
        let n = match input_node.read(in_off, &mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => return Err(Errno::EINVAL),
        };
        let written = output_node.write(out_off, &buf[..n]).map_err(write_errno)?;
        in_off += n as u64;
        out_off += written as u64;
        total += written as u64;
        if written < n {
            break;
        }
    }
    if off_in != 0 {
        copy_out_pub(off_in, &in_off.to_le_bytes());
    } else {
        set_fd_offset(fd_in as u32, in_off);
    }
    if off_out != 0 {
        copy_out_pub(off_out, &out_off.to_le_bytes());
    } else {
        set_fd_offset(fd_out as u32, out_off);
    }
    Ok(total)
}

/// `sendfile` (40): скопировать байты из regular-файла в файл/сокет/консоль.
pub fn sys_sendfile(out_fd: u64, in_fd: u64, offset: u64, count: u64) -> Result<u64, Errno> {
    if count > COUNT_MAX {
        return Err(Errno::EINVAL);
    }
    let (input_node, input_offset) = match resolve_fd(in_fd as u32) {
        Some(Resolved::File { node, offset }) => (node, offset),
        Some(_) | None => return Err(Errno::EINVAL),
    };
    let output = match resolve_fd(out_fd as u32) {
        Some(value) => value,
        None => return Err(Errno::EBADF),
    };
    // sendfile в терминал — это запись в него: тот же контроль доступа, что у
    if matches!(output, Resolved::Console) {
        crate::drivers::tty::check_access(super::tty::TtyAccess::Write)?;
    }
    let mut in_offset = if offset != 0 {
        check_user_ptr(offset, 8)?;
        let raw = copy_in_pub(offset, 8);
        u64::from_le_bytes(raw[..8].try_into().unwrap_or([0; 8]))
    } else {
        input_offset
    };
    let mut out_offset = match &output {
        Resolved::File { offset, .. } => *offset,
        _ => 0,
    };
    let mut total = 0u64;
    let mut buf = [0u8; 8192];
    while total < count {
        let want = (count - total).min(buf.len() as u64) as usize;
        let n = match input_node.read(in_offset, &mut buf[..want]) {
            Ok(n) => n,
            Err(_) => return Err(Errno::EINVAL),
        };
        if n == 0 {
            break;
        }
        let written = match &output {
            Resolved::Console => {
                console_write(&buf[..n]);
                n
            }
            Resolved::File { node, .. } => {
                let written = node.write(out_offset, &buf[..n]).map_err(write_errno)?;
                out_offset += written as u64;
                written
            }
            Resolved::PipeWrite(end) => write_pipe(end, &buf[..n])?,
            Resolved::Socket { tx, .. } => write_pipe(tx, &buf[..n])?,
            Resolved::InetTcp(_) => {
                crate::arch::x86_64::linux::inet_sock::tcp_write(out_fd, &buf[..n])?
            }
            Resolved::InetUdp(_) => {
                crate::arch::x86_64::linux::inet_sock::udp_write_fd(out_fd, &buf[..n])?
            }
            _ => return Err(Errno::EINVAL),
        };
        in_offset += n as u64;
        total += written as u64;
        if written < n {
            break;
        }
    }
    if offset != 0 {
        // Цикл копирования выше может блокироваться на pipe/сокете и уступать
        copy_out_checked(offset, &in_offset.to_le_bytes())?;
    } else {
        set_fd_offset(in_fd as u32, in_offset);
    }
    if let Resolved::File { .. } = output {
        set_fd_offset(out_fd as u32, out_offset);
    }
    Ok(total)
}

pub fn sys_write(fd: u64, buf: u64, count: u64) -> Result<u64, Errno> {
    if count > COUNT_MAX {
        return Err(Errno::EINVAL);
    }
    // `write(2)` читает ВЕСЬ `count` (copy_in на каждой ветке), поэтому здесь
    super::mem_sys::populate_user_in(buf, count)?;
    check_user_ptr(buf, count)?;

    match resolve_fd(fd as u32) {
        None => Err(Errno::EBADF),
        Some(Resolved::Stdin) => Err(Errno::EBADF),
        Some(Resolved::Dir) => Err(Errno::EISDIR),
        Some(Resolved::Timerfd(_)) | Some(Resolved::Signalfd(_)) => Err(Errno::EINVAL),
        Some(Resolved::Eventfd { val, .. }) => {
            if count < 8 {
                return Err(Errno::EINVAL);
            }
            check_user_ptr(buf, 8)?;
            // SAFETY: проверено выше
            let add = unsafe { core::ptr::read_unaligned(buf as *const u64) };
            let mut count = val.lock();
            *count = count.saturating_add(add);
            Ok(8)
        }
        Some(Resolved::Epoll) => Err(Errno::EINVAL),
        Some(Resolved::PipeRead(_)) => Err(Errno::EBADF),
        Some(Resolved::InetTcp(_)) => {
            let data = copy_in(buf, count)?;
            let n = crate::arch::x86_64::linux::inet_sock::tcp_write(fd, &data)?;
            Ok(n as u64)
        }
        Some(Resolved::InetUdp(_)) => {
            let data = copy_in(buf, count)?;
            let n = crate::arch::x86_64::linux::inet_sock::udp_write_fd(fd, &data)?;
            Ok(n as u64)
        }
        Some(Resolved::PipeWrite(e)) => {
            let data = copy_in(buf, count)?;

            Ok(write_pipe(&e, &data)? as u64)
        }
        Some(Resolved::Socket { tx, .. }) => {
            let data = copy_in(buf, count)?;
            let n = write_pipe(&tx, &data)?;
            if n > 0 {
                diag_count(&DIAG_SOCK_W, "sock write", n as u64, 16384);
            }
            Ok(n as u64)
        }
        Some(Resolved::Console) => {
            // Контроль доступа к терминалу: фоновый JOB, пишущий в терминал,
            crate::drivers::tty::check_access(super::tty::TtyAccess::Write)?;
            let data = copy_in(buf, count)?;
            console_write(&data);
            Ok(count)
        }
        Some(Resolved::File { node, .. }) if node.is_vtconsole() => {
            // Shared surface — read-only: экран публикует только ядро.
            Err(Errno::EBADF)
        }
        Some(Resolved::File { node, offset }) => {
            let data = copy_in(buf, count)?;
            let n = node.write(offset, &data).map_err(write_errno)?;
            set_fd_offset(fd as u32, offset + n as u64);
            Ok(n as u64)
        }
    }
}

/// `writev` (20): gather-запись до `iovcnt` записей `iovec`. fd 1/2 выводят
pub fn sys_writev(fd: u64, iov: u64, iovcnt: u64) -> Result<u64, Errno> {
    // struct iovec { void *iov_base; size_t iov_len; } — 16 байт на x86_64.
    const IOV_SIZE: u64 = 16;
    const IOV_MAX: u64 = 1024;
    if iovcnt == 0 {
        return Ok(0);
    }
    if iovcnt > IOV_MAX {
        return Err(Errno::EINVAL);
    }
    // Проверить сам массив iovec, прежде чем читать из него записи.
    super::mem_sys::populate_user_in(iov, iovcnt * IOV_SIZE)?;
    check_user_ptr(iov, iovcnt * IOV_SIZE)?;

    let target = resolve_fd(fd as u32).ok_or(Errno::EBADF)?;
    if matches!(target, Resolved::Stdin) {
        return Err(Errno::EBADF);
    }
    if matches!(target, Resolved::InetTcp(_)) {
        // gather-запись сразу в TCP-сокет; считаем суммарный объём
        let mut total: u64 = 0;
        for i in 0..iovcnt {
            let entry = iov + i * 16;
            // Та же повторная проверка, что и в общем цикле ниже: `tcp_write`
            check_user_ptr(entry, IOV_SIZE)?;
            let base = unsafe { *(entry as *const u64) };
            let len = unsafe { *((entry + 8) as *const u64) };
            if len == 0 {
                continue;
            }
            super::mem_sys::populate_user_in(base, len)?;
            check_user_ptr(base, len)?;
            let data = copy_in(base, len)?;
            let n = crate::arch::x86_64::linux::inet_sock::tcp_write(fd, &data)?;
            total += n as u64;
            if (n as u64) < len {
                break;
            }
        }
        return Ok(total);
    }
    if matches!(target, Resolved::Dir) {
        return Err(Errno::EISDIR);
    }
    if matches!(target, Resolved::Eventfd { .. } | Resolved::Epoll) {
        return Err(Errno::EINVAL);
    }
    if matches!(target, Resolved::PipeRead(_)) {
        return Err(Errno::EBADF);
    }

    // Для файлового случая ведём текущее смещение и фиксируем его в конце.
    let mut file_off = match &target {
        Resolved::File { offset, .. } => *offset,
        _ => 0,
    };
    let mut total: u64 = 0;

    for i in 0..iovcnt {
        let entry = iov + i * IOV_SIZE;
        // Проверять запись на каждой итерации: scalar read/write предыдущей
        check_user_ptr(entry, IOV_SIZE)?;
        // SAFETY: 16-байтная запись только что проверена.
        let base = unsafe { *(entry as *const u64) };
        let len = unsafe { *((entry + 8) as *const u64) };
        if len == 0 {
            continue;
        }
        if len > COUNT_MAX {
            return Err(Errno::EINVAL);
        }
        super::mem_sys::populate_user_in(base, len)?;
        check_user_ptr(base, len)?;
        let data = copy_in(base, len)?;
        match &target {
            Resolved::Console => {
                // Тот же контроль доступа к терминалу, что у `write(2)`:
                crate::drivers::tty::check_access(super::tty::TtyAccess::Write)?;
                console_write(&data);
                total += len;
            }
            Resolved::PipeWrite(e) => {
                let n = write_pipe(e, &data)?;
                total += n as u64;
                if n < data.len() {
                    break;
                }
            }
            Resolved::File { node, .. } => {
                let n = node.write(file_off, &data).map_err(write_errno)?;
                file_off += n as u64;
                total += n as u64;
            }
            Resolved::Socket { tx, .. } => {
                let n = write_pipe(tx, &data)?;
                total += n as u64;
                if n < data.len() {
                    break;
                }
            }
            // Stdin/PipeRead/Dir/Eventfd/Epoll отсекаются проверками выше.
            _ => unreachable!(),
        }
    }

    if matches!(target, Resolved::File { .. }) {
        set_fd_offset(fd as u32, file_off);
    }
    Ok(total)
}

/// `readv` (19) — vectored-чтение. Заполняет iovec по порядку, останавливаясь
pub fn sys_readv(fd: u64, iov: u64, iovcnt: u64) -> Result<u64, Errno> {
    const IOV_SIZE: u64 = 16;
    const IOV_MAX: u64 = 1024;
    if iovcnt == 0 {
        return Ok(0);
    }
    if iovcnt > IOV_MAX {
        return Err(Errno::EINVAL);
    }
    // Массив iovec ядро читает целиком: подпереть ленивые страницы и затем
    super::mem_sys::populate_user_in(iov, iovcnt * IOV_SIZE)?;
    check_user_ptr(iov, iovcnt * IOV_SIZE)?;
    let mut total: u64 = 0;
    for i in 0..iovcnt {
        let entry = iov + i * IOV_SIZE;
        // Проверять запись на каждой итерации: scalar read/write предыдущей
        check_user_ptr(entry, IOV_SIZE)?;
        // SAFETY: 16-байтная запись только что проверена.
        let base = unsafe { *(entry as *const u64) };
        let len = unsafe { *((entry + 8) as *const u64) };
        if len == 0 {
            continue;
        }
        let n = sys_read(fd, base, len)?;
        total += n;
        if n < len {
            break;
        }
    }
    Ok(total)
}

/// `preadv` (295) — позиционное vectored-чтение; первый непустой
pub fn sys_preadv(fd: u64, iov: u64, iovcnt: u64, offset: u64) -> Result<u64, Errno> {
    const IOV_SIZE: u64 = 16;
    const IOV_MAX: u64 = 1024;
    if iovcnt == 0 {
        return Ok(0);
    }
    if iovcnt > IOV_MAX {
        return Err(Errno::EINVAL);
    }
    // Массив iovec ядро читает целиком: подпереть ленивые страницы и затем
    super::mem_sys::populate_user_in(iov, iovcnt * IOV_SIZE)?;
    check_user_ptr(iov, iovcnt * IOV_SIZE)?;
    let mut total: u64 = 0;
    for i in 0..iovcnt {
        let entry = iov + i * IOV_SIZE;
        // Проверять запись на каждой итерации: scalar read/write предыдущей
        check_user_ptr(entry, IOV_SIZE)?;
        // SAFETY: 16-байтная запись только что проверена.
        let base = unsafe { *(entry as *const u64) };
        let len = unsafe { *((entry + 8) as *const u64) };
        if len == 0 {
            continue;
        }
        let n = sys_pread64(fd, base, len, offset + total)?;
        total += n;
        if n < len {
            break;
        }
    }
    Ok(total)
}

/// `pwritev` (296) — позиционная vectored-запись; первый непустой
pub fn sys_pwritev(fd: u64, iov: u64, iovcnt: u64, offset: u64) -> Result<u64, Errno> {
    const IOV_SIZE: u64 = 16;
    const IOV_MAX: u64 = 1024;
    if iovcnt == 0 {
        return Ok(0);
    }
    if iovcnt > IOV_MAX {
        return Err(Errno::EINVAL);
    }
    // Массив iovec ядро читает целиком: подпереть ленивые страницы и затем
    super::mem_sys::populate_user_in(iov, iovcnt * IOV_SIZE)?;
    check_user_ptr(iov, iovcnt * IOV_SIZE)?;
    let mut total: u64 = 0;
    for i in 0..iovcnt {
        let entry = iov + i * IOV_SIZE;
        // Проверять запись на каждой итерации: scalar read/write предыдущей
        check_user_ptr(entry, IOV_SIZE)?;
        // SAFETY: 16-байтная запись только что проверена.
        let base = unsafe { *(entry as *const u64) };
        let len = unsafe { *((entry + 8) as *const u64) };
        if len == 0 {
            continue;
        }
        let n = sys_pwrite64(fd, base, len, offset + total)?;
        total += n;
        if n < len {
            break;
        }
    }
    Ok(total)
}

/// `fsync`/`fdatasync` (74/75). nvim делает fsync ShaDa-файла при записи;
pub fn sys_fsync(fd: u64) -> Result<u64, Errno> {
    match resolve_fd(fd as u32) {
        None => Err(Errno::EBADF),
        Some(Resolved::Dir) => open_vfs_node(fd)?
            .sync_file()
            .map(|_| 0)
            .map_err(|_| Errno::EIO),
        Some(Resolved::File { node, .. }) => node.sync_file().map(|_| 0).map_err(|_| Errno::EIO),
        Some(_) => Ok(0),
    }
}

/// Прочитать cwd текущего процесса (абсолютный), по умолчанию `/`, если
fn current_cwd() -> String {
    compat::with_current_compat(|cs| cs.cwd.clone()).unwrap_or_else(|| String::from("/"))
}

/// Нормализовать `path`: разрешить её относительно текущего рабочего каталога,
fn resolve_path(path: &str) -> String {
    let combined = if path.starts_with('/') {
        String::from(path)
    } else {
        let mut c = current_cwd();
        if !c.ends_with('/') {
            c.push('/');
        }
        c.push_str(path);
        c
    };

    let mut stack: Vec<&str> = Vec::new();
    for comp in combined.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            other => stack.push(other),
        }
    }
    if stack.is_empty() {
        // Гостевой корень — дерево ext2, а не синтетический корень VFS. Без
        return String::from("/mnt");
    }
    let mut out = String::new();
    for comp in &stack {
        out.push('/');
        out.push_str(comp);
    }
    // Гостевое отображение chroot: Linux-программы видят дерево ext2 как `/`.
    if !super::io::guest_path_keeps_root(&out) {
        let mut mapped = String::with_capacity(out.len() + 4);
        mapped.push_str("/mnt");
        mapped.push_str(&out);
        return mapped;
    }
    out
}

/// Разрешить уже отображённый в госте абсолютный путь через обход ссылок VFS
/// (контракт `docs/EXT2-LINKS.md` §4).
/// сама ссылка, промежуточные компоненты всё равно разыменовываются). Сам обход
fn walk(abs: &str, follow_final: bool) -> Result<Arc<dyn VfsNode>, Errno> {
    walk_as(abs, follow_final, current_creds())
}

/// [`walk`] с явными креденшелами.
fn walk_as(abs: &str, follow_final: bool, creds: Creds) -> Result<Arc<dyn VfsNode>, Errno> {
    let may_search =
        |node: &Arc<dyn VfsNode>| creds.may(node.mode(), node.owner(), Access::Execute);
    match vfs::lookup_path_walk_checked_io(abs, follow_final, &may_search) {
        Ok(node) => Ok(node),
        Err(vfs::LookupWalkError::IoError) => Err(Errno::EIO),
        Err(vfs::LookupWalkError::Walk(vfs::link_walk::WalkError::NotFound)) => Err(Errno::ENOENT),
        Err(vfs::LookupWalkError::Walk(vfs::link_walk::WalkError::NotDir)) => Err(Errno::ENOTDIR),
        Err(vfs::LookupWalkError::Walk(vfs::link_walk::WalkError::TooLong)) => {
            Err(Errno::ENAMETOOLONG)
        }
        Err(vfs::LookupWalkError::Walk(vfs::link_walk::WalkError::AccessDenied)) => {
            Err(Errno::EACCES)
        }
        Err(vfs::LookupWalkError::Walk(vfs::link_walk::WalkError::TooManyLinks)) => {
            crate::warn!(
                "[linux] symlink budget {} exhausted at '{}': ELOOP",
                vfs::link_walk::SYMLOOP_MAX,
                abs
            );
            Err(Errno::ELOOP)
        }
    }
}

/// Allocate a descriptor for an already resolved node without looking it up again.
fn open_node(abs: &str, flags: u64, node: Arc<dyn VfsNode>) -> Result<u64, Errno> {
    // `/dev/uevent` — один читатель: второй `open` получает `EBUSY`, а первый
    // сразу получает initial snapshot (cold-plug не должен быть невидим).
    let claimed_uevent = if node.is_uevent() {
        if !crate::drivers::usb_uevent::claim_reader() {
            return Err(Errno::EBUSY);
        }
        crate::drivers::usb_uevent::snapshot();
        true
    } else {
        false
    };
    let obj = if node.is_directory() {
        let children = node.readdir().map_err(|error| {
            crate::error!("[linux] directory read failed: {:?} path={}", error, abs);
            match error {
                crate::vfs::VfsError::IoError => Errno::EIO,
                crate::vfs::VfsError::ReadOnly => Errno::EROFS,
                _ => Errno::EIO,
            }
        })?;
        OpenObject::Dir {
            node: Arc::clone(&node),
            path: String::from(abs),
            children,
            index: 0,
        }
    } else {
        OpenObject::File {
            node: Arc::clone(&node),
            path: String::from(abs),
            offset: 0,
        }
    };
    let fd = match compat::with_current_compat(|cs| cs.fds.lock().alloc_with_flags(obj, flags)) {
        Some(Ok(fd)) => fd,
        other => {
            if claimed_uevent {
                crate::drivers::usb_uevent::release_reader();
            }
            other.ok_or(Errno::EBADF)??;
            return Err(Errno::EBADF);
        }
    };
    if node.is_vtconsole() {
        // Публикация включается после успешной аллокации fd: клиент сразу
        crate::drivers::vtsurface::activate();
    }
    if let Some(session) = node
        .vtfb_session()
        .or_else(|| node.vtinput_session())
        .or_else(|| node.vtmouse_session())
    {
        // Первый open любого устройства сессии (`vtfb`/`vtinput`/`vtmouse`)
        match crate::drivers::session::note_open(session) {
            crate::drivers::session::SessionOpen::Started
            | crate::drivers::session::SessionOpen::Attached => {}
            crate::drivers::session::SessionOpen::Busy => {
                let _ = compat::with_current_compat(|cs| cs.fds.lock().close(fd as u32));
                return Err(Errno::EBUSY);
            }
            crate::drivers::session::SessionOpen::Unavailable => {
                let _ = compat::with_current_compat(|cs| cs.fds.lock().close(fd as u32));
                return Err(Errno::ENODEV);
            }
        }
        // Открывший окно процесс забирает физическую клавиатуру у boot-консоли:
        crate::drivers::vtinput::claim_keyboard();
    }
    Ok(fd as u64)
}

// Флаги создания для open/openat (восьмеричные значения из fcntl.h).
const O_CREAT_FL: u64 = 0o100;
const O_EXCL_FL: u64 = 0o200;
const O_TRUNC_FL: u64 = 0o1000;
/// `open(2)` обязан вернуть `ELOOP`, если конечный компонент — символическая ссылка.
const O_NOFOLLOW_FL: u64 = 0o400000;

/// Разрешить пользовательский путь (относительно cwd, если относительный) и
pub(crate) fn open_path(path: &str, flags: u64, mode: u32) -> Result<u64, Errno> {
    if path.is_empty() {
        return Err(Errno::ENOENT);
    }
    let abs = resolve_path(path);
    let trimmed = abs.trim_end_matches('/');
    let lookup_target = if trimmed.is_empty() { "/" } else { trimmed };

    // O_CREAT|O_EXCL отвергает любую существующую запись каталога — включая
    // висячую символическую ссылку, которую проверка разыменования ниже иначе
    // пропустила бы (она отвечает «ENOENT» для ссылки с исчезнувшей целью).
    if flags & O_CREAT_FL != 0 && flags & O_EXCL_FL != 0 && walk(lookup_target, false).is_ok() {
        return Err(Errno::EEXIST);
    }

    // Keep the resolved node through descriptor allocation. Looking the path up
    // again after checking O_NOFOLLOW/access could follow a replacement symlink.
    let node = match walk(lookup_target, flags & O_NOFOLLOW_FL == 0) {
        Ok(node) => {
            if flags & O_NOFOLLOW_FL != 0 && node.is_symlink() {
                return Err(Errno::ELOOP);
            }
            if flags & 0o200000 != 0 && !node.is_directory() {
                return Err(Errno::ENOTDIR);
            }
            if flags & O_CREAT_FL != 0 && flags & O_EXCL_FL != 0 {
                return Err(Errno::EEXIST);
            }
            // Проверка прав ДО побочного эффекта O_TRUNC: вызывающий, которому
            // нельзя писать в файл, не должен иметь возможности его опустошить.
            check_open_mode(&node, flags)?;
            if node.is_read_only() && (flags & 0o3 != 0 || flags & O_TRUNC_FL != 0) {
                return Err(Errno::EROFS);
            }
            // `/dev/fb0`: экран забирает первый открывший (композитор), а на
            if node.is_fbdev() {
                if node.fb_info().is_none() {
                    return Err(Errno::ENODEV);
                }
                crate::drivers::framebuffer::takeover_acquire();
            }
            // `/dev/vtconsole0` — read-only снимок консоли; запись/чтение
            if node.is_vtconsole() {
                if node.vtconsole_info().is_none() {
                    return Err(Errno::ENODEV);
                }
                if flags & 0o3 != 0 {
                    return Err(Errno::EACCES);
                }
            }
            if node.is_vtinput() && flags & 0o3 == 0 {
                return Err(Errno::EACCES);
            }
            // `/dev/vtfb1` — read-only поверхность сессии, `/dev/vtinput1` —
            if node.vtfb_session().is_some() && flags & 0o3 != 0 {
                return Err(Errno::EACCES);
            }
            if node.vtinput_session().is_some() && flags & 0o3 == 0 {
                return Err(Errno::EACCES);
            }
            if node.vtmouse_session().is_some() && flags & 0o3 == 0 {
                return Err(Errno::EACCES);
            }
            if flags & O_TRUNC_FL != 0 && !node.is_directory() {
                // Best effort: узлы без поддержки truncate (обычные файлы ext2
                let _ = node.truncate(0);
            }
            node
        }
        Err(e) => {
            // Дальше к созданию может пройти только «отсутствует»: цикл
            if flags & O_CREAT_FL == 0 || e != Errno::ENOENT {
                return Err(e);
            }
            let (parent, name) = match trimmed.rfind('/') {
                Some(0) => ("/", &trimmed[1..]),
                Some(i) => (&trimmed[..i], &trimmed[i + 1..]),
                None => return Err(Errno::ENOENT),
            };
            if name.is_empty() {
                return Err(Errno::EINVAL);
            }
            // Родитель разрешается через обходчик ссылок: `O_CREAT` под
            // каталогом-симлинком (`/lib64/...`) должен попасть в его цель.
            let dir = walk(parent, true)?;
            // Создание записи каталога требует write + execute на родителе.
            check_dir_mutation(&dir)?;
            let created = dir.create_file(name).map_err(|e| {
                crate::warn!(
                    "[linux] open(O_CREAT) failed: {:?} parent={} name={}",
                    e,
                    parent,
                    name
                );
                Errno::EIO
            })?;
            // Аргумент mode у `open(2)`, урезанный umask процесса, — это реальный
            stamp_creation_owner(&created);
            let requested = if mode == 0 { 0o666 } else { mode & 0o7777 };
            let _ = apply_node_mode(&created, requested & !current_umask());
            created
        }
    };
    open_node(&abs, flags, node)
}

/// `open` (2): открыть существующий путь ext2 (относительно cwd, если путь
pub fn sys_open(path: u64, flags: u64, mode: u64) -> Result<u64, Errno> {
    let p = read_user_cstr(path)?;
    let fd = open_path(&p, flags, mode as u32)?;
    // Учитывать O_CLOEXEC: execve вычищает помеченные дескрипторы.
    if flags & O_CLOEXEC != 0 {
        compat::with_current_compat(|cs| cs.fds.lock().set_cloexec(fd as u32, true));
    }
    Ok(fd)
}

/// Относительные имена внутри открытого каталога. Проверяем, что сохранённое
/// имя dirfd всё ещё указывает на тот же каталог; переименованный каталог
/// без обратного поиска от inode пока не поддерживается.
fn at_path(dirfd: u64, ptr: u64) -> Result<String, Errno> {
    relative_to_fd(dirfd, read_user_cstr(ptr)?)
}

/// Коллерам с AT_EMPTY_PATH нужно сначала разобрать пустую строку; имя
/// читается из пользовательской памяти ровно один раз.
fn relative_to_fd(dirfd: u64, p: String) -> Result<String, Errno> {
    if p.starts_with('/') || dirfd as i32 == AT_FDCWD as i32 {
        return Ok(p);
    }
    if p.is_empty() {
        return Err(Errno::ENOENT);
    }
    let (base, dir) = compat::with_current_compat(|cs| match cs.fds.lock().get(dirfd as u32) {
        Some(OpenObject::Dir { path, node, .. }) => Ok((path.clone(), Arc::clone(node))),
        None => Err(Errno::EBADF),
        _ => Err(Errno::ENOTDIR),
    })
    .ok_or(Errno::EBADF)??;
    let live = walk(&base, true)?;
    if !Arc::ptr_eq(&live, &dir)
        && (live.fs_identity() == 0
            || live.fs_identity() != dir.fs_identity()
            || live.fs_ino() == 0
            || live.fs_ino() != dir.fs_ino()
            || !live.is_directory())
    {
        return Err(Errno::ENOENT);
    }
    Ok(alloc::format!("{}/{}", base.trim_end_matches('/'), p))
}

/// Resolve an *at parent. Single-component relative paths use the pinned
/// directory node rather than re-walking its original spelling; the userspace
/// installer walks one O_NOFOLLOW component at a time through this path.
fn at_parent(dirfd: u64, path: &str) -> Result<(Arc<dyn VfsNode>, String, String), Errno> {
    if path.is_empty() {
        return Err(Errno::ENOENT);
    }
    if !path.starts_with('/') && dirfd as i32 != -100 {
        let (base, base_path) =
            compat::with_current_compat(|cs| match cs.fds.lock().get(dirfd as u32) {
                Some(OpenObject::Dir { node, path, .. }) => Ok((Arc::clone(node), path.clone())),
                Some(_) => Err(Errno::ENOTDIR),
                None => Err(Errno::EBADF),
            })
            .ok_or(Errno::EBADF)??;
        check_node_access(&base, Access::Execute)?;
        if !path.contains('/') && path != "." && path != ".." {
            let abs = alloc::format!("{}/{}", base_path.trim_end_matches('/'), path);
            return Ok((base, String::from(path), abs));
        }
        let absolute = alloc::format!("{}/{}", base_path.trim_end_matches('/'), path);
        return at_parent(AT_FDCWD, &absolute);
    }
    let absolute = resolve_path(path);
    let (parent, name) = absolute.rsplit_once('/').ok_or(Errno::ENOENT)?;
    if name.is_empty() {
        return Err(Errno::EINVAL);
    }
    let node = walk(if parent.is_empty() { "/" } else { parent }, true)?;
    // walk проверяет поиск в предках. Последний каталог ищет имя уже
    // через прямой lookup, поэтому его собственный бит x проверяем здесь.
    if !node.is_directory() {
        return Err(Errno::ENOTDIR);
    }
    check_node_access(&node, Access::Execute)?;
    Ok((node, String::from(name), absolute))
}

fn mutation_errno(error: vfs::VfsError) -> Errno {
    match error {
        vfs::VfsError::NotFound => Errno::ENOENT,
        vfs::VfsError::AlreadyExists => Errno::EEXIST,
        vfs::VfsError::ReadOnly => Errno::EROFS,
        vfs::VfsError::NoSpace => Errno::ENOSPC,
        vfs::VfsError::NotSupported => Errno::EXDEV,
        _ => Errno::EIO,
    }
}

/// `openat` (257): relative to the live directory descriptor.
pub fn sys_openat(dirfd: u64, path: u64, flags: u64, mode: u64) -> Result<u64, Errno> {
    let p = read_user_cstr(path)?;
    let fd = if p.starts_with('/') || dirfd as i32 == -100 {
        open_path(&p, flags, mode as u32)?
    } else {
        let (parent, name, absolute) = at_parent(dirfd, &p)?;
        let node = match parent.lookup(&name) {
            Ok(node) => {
                if flags & O_CREAT_FL != 0 && flags & O_EXCL_FL != 0 {
                    return Err(Errno::EEXIST);
                }
                if node.is_symlink() {
                    if flags & O_NOFOLLOW_FL != 0 {
                        return Err(Errno::ELOOP);
                    }
                    walk(&absolute, true)?
                } else {
                    node
                }
            }
            Err(vfs::VfsError::NotFound) if flags & O_CREAT_FL != 0 => {
                check_dir_mutation(&parent)?;
                let node = parent.create_file(&name).map_err(mutation_errno)?;
                stamp_creation_owner(&node);
                apply_node_mode(&node, (mode as u32 & 0o7777) & !current_umask())?;
                node
            }
            Err(error) => return Err(mutation_errno(error)),
        };
        if flags & 0o200000 != 0 && !node.is_directory() {
            return Err(Errno::ENOTDIR);
        }
        check_open_mode(&node, flags)?;
        if node.is_read_only() && (flags & 3 != 0 || flags & O_TRUNC_FL != 0) {
            return Err(Errno::EROFS);
        }
        if flags & O_TRUNC_FL != 0 {
            if node.is_directory() {
                return Err(Errno::EISDIR);
            }
            node.truncate(0).map_err(truncate_errno)?;
        }
        open_node(&absolute, flags, node)?
    };
    // Учитывать O_CLOEXEC: execve вычищает помеченные дескрипторы.
    if flags & O_CLOEXEC != 0 {
        compat::with_current_compat(|cs| cs.fds.lock().set_cloexec(fd as u32, true));
    }
    Ok(fd)
}

/// `close` (3): освободить дескриптор или `EBADF`, если он не открыт (R2.6, R2.14).
pub fn sys_close(fd: u64) -> Result<u64, Errno> {
    let kind = fd_kind(fd);
    if kind == "inet-udp" {}
    if kind == "inet-tcp" {
        crate::arch::x86_64::linux::inet_sock::tcp_close_fd(fd);
    }
    let kind = fd_kind(fd);
    if kind.starts_with("pipe") {}
    // ЗАМЕЧАНИЕ: UDP-сокет здесь намеренно НЕ удаляется. Любой путь, берущий
    // NET.lock из обработчика syscall, рискует дедлоком: спинлоки выключают IF,
    let closing_vtconsole = matches!(
        resolve_fd(fd as u32),
        Some(Resolved::File { ref node, .. }) if node.is_vtconsole()
    );
    // `/dev/vtfb1`//`/dev/vtinput1`: последний close окна — запрос выхода
    let closing_session = match resolve_fd(fd as u32) {
        Some(Resolved::File { ref node, .. }) => node
            .vtfb_session()
            .or_else(|| node.vtinput_session())
            .or_else(|| node.vtmouse_session()),
        _ => None,
    };
    let closing_uevent = matches!(
        resolve_fd(fd as u32),
        Some(Resolved::File { ref node, .. }) if node.is_uevent()
    );
    let res = compat::with_current_compat(|cs| cs.fds.lock().close(fd as u32));
    match res {
        Some(Ok(())) => {
            if closing_vtconsole {
                crate::drivers::vtsurface::deactivate();
            }
            if let Some(session) = closing_session {
                crate::drivers::session::note_close(session);
            }
            if closing_uevent {
                crate::drivers::usb_uevent::release_reader();
            }
            Ok(0)
        }
        Some(Err(e)) => Err(e),
        None => Err(Errno::EBADF),
    }
}

/// `close_range` (436): закрыть `first..=last`, пропуская незанятые слоты.
/// UNSHARE отделяет общую таблицу до изменения дескрипторов. Обычный close
/// выполняется вне лока реестра, включая TCP/VT/uevent-эффекты.
pub fn sys_close_range(first: u64, last: u64, flags: u64) -> Result<u64, Errno> {
    let flags = flags as u32;
    let plan = compat::with_current_compat(|cs| -> Result<_, Errno> {
        let capacity = cs.fds.lock().capacity();
        let plan = super::io::plan_close_range(first as u32, last as u32, flags, capacity)?;
        if flags & super::io::CLOSE_RANGE_UNSHARE != 0 && Arc::strong_count(&cs.fds) != 1 {
            let copy = cs.fds.lock().clone();
            cs.fds = Arc::new(crate::sync::spinlock::Spinlock::new(copy));
        }
        if plan.cloexec {
            let mut fds = cs.fds.lock();
            for fd in plan.fds.clone() {
                if fds.get(fd as u32).is_some() {
                    fds.set_cloexec(fd as u32, true);
                }
            }
        }
        Ok(plan)
    })
    .ok_or(Errno::EBADF)??;
    if !plan.cloexec {
        for fd in plan.fds {
            // close_range игнорирует ошибки закрытия отдельных дескрипторов.
            let _ = sys_close(fd as u64);
        }
    }
    Ok(0)
}

/// `lseek` (8): переместить смещение дескриптора по `whence`/`offset`,
pub fn sys_lseek(fd: u64, offset: u64, whence: u64) -> Result<u64, Errno> {
    match resolve_fd(fd as u32) {
        None => Err(Errno::EBADF),
        Some(Resolved::InetTcp(_)) | Some(Resolved::InetUdp(_)) => Err(Errno::ESPIPE),
        // Консоль не поддерживает позиционирование — ESPIPE, как pipe.
        Some(Resolved::Console) | Some(Resolved::Stdin) => Err(Errno::ESPIPE),
        Some(Resolved::PipeRead(_)) | Some(Resolved::PipeWrite(_)) => Err(Errno::ESPIPE),
        Some(Resolved::Socket { .. }) => Err(Errno::ESPIPE),
        Some(Resolved::Eventfd { .. })
        | Some(Resolved::Epoll)
        | Some(Resolved::Timerfd(_))
        | Some(Resolved::Signalfd(_)) => Err(Errno::ESPIPE),
        // Дескриптор каталога поддерживает перемотку/позиционирование курсора
        Some(Resolved::Dir) => {
            if whence != super::io::SEEK_SET as u64 {
                return Err(Errno::EINVAL);
            }
            compat::with_current_compat(|cs| {
                if let Some(OpenObject::Dir { index, .. }) = cs.fds.lock().get_mut(fd as u32) {
                    *index = offset as usize;
                }
            });
            Ok(offset)
        }
        Some(Resolved::File { node, .. })
            if node.is_vtconsole()
                || node.is_vtinput()
                || node.vtfb_session().is_some()
                || node.vtinput_session().is_some()
                || node.vtmouse_session().is_some() =>
        {
            Err(Errno::ESPIPE)
        }
        Some(Resolved::File { node, offset: cur }) => {
            let size = node.size();
            let new_off = plan_lseek(whence as u32, cur, size, offset as i64)?;
            set_fd_offset(fd as u32, new_off);
            Ok(new_off)
        }
    }
}

/// `ftruncate` (77): изменить размер открытого regular-файла.
/// Дескриптор обязан быть открыт на запись; символьные устройства (`fb0`,
pub fn sys_ftruncate(fd: u64, length: u64) -> Result<u64, Errno> {
    let resolved = resolve_fd(fd as u32).ok_or(Errno::EBADF)?;
    if let Resolved::File { node, .. } = &resolved {
        if node.is_read_only() {
            return Err(Errno::EROFS);
        }
    }
    let acc = fd_open_flags(fd as u32).ok_or(Errno::EBADF)? & 0o3;
    if acc == 0 {
        return Err(Errno::EINVAL);
    }
    match resolved {
        Resolved::File { node, .. } => {
            if node.is_fbdev()
                || node.is_evdev()
                || node.is_vtconsole()
                || node.is_vtinput()
                || node.vtfb_session().is_some()
                || node.vtinput_session().is_some()
                || node.vtmouse_session().is_some()
            {
                return Err(Errno::EINVAL);
            }
            if node.is_read_only() {
                return Err(Errno::EROFS);
            }
            node.truncate(length).map_err(truncate_errno)?;
            Ok(0)
        }
        _ => Err(Errno::EINVAL),
    }
}

/// `truncate` (76): то же по пути (путь разыменовывается, как в `open`).
pub fn sys_truncate(path: u64, length: u64) -> Result<u64, Errno> {
    let p = read_user_cstr(path)?;
    let abs = resolve_path(&p);
    let node = walk(&abs, true)?;
    if node.is_directory() {
        return Err(Errno::EISDIR);
    }
    if node.is_read_only() {
        return Err(Errno::EROFS);
    }
    node.truncate(length).map_err(truncate_errno)?;
    Ok(0)
}

fn truncate_errno(e: crate::vfs::VfsError) -> Errno {
    match e {
        crate::vfs::VfsError::ReadOnly => Errno::EROFS,
        crate::vfs::VfsError::NoSpace => Errno::ENOSPC,
        crate::vfs::VfsError::NotSupported | crate::vfs::VfsError::InvalidArgument => Errno::EINVAL,
        _ => Errno::EIO,
    }
}

/// `st_dev`, сообщаемый для всех файлов VFS (произвольный, но ненулевой; 8:0).
pub(crate) const STAT_DEV_VFS: u64 = 0x0800;

/// Ненулевой запасной inode для синтетических узлов без идентичности ФС:
fn synth_ino(name: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in name.as_bytes() {
        h = (h ^ *b as u64).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h | (1 << 63)
}

/// stat-идентичность inode узла: его ino из ФС, если есть, иначе синтетический
/// FNV-запасной. Это ключ индексации `mode_overrides`, поэтому он должен
pub(crate) fn node_ino(node: &Arc<dyn VfsNode>) -> u64 {
    match node.fs_ino() {
        0 => synth_ino(node.name()),
        ino => ino,
    }
}

/// Переопределение битов прав для `ino` в текущем процессе (после `chmod` или
fn mode_override_perms(ino: u64) -> Option<u32> {
    compat::with_current_compat(|cs| cs.mode_overrides.get(&ino).copied()).flatten()
}

// ─── проверки прав на границе syscall ───────────────────────────────────────

/// Снимок креденшелов вызывающего процесса (`ROOT` для нативной задачи).
fn current_creds() -> Creds {
    compat::current_creds()
}

/// Может ли вызывающий обратиться к `node` для `access`? Иначе `EACCES`.
fn check_node_access(node: &Arc<dyn VfsNode>, access: Access) -> Result<(), Errno> {
    if current_creds().may(node.mode(), node.owner(), access) {
        Ok(())
    } else {
        Err(Errno::EACCES)
    }
}

/// Создание, удаление или переименование записи требуют write И execute на
fn check_dir_mutation(dir: &Arc<dyn VfsNode>) -> Result<(), Errno> {
    check_dir_mutation_of(dir, None)
}

/// [`check_dir_mutation`] плюс sticky-правило для существующей записи.
/// `child_owner` — владелец удаляемой/переименовываемой записи (`None` для
/// root'у, владельцу каталога и владельцу самой записи — иначе один
fn check_dir_mutation_of(
    dir: &Arc<dyn VfsNode>,
    child_owner: Option<(u32, u32)>,
) -> Result<(), Errno> {
    let creds = current_creds();
    let mode = dir.mode();
    let owner = dir.owner();
    if !(creds.may(mode, owner, Access::Write) && creds.may(mode, owner, Access::Execute)) {
        return Err(Errno::EACCES);
    }
    match child_owner {
        Some(child) if !creds.may_delete_child(mode, owner, child) => Err(Errno::EPERM),
        _ if dir.is_read_only() => Err(Errno::EROFS),
        _ => Ok(()),
    }
}

/// Какой доступ к существующему узлу требует уже открытый вызов `open(2)`.
fn check_open_mode(node: &Arc<dyn VfsNode>, flags: u64) -> Result<(), Errno> {
    let acc = flags & 0o3;
    let creds = current_creds();
    let mode = node.mode();
    let owner = node.owner();
    let read_ok = || creds.may(mode, owner, Access::Read);
    let write_ok = || creds.may(mode, owner, Access::Write);
    match acc {
        0 => {
            if read_ok() {
                Ok(())
            } else {
                Err(Errno::EACCES)
            }
        }
        1 => {
            if write_ok() {
                Ok(())
            } else {
                Err(Errno::EACCES)
            }
        }
        2 => {
            if read_ok() && write_ok() {
                Ok(())
            } else {
                Err(Errno::EACCES)
            }
        }
        _ => Err(Errno::EINVAL),
    }
    .and_then(|()| {
        if flags & O_TRUNC_FL != 0 && !write_ok() {
            Err(Errno::EACCES)
        } else {
            Ok(())
        }
    })
}

/// Сохранить `perms` на `node` и отразить их в stat-переопределении процесса.
fn apply_node_mode(node: &Arc<dyn VfsNode>, perms: u32) -> Result<(), Errno> {
    if node.is_read_only() {
        return Err(Errno::EROFS);
    }
    match node.set_mode(perms) {
        Ok(()) | Err(crate::vfs::VfsError::NotSupported) => {
            record_mode_override(node_ino(node), perms);
            Ok(())
        }
        Err(_) => Err(Errno::EIO),
    }
}

/// Проставить новому узлу effective uid/egid создателя.
/// место, где известна личность вызывающего, поэтому не-root создатель должен
/// стать владельцем здесь, иначе он никогда не сможет сделать `chmod` только что
/// Синтетические узлы не хранят владельца (`NotSupported`); это документированное
fn stamp_creation_owner(node: &Arc<dyn VfsNode>) {
    let creds = current_creds();
    if creds.euid != 0 || creds.egid != 0 {
        let _ = node.set_owner(creds.euid, creds.egid);
    }
}

/// Проверка root-или-владелец, общая для `chmod`/`fchmod`.
fn check_chmod_allowed(node: &Arc<dyn VfsNode>) -> Result<(), Errno> {
    if current_creds().may_chmod(node.owner()) {
        if node.is_read_only() {
            Err(Errno::EROFS)
        } else {
            Ok(())
        }
    } else {
        Err(Errno::EPERM)
    }
}

/// Проверка только-root, общая для `chown`/`fchown`.
fn check_chown_allowed() -> Result<(), Errno> {
    if current_creds().may_chown() {
        Ok(())
    } else {
        Err(Errno::EPERM)
    }
}

/// Разрешить пару `(uid, gid)` для `chown(2)`: `(u32)-1` означает «оставить
fn resolve_chown_ids(node: &Arc<dyn VfsNode>, uid: u64, gid: u64) -> Result<(u32, u32), Errno> {
    let (cur_uid, cur_gid) = node.owner();
    let new_uid = optional_owner_id(uid, cur_uid);
    let new_gid = optional_owner_id(gid, cur_gid);
    if new_uid > u16::MAX as u32 || new_gid > u16::MAX as u32 {
        return Err(Errno::EINVAL);
    }
    Ok((new_uid, new_gid))
}

#[inline]
fn optional_owner_id(raw: u64, current: u32) -> u32 {
    match raw as u32 {
        u32::MAX => current,
        v => v,
    }
}

/// Применить `chown` к `node` или вернуть `EPERM`, если у узла нет постоянного владельца.
fn apply_node_owner(node: &Arc<dyn VfsNode>, uid: u64, gid: u64) -> Result<(), Errno> {
    let (new_uid, new_gid) = resolve_chown_ids(node, uid, gid)?;
    if node.is_read_only() {
        return Err(Errno::EROFS);
    }
    match node.set_owner(new_uid, new_gid) {
        Ok(()) => Ok(()),
        // Синтетические узлы не хранят владельца; сообщить успех было бы ложью
        Err(crate::vfs::VfsError::NotSupported) => Err(Errno::EPERM),
        Err(crate::vfs::VfsError::InvalidArgument) => Err(Errno::EINVAL),
        Err(crate::vfs::VfsError::ReadOnly) => Err(Errno::EROFS),
        Err(_) => Err(Errno::EIO),
    }
}

/// Текущий umask процесса (022 для нативных задач без compat-состояния).
fn current_umask() -> u32 {
    compat::with_current_compat(|cs| cs.umask).unwrap_or(0o022)
}

/// Записать `perms` (биты 0o7777) для `ino` в переопределения прав текущего процесса.
fn record_mode_override(ino: u64, perms: u32) {
    compat::with_current_compat(|cs| {
        cs.mode_overrides.insert(ino, perms);
    });
}

/// Биты прав `st_mode` для `node`: переопределение процесса, если оно записано,
fn stat_mode_for(node: &Arc<dyn VfsNode>) -> u32 {
    // Переопределение хранится для синтетических узлов (`/proc`, `/dev`, ramfs),
    let perms = match mode_override_perms(node_ino(node)) {
        Some(p) => p,
        None => node.mode() & 0o7777,
    };
    if node.is_directory() {
        S_IFDIR | perms
    } else if node.is_symlink() {
        S_IFLNK | perms
    } else if node.is_blockdev() {
        S_IFBLK | perms
    } else if node.is_fbdev()
        || node.is_evdev()
        || node.is_vtconsole()
        || node.is_vtinput()
        || node.vtfb_session().is_some()
        || node.vtinput_session().is_some()
        || node.vtmouse_session().is_some()
        || node.is_uevent()
    {
        // Символьные устройства варианта B: композитор видит S_IFCHR, как
        S_IFCHR | perms
    } else {
        S_IFREG | perms
    }
}

/// Заполнить [`LinuxStat`] для узла и скопировать его в проверенный буфер пользователя.
fn write_stat(node: &Arc<dyn VfsNode>, statbuf: u64) -> Result<u64, Errno> {
    let mode = stat_mode_for(node);
    let (uid, gid) = node.owner();
    let mut stat = encode_stat(node.size(), mode, uid, gid);
    // Идентичность файла важна. ld.so из glibc дедуплицирует загруженные
    stat.st_dev = STAT_DEV_VFS;
    stat.st_ino = node_ino(node);
    // Жёсткие ссылки: ext2 сообщает `i_links_count`, поэтому два имени одного
    stat.st_nlink = node.nlink();
    stat.st_blocks = (stat.st_size + 511) / 512;
    apply_stat_times(&mut stat, node);
    write_stat_struct(&stat, statbuf)?;
    Ok(0)
}

fn apply_stat_times(stat: &mut LinuxStat, node: &Arc<dyn VfsNode>) {
    if let Some(times) = node.times() {
        stat.st_atime = times.atime;
        stat.st_mtime = times.mtime;
        stat.st_ctime = times.ctime;
    }
}

/// Заполнить [`LinuxStat`], описывающий саму символическую ссылку (`lstat`).
/// ссылка ext2 (цель ≥ 60 байт) владеет блоком данных, а точность уровня `du`
fn write_link_stat(node: &Arc<dyn VfsNode>, statbuf: u64) -> Result<(), Errno> {
    let len = node.read_link().map(|t| t.len() as u64).unwrap_or(0);
    let (uid, gid) = node.owner();
    let mut stat = encode_stat(len, S_IFLNK | 0o777, uid, gid);
    stat.st_dev = STAT_DEV_VFS;
    stat.st_ino = node_ino(node);
    stat.st_nlink = node.nlink();
    stat.st_blocks = 0;
    apply_stat_times(&mut stat, node);
    write_stat_struct(&stat, statbuf)
}

/// Скопировать полностью собранный [`LinuxStat`] в проверенный буфер пользователя.
fn write_stat_struct(stat: &LinuxStat, statbuf: u64) -> Result<(), Errno> {
    let bytes = unsafe {
        core::slice::from_raw_parts(
            stat as *const LinuxStat as *const u8,
            core::mem::size_of::<LinuxStat>(),
        )
    };
    copy_out(statbuf, bytes)
}

/// `stat` (4): статус файла по пути в пользовательский `struct stat`.
/// Семантика — как у Linux `stat`: конечная символическая ссылка
pub fn sys_stat(path: u64, statbuf: u64) -> Result<u64, Errno> {
    sys_newfstatat(AT_FDCWD, path, statbuf, 0)
}

/// `lstat` (6): статус самого пути, конечный символический компонент НЕ
pub fn sys_lstat(path: u64, statbuf: u64) -> Result<u64, Errno> {
    sys_newfstatat(AT_FDCWD, path, statbuf, AT_SYMLINK_NOFOLLOW)
}

/// `fstat` (5): заполнить пользовательский `struct stat` для открытого
pub fn sys_fstat(fd: u64, statbuf: u64) -> Result<u64, Errno> {
    check_user_ptr_writable(statbuf, core::mem::size_of::<LinuxStat>() as u64)?;
    match resolve_fd(fd as u32) {
        None => Err(Errno::EBADF),
        Some(Resolved::InetTcp(_) | Resolved::InetUdp(_) | Resolved::Socket { .. }) => {
            // fstat принимает 144 байта LinuxStat. У statx свой буфер (256 байт)
            // и другое смещение поля режима, в том числе для сетевых сокетов.
            let stat = encode_stat(0, S_IFSOCK | 0o666, 0, 0);
            write_stat_struct(&stat, statbuf)?;
            Ok(0)
        }
        Some(Resolved::Console)
        | Some(Resolved::Stdin)
        | Some(Resolved::PipeRead(_))
        | Some(Resolved::PipeWrite(_))
        | Some(Resolved::Eventfd { .. })
        | Some(Resolved::Timerfd(_))
        | Some(Resolved::Signalfd(_))
        | Some(Resolved::Epoll) => {
            let stat = encode_stat(0, S_IFCHR | 0o620, 0, 0);
            write_stat_struct(&stat, statbuf)?;
            Ok(0)
        }
        Some(Resolved::Dir) => write_stat(&open_vfs_node(fd)?, statbuf),
        Some(Resolved::File { node, .. }) => write_stat(&node, statbuf),
    }
}

/// `newfstatat` (262): stat relative to AT_FDCWD or a live directory descriptor.
pub fn sys_newfstatat(dirfd: u64, path: u64, statbuf: u64, flags: u64) -> Result<u64, Errno> {
    const AT_NO_AUTOMOUNT: u64 = 0x800;
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH | AT_NO_AUTOMOUNT) != 0 {
        return Err(Errno::EINVAL);
    }
    check_user_ptr_writable(statbuf, core::mem::size_of::<LinuxStat>() as u64)?;
    let p = read_user_cstr(path)?;
    if p.is_empty() {
        if flags & AT_EMPTY_PATH == 0 {
            return Err(Errno::ENOENT);
        }
        return if dirfd as i32 == -100 {
            write_stat(&walk(&resolve_path("."), true)?, statbuf)
        } else {
            sys_fstat(dirfd, statbuf)
        };
    }
    if !p.starts_with('/') && dirfd as i32 != -100 {
        let (parent, name, absolute) = at_parent(dirfd, &p)?;
        let node = parent.lookup(&name).map_err(mutation_errno)?;
        if node.is_symlink() {
            if flags & AT_SYMLINK_NOFOLLOW != 0 {
                write_link_stat(&node, statbuf)?;
                return Ok(0);
            }
            return write_stat(&walk(&absolute, true)?, statbuf);
        }
        return write_stat(&node, statbuf);
    }
    let abs = resolve_path(&p);
    if flags & AT_SYMLINK_NOFOLLOW != 0 {
        // `lstat`: описать саму ссылку, а не то, куда она указывает
        let node = walk(&abs, false)?;
        if node.is_symlink() {
            write_link_stat(&node, statbuf)?;
            return Ok(0);
        }
        return write_stat(&node, statbuf);
    }
    // `stat`: разыменовать конечную ссылку (висячая — ENOENT, цикл — ELOOP).
    let node = walk(&abs, true)?;
    write_stat(&node, statbuf)
}

/// `utimensat` (280), включая `futimens`: Linux передаёт NULL вместо пути
/// для обновления inode открытого fd.
pub fn sys_utimensat(dirfd: u64, path: u64, times: u64, flags: u64) -> Result<u64, Errno> {
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 || (path == 0 && flags != 0) {
        return Err(Errno::EINVAL);
    }
    let [atime, mtime] = read_file_time_request(times, false)?;
    if atime == FileTimeUpdate::Omit && mtime == FileTimeUpdate::Omit {
        return Ok(0);
    }
    let node = file_time_node(dirfd, path, flags)?;
    set_file_times(&node, atime, mtime)
}

/// `futimesat` (261): старый ABI, timeval вместо timespec.
pub fn sys_futimesat(dirfd: u64, path: u64, times: u64) -> Result<u64, Errno> {
    let [atime, mtime] = read_file_time_request(times, true)?;
    let node = file_time_node(dirfd, path, 0)?;
    set_file_times(&node, atime, mtime)
}

fn read_file_time_request(ptr: u64, legacy_timeval: bool) -> Result<[FileTimeUpdate; 2], Errno> {
    if ptr == 0 {
        return Ok([FileTimeUpdate::Now; 2]);
    }
    let [atime_sec, atime_subsec, mtime_sec, mtime_subsec] =
        crate::arch::cpu::without_interrupts(|| -> Result<_, Errno> {
            check_user_ptr(ptr, 32)?;
            // SAFETY: четыре слова ABI проверены; общая таблица страниц не
            // изменится между проверкой и чтением, выравнивание не требуется.
            Ok(unsafe { core::ptr::read_unaligned(ptr as *const [i64; 4]) })
        })?;
    Ok([
        FileTimeUpdate::decode(atime_sec, atime_subsec, legacy_timeval)?,
        FileTimeUpdate::decode(mtime_sec, mtime_subsec, legacy_timeval)?,
    ])
}

fn file_time_node(dirfd: u64, path: u64, flags: u64) -> Result<Arc<dyn VfsNode>, Errno> {
    if path == 0 {
        return open_vfs_node(dirfd);
    }
    let p = read_user_cstr(path)?;
    let at_cwd = dirfd as i32 == AT_FDCWD as i32;
    if p.is_empty() {
        if flags & AT_EMPTY_PATH == 0 {
            return Err(Errno::ENOENT);
        }
        return if at_cwd {
            walk(&resolve_path(""), true)
        } else {
            open_vfs_node(dirfd)
        };
    }
    let p = relative_to_fd(dirfd, p)?;
    let trailing_slash = p.ends_with('/');
    let node = walk(
        &resolve_path(&p),
        flags & AT_SYMLINK_NOFOLLOW == 0 || trailing_slash,
    )?;
    if trailing_slash && !node.is_directory() {
        return Err(Errno::ENOTDIR);
    }
    Ok(node)
}

fn set_file_times(
    node: &Arc<dyn VfsNode>,
    atime: FileTimeUpdate,
    mtime: FileTimeUpdate,
) -> Result<u64, Errno> {
    if node.is_read_only() {
        return Err(Errno::EROFS);
    }
    let creds = current_creds();
    let owner = node.owner();
    if !creds.may_chmod(owner) {
        if atime != FileTimeUpdate::Now || mtime != FileTimeUpdate::Now {
            return Err(Errno::EPERM);
        }
        if !creds.may(node.mode(), owner, Access::Write) {
            return Err(Errno::EACCES);
        }
    }
    let now = vfs::FileTimes::now().ctime;
    node.set_times(atime.resolve(now), mtime.resolve(now), now)
        .map_err(|error| match error {
            vfs::VfsError::NotSupported => Errno::EOPNOTSUPP,
            vfs::VfsError::ReadOnly => Errno::EROFS,
            vfs::VfsError::NotFound => Errno::ENOENT,
            vfs::VfsError::InvalidArgument => Errno::EINVAL,
            _ => Errno::EIO,
        })?;
    Ok(0)
}

/// `ioctl` (16): консоль/stdin отвечают на базовые tty-запросы (`TCGETS`,
pub fn sys_ioctl(fd: u64, request: u64, arg: u64) -> Result<u64, Errno> {
    const FIONREAD: u64 = 0x541b;
    if request == FIONREAD {
        let n = match resolve_fd(fd as u32) {
            Some(Resolved::InetUdp(u)) => u.next_len().unwrap_or(0),
            None => return Err(Errno::EBADF),
            _ => return Err(Errno::ENOTTY),
        };
        publish_read(arg, &(n as i32).to_ne_bytes())?;
        return Ok(0);
    }
    // FIOCLEX/FIONCLEX ставят/снимают у fd флаг close-on-exec. Здесь ioctl
    const FIONCLEX: u64 = 0x5450;
    const FIOCLEX: u64 = 0x5451;
    if request == FIOCLEX || request == FIONCLEX {
        return match resolve_fd(fd as u32) {
            None => Err(Errno::EBADF),
            Some(_) => Ok(0),
        };
    }
    // FIONBIO. В libuv на Linux uv__nonblock — это ioctl(FIONBIO), а НЕ
    const FIONBIO: u64 = 0x5421;
    if request == FIONBIO {
        check_user_ptr(arg, 4)?;
        let on = unsafe { core::ptr::read_unaligned(arg as *const u32) } != 0;
        // stdin — это терминал КОНСОЛЬНОЙ СЕССИИ задачи: O_NONBLOCK окна не
        // должен переводить в неблокирующий режим stdin boot-shell'а.
        let session = crate::drivers::session::current();

        return compat::with_current_compat(|cs| {
            let mut fds = cs.fds.lock();
            let obj = fds.get_mut(fd as u32).ok_or(Errno::EBADF)?;
            match obj {
                OpenObject::PipeRead(e) => *e = e.with_nonblocking(on),
                OpenObject::PipeWrite(e) => *e = e.with_nonblocking(on),
                OpenObject::Socket { rx, tx } => {
                    let nrx = rx.with_nonblocking(on);
                    let ntx = tx.with_nonblocking(on);
                    *rx = nrx;
                    *tx = ntx;
                }
                OpenObject::UnixListener(l) => l.inner.lock().nonblocking = on,
                OpenObject::InetTcp(t) => t
                    .nonblocking
                    .store(on, core::sync::atomic::Ordering::Relaxed),
                OpenObject::UnixSocketUnbound { nonblocking } => *nonblocking = on,
                OpenObject::Stdin => {
                    STDIN_NONBLOCK[pending_slot(session)]
                        .store(on, core::sync::atomic::Ordering::Relaxed);
                }
                _ => {}
            }
            fds.set_nonblocking_flag(fd as u32, on);
            Ok(0)
        })
        .unwrap_or(Err(Errno::EBADF));
    }
    match resolve_fd(fd as u32) {
        None => Err(Errno::EBADF),
        Some(Resolved::File { node, .. }) if node.is_fbdev() => fb_ioctl(&node, request, arg),
        Some(Resolved::File { node, .. }) if node.is_vtconsole() => {
            vtconsole_ioctl(&node, request, arg)
        }
        // Поверхность слота (multi-session #167): не только vtfb1.
        Some(Resolved::File { node, .. }) if node.vtfb_session().is_some() => {
            vtfb_ioctl(&node, request, arg)
        }
        // `/dev/uevent` — единственный ioctl `PUEV_IOC_SNAPSHOT`.
        Some(Resolved::File { node, .. }) if node.is_uevent() => uevent_ioctl(request),
        // Вход окна: tty-запросы относятся к ТЕРМИНАЛУ ЭТОГО слота (#172:
        Some(Resolved::File { node, .. }) if node.vtinput_session().is_some() => {
            let session = node.vtinput_session().unwrap_or(1);
            if request == crate::drivers::vtinput::VTINPUT_SET_FOCUS {
                crate::drivers::vtinput::set_focus(session, arg != 0);
                Ok(0)
            } else {
                tty_ioctl(session, request, arg)
            }
        }
        Some(Resolved::Console) | Some(Resolved::Stdin) => {
            tty_ioctl(crate::drivers::session::current(), request, arg)
        }
        // Сетевые `SIOCGIF*` — на любом `AF_INET`-сокете, как в Linux. До этой
        Some(Resolved::InetTcp(_)) | Some(Resolved::InetUdp(_)) => {
            net_if_sys::if_ioctl(request, arg)
        }
        // tty-запрос на не-tty дескриптор — «неподходящий ioctl для
        Some(_) => {
            // Пробы tty (isatty и компании) на не-tty fd — рутинный шум;
            if !(0x5401..=0x5420).contains(&request) {}
            Err(Errno::ENOTTY)
        }
    }
}

// ─── поверхность tty ────────────────────────────────────────────────────────

/// `ioctl(/dev/fb0)`: `FBIOGET_VSCREENINFO`/`FBIOGET_FSCREENINFO`.
fn fb_ioctl(node: &Arc<dyn VfsNode>, request: u64, arg: u64) -> Result<u64, Errno> {
    use crate::drivers::fb_abi::{
        encode_fix, encode_var, FbBitfield, FixScreenInfo, VarScreenInfo, FBIOGET_FSCREENINFO,
        FBIOGET_VSCREENINFO, FB_FIX_SIZE, FB_VAR_SIZE, FB_VISUAL_TRUECOLOR,
    };
    let info = node.fb_info().ok_or(Errno::ENODEV)?;
    match request {
        FBIOGET_VSCREENINFO => {
            let var = VarScreenInfo {
                xres: info.width,
                yres: info.height,
                xres_virtual: info.width,
                yres_virtual: info.height,
                xoffset: 0,
                yoffset: 0,
                bits_per_pixel: info.bpp,
                grayscale: 0,
                red: FbBitfield {
                    offset: info.red_offset,
                    length: info.red_length,
                },
                green: FbBitfield {
                    offset: info.green_offset,
                    length: info.green_length,
                },
                blue: FbBitfield {
                    offset: info.blue_offset,
                    length: info.blue_length,
                },
                transp: FbBitfield {
                    offset: info.transp_offset,
                    length: info.transp_length,
                },
                ..Default::default()
            };
            check_user_ptr_writable(arg, FB_VAR_SIZE as u64)?;
            copy_out(arg, &encode_var(&var))?;
            Ok(0)
        }
        FBIOGET_FSCREENINFO => {
            let fix = FixScreenInfo {
                id: crate::drivers::fb_abi::padded_id(b"paghfb"),
                smem_start: info.phys,
                smem_len: core::cmp::min(info.smem_len, u32::MAX as u64) as u32,
                // FB_TYPE_PACKED_PIXELS
                type_: 0,
                type_aux: 0,
                visual: FB_VISUAL_TRUECOLOR,
                line_length: info.pitch,
            };
            check_user_ptr_writable(arg, FB_FIX_SIZE as u64)?;
            copy_out(arg, &encode_fix(&fix))?;
            Ok(0)
        }
        _ => Err(Errno::ENOTTY),
    }
}

/// `ioctl(/dev/vtconsole0)`: `PGVT_IOC_INFO` (ABI v1).
fn vtconsole_ioctl(node: &Arc<dyn VfsNode>, request: u64, arg: u64) -> Result<u64, Errno> {
    use crate::drivers::vt_abi::{encode_info, PgvtInfo, PGVT_IOC_INFO};
    let info = node.vtconsole_info().ok_or(Errno::ENODEV)?;
    if request != PGVT_IOC_INFO {
        return Err(Errno::ENOTTY);
    }
    let out = PgvtInfo {
        abi_version: 1,
        total_bytes: info.total_bytes,
        cols: info.cols as u32,
        rows: info.rows as u32,
        cell_size: 16,
        header_len: 128,
        reserved: [0, 0],
    };
    check_user_ptr_writable(arg, 32)?;
    copy_out(arg, &encode_info(&out))?;
    Ok(0)
}

/// `ioctl(/dev/vtfb1)`: `VTFBIOGET_INFO` (0x4700, 24 байта LE).
fn vtfb_ioctl(node: &Arc<dyn VfsNode>, request: u64, arg: u64) -> Result<u64, Errno> {
    use crate::drivers::vtfb_abi::{encode_info, VTFBIOGET_INFO, VTFB_INFO_SIZE};
    // `ENODEV` после выхода сессии — контракт `vtfb1`: он относится и к
    let info = node.vtfb_info().ok_or(Errno::ENODEV)?;
    // Размер терминала сессии нужен клиенту и на fd поверхности: он может
    if request == super::tty::TIOCGWINSZ {
        return winsize_ioctl(1, request, arg);
    }
    if request != VTFBIOGET_INFO {
        return Err(Errno::ENOTTY);
    }
    check_user_ptr_writable(arg, VTFB_INFO_SIZE as u64)?;
    copy_out(arg, &encode_info(&info))?;
    Ok(0)
}

/// `TIOCGWINSZ`/`TIOCSWINSZ` для сессии `session`.
fn winsize_ioctl(session: usize, request: u64, arg: u64) -> Result<u64, Errno> {
    match super::tty::winsize_request(request) {
        Some(super::tty::WinsizeRequest::Get) => {
            check_user_ptr_writable(arg, super::tty::WINSIZE_SIZE as u64)?;
            let ws = crate::drivers::tty::winsize_for(session);
            copy_out(arg, &super::tty::encode_winsize(&ws))?;
            Ok(0)
        }
        Some(super::tty::WinsizeRequest::Set) => {
            // `copy_in` проверяет диапазон и отображаемость страниц (precondition
            let raw = copy_in(arg, super::tty::WINSIZE_SIZE as u64)?;
            let ws = super::tty::decode_winsize(&raw).ok_or(Errno::EINVAL)?;
            crate::drivers::tty::set_winsize_for(session, ws);
            Ok(0)
        }
        None => Err(Errno::ENOTTY),
    }
}

/// `TCGETS`: прочитать атрибуты терминала (`struct termios`).
const TCGETS: u64 = 0x5401;
/// `TCSETS` / `TCSETSW` / `TCSETSF`: задать атрибуты терминала (принимаются, игнорируются).
const TCSETS: u64 = 0x5402;
const TCSETSW: u64 = 0x5403;
const TCSETSF: u64 = 0x5404;

/// Размер Linux `struct termios` в байтах (4×u32 + c_line + c_cc[19]).
const TERMIOS_SIZE: usize = 36;

/// Собрать правдоподобный образ `struct termios` в cooked-режиме: ICRNL|IXON,
fn build_termios(session: usize) -> [u8; TERMIOS_SIZE] {
    let mut t = [0u8; TERMIOS_SIZE];
    let c_iflag: u32 = 0x0500; // ICRNL | IXON
    let c_oflag: u32 = 0x0005; // OPOST | ONLCR
    let c_cflag: u32 = 0x00BF; // B38400 | CS8 | CREAD
    let (raw_now, echo_now) = crate::task::compat::with_current_compat(|cs| (cs.raw_mode, cs.echo))
        .unwrap_or((false, true));
    let mut c_lflag: u32 = 0x8A3B; // ISIG|ICANON|ECHO|ECHOE|ECHOK|ECHOCTL|ECHOKE|IEXTEN
    if raw_now {
        c_lflag &= !0x0002u32;
    } // ICANON
    if !echo_now {
        c_lflag &= !0x0008u32;
    } // ECHO
    if crate::drivers::tty::tostop_for(session) {
        c_lflag |= TOSTOP;
    }
    t[0..4].copy_from_slice(&c_iflag.to_le_bytes());
    t[4..8].copy_from_slice(&c_oflag.to_le_bytes());
    t[8..12].copy_from_slice(&c_cflag.to_le_bytes());
    t[12..16].copy_from_slice(&c_lflag.to_le_bytes());
    t[16] = 0; // c_line
               // c_cc: VINTR VQUIT VERASE VKILL VEOF VTIME VMIN VSWTC VSTART VSTOP VSUSP
    let c_cc: [u8; 19] = [
        3, 28, 127, 21, 4, 0, 1, 0, 17, 19, 26, 0, 18, 15, 23, 22, 0, 0, 0,
    ];
    t[17..36].copy_from_slice(&c_cc);
    t
}

/// ioctl консоли/stdin СЕССИИ `session`: ровно столько tty-поверхности, чтобы
fn tty_ioctl(session: usize, request: u64, arg: u64) -> Result<u64, Errno> {
    // winsize — общий для всех tty-запросов путь (в т.ч. на `/dev/vtinput1`).
    if super::tty::winsize_request(request).is_some() {
        return winsize_ioctl(session, request, arg);
    }
    match request {
        TCGETS => {
            check_user_ptr_writable(arg, TERMIOS_SIZE as u64)?;
            copy_out(arg, &build_termios(session))?;
            Ok(0)
        }
        // Если ICANON снят, переключаемся в raw-режим, чтобы чтения
        TCSETS | TCSETSW | TCSETSF => {
            if arg != 0 {
                // Проверка указателя обязательна: если проигнорировать её
                check_user_ptr(arg, TERMIOS_SIZE as u64)?;
                // c_lflag лежит по смещению 12; ICANON = 0x02
                let c_lflag = unsafe { core::ptr::read_unaligned((arg + 12) as *const u32) };
                let raw = c_lflag & 0x02 == 0; // ICANON снят => raw-режим
                                               // Отслеживать и ECHO (0x08), чтобы raw-чтения знали,
                                               // должен ли сам kernel эхо-печатать введённые символы.
                let echo = c_lflag & 0x08 != 0;
                crate::task::compat::with_current_compat(|cs| {
                    if cs.raw_mode != raw {
                        *RAW_KEYS[pending_slot(session)].lock() = (None, None);
                    }
                    cs.raw_mode = raw;
                    cs.echo = echo;
                });
                // TOSTOP (0x100) — состояние ТЕРМИНАЛА СЕССИИ, а не процесса: он
                crate::drivers::tty::set_tostop_for(session, c_lflag & TOSTOP != 0);
            }
            Ok(0)
        }
        // winsize обработан выше общим путём (per-session).
        TIOCGPGRP => {
            check_user_ptr_writable(arg, 4)?;
            let pg = crate::drivers::tty::foreground_pgid_for(session) as u32;
            copy_out(arg, &pg.to_le_bytes())?;
            Ok(0)
        }
        TIOCSPGRP => {
            // Аргумент — `int *` (tcsetpgrp из glibc передаёт &pgrp): 32-битное
            check_user_ptr(arg, 4)?;
            // SAFETY: проверено выше; чтение невыровненное, потому что
            // пользовательский указатель не даёт гарантии выравнивания.
            let raw = unsafe { core::ptr::read_unaligned(arg as *const u32) };
            let target = super::tty::decode_pgrp_arg(raw)?;
            let live = !compat::group_pids(target).is_empty();
            super::tty::may_set_foreground(
                target,
                live,
                crate::drivers::tty::shell_pgid_for(session),
                crate::drivers::tty::foreground_pgid_for(session),
            )?;
            crate::drivers::tty::set_foreground_pgid_for(session, target);
            Ok(0)
        }
        _ => Err(Errno::ENOTTY),
    }
}

// Байты cooked-строки, которые предыдущий read(2) не потребил —
// Очередь — на КОНСОЛЬНУЮ СЕССИЮ: ввод окна (`/dev/vtinput1`) не должен
static STDIN_PENDING: [crate::sync::spinlock::Spinlock<alloc::vec::Vec<u8>>;
    crate::drivers::session_route::MAX_SESSIONS] =
    [const { crate::sync::spinlock::Spinlock::new(alloc::vec::Vec::new()) };
        crate::drivers::session_route::MAX_SESSIONS];

fn pending_slot(session: usize) -> usize {
    if session < crate::drivers::session_route::MAX_SESSIONS {
        session
    } else {
        crate::drivers::session_route::BOOT_SESSION
    }
}

/// Положить байты в stdin foreground-процесса сессии `session`
/// читатель не должен дать userspace бесконечно растить kernel-heap.
pub fn push_stdin_bytes_for(session: usize, bytes: &[u8]) {
    const MAX_PENDING: usize = 4096;
    let slot = pending_slot(session);
    let mut q = STDIN_PENDING[slot].lock();
    let room = MAX_PENDING.saturating_sub(q.len());
    if room != 0 {
        q.extend_from_slice(&bytes[..core::cmp::min(bytes.len(), room)]);
    }
}

/// [`push_stdin_bytes_for`] для сессии текущей задачи.
pub fn push_stdin_bytes(bytes: &[u8]) {
    push_stdin_bytes_for(crate::drivers::session::current(), bytes);
}

/// Сколько байт ждёт в очереди stdin сессии (для тестов/poll).
pub(crate) fn stdin_pending_len_for(session: usize) -> usize {
    STDIN_PENDING[pending_slot(session)].lock().len()
}

/// Забрать до `max` байт из очереди stdin сессии (общий путь чтения и
/// in-QEMU-проверок: очередь обязана быть per-session).
pub(crate) fn take_stdin_pending_for(session: usize, max: usize) -> alloc::vec::Vec<u8> {
    let mut q = STDIN_PENDING[pending_slot(session)].lock();
    let n = core::cmp::min(max, q.len());
    q.drain(..n).collect()
}

// Libuv переводит сырой tty в O_NONBLOCK и мультиплексирует его через epoll;
static STDIN_NONBLOCK: [core::sync::atomic::AtomicBool;
    crate::drivers::session_route::MAX_SESSIONS] = [const { core::sync::atomic::AtomicBool::new(false) };
    crate::drivers::session_route::MAX_SESSIONS];

// Отпускание клавиши и префикс E0 ещё не дают байт. poll/epoll и read
// делят один декодер и одно отложенное событие на консольную сессию.
type RawKeys = (
    Option<crate::shell::keys::Decoder>,
    Option<crate::shell::keys::KeyEvent>,
);
static RAW_KEYS: [crate::sync::spinlock::Spinlock<RawKeys>;
    crate::drivers::session_route::MAX_SESSIONS] =
    [const { crate::sync::spinlock::Spinlock::new((None, None)) };
        crate::drivers::session_route::MAX_SESSIONS];

fn raw_key(session: usize, take: bool) -> Option<crate::shell::keys::KeyEvent> {
    use crate::drivers::vt_text::Event;
    use crate::shell::keys::{Decoder, KeyEvent};
    let mut state = RAW_KEYS[pending_slot(session)].lock();
    while state.1.is_none() {
        let event = crate::drivers::vtinput::take_input_event_for(session)
            .or_else(|| crate::drivers::ps2_kbd::take_scancode_for(session).map(Event::Scancode))?;
        state.1 = match event {
            Event::Text(ch) => Some(KeyEvent::Char(ch)),
            Event::Scancode(sc) => state.0.get_or_insert_with(Decoder::new).feed(sc),
        };
    }
    if take {
        state.1.take()
    } else {
        state.1
    }
}

pub(super) fn stdin_ready(raw: bool) -> bool {
    let session = crate::drivers::session::current();
    if !raw {
        return stdin_input_available_for(session);
    }
    stdin_pending_len_for(session) > 0
        || crate::drivers::vt::has_input_responses()
        || crate::drivers::vt::mouse_ready(session)
        || raw_key(session, false).is_some()
}

/// Очереди канонического ввода (декодируются построчно).
pub(crate) fn stdin_input_available_for(session: usize) -> bool {
    !STDIN_PENDING[pending_slot(session)].lock().is_empty()
        || crate::drivers::vt::has_input_responses()
        || crate::drivers::vtinput::has_input_for(session)
        || crate::drivers::ps2_kbd::has_scancode_for(session)
}

/// [`stdin_input_available_for`] для сессии текущей задачи.
pub(crate) fn stdin_input_available() -> bool {
    stdin_ready(compat::with_current_compat(|cs| cs.raw_mode).unwrap_or(false))
}

// Телеметрия чёрного экрана. Считает байты через три сегмента конвейера
static DIAG_CONSOLE_BYTES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static DIAG_SOCK_R: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static DIAG_SOCK_W: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static DIAG_STDIN_EAGAIN: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

fn diag_count(ctr: &core::sync::atomic::AtomicU64, label: &str, n: u64, step: u64) {
    let old = ctr.fetch_add(n, core::sync::atomic::Ordering::Relaxed);
    let new = old + n;
    if old == 0 || old / step != new / step {}
}
/// Жёсткий предел, чтобы патологический paste не растил cooked-строку безгранично.
const STDIN_LINE_MAX: usize = 4096;

/// Блокирующее построчное чтение stdin с PS/2-клавиатуры.

// В raw-режиме (ICANON снят) немедленно вернуть один байт;
fn read_stdin_raw(buf: u64, count: u64) -> Result<u64, Errno> {
    use crate::shell::keys::KeyEvent;
    if count == 0 {
        return Ok(0);
    }
    // stdin — терминал ЭТОЙ консольной сессии: очередь и кольцо ввода у окна
    let session = crate::drivers::session::current();
    // Поставить в очередь накопившиеся ответы на VT-запросы (DA1/DSR/DECRQM/OSC),
    {
        let resp = crate::drivers::vt::take_input_responses();
        if !resp.is_empty() {
            STDIN_PENDING[pending_slot(session)]
                .lock()
                .extend_from_slice(&resp);
        }
    }
    // Сначала вычерпать накопившиеся байты (raw-режим тоже может их оставлять).
    // его через подпирание/аллокацию кадров нельзя (инвариант 3 AGENTS.md).
    let head = {
        let mut pending = STDIN_PENDING[pending_slot(session)].lock();
        if pending.is_empty() {
            None
        } else {
            let n = core::cmp::min(count as usize, pending.len());
            Some(pending.drain(..n).collect::<alloc::vec::Vec<u8>>())
        }
    };
    if let Some(head) = head {
        let n = head.len() as u64;
        publish_read(buf, &head)?;
        return Ok(n);
    }
    loop {
        // Очередь могла пополниться, пока задача ждала: `/dev/vtinput1` кладёт
        {
            let head = {
                let mut pending = STDIN_PENDING[pending_slot(session)].lock();
                if pending.is_empty() {
                    None
                } else {
                    let n = core::cmp::min(count as usize, pending.len());
                    Some(pending.drain(..n).collect::<alloc::vec::Vec<u8>>())
                }
            };
            if let Some(head) = head {
                let n = head.len() as u64;
                publish_read(buf, &head)?;
                return Ok(n);
            }
        }
        // Отчёты мыши получает только raw-читатель. Хвост короткого чтения
        // остаётся в очереди сессии, в том числе при O_NONBLOCK.
        let mut mouse = [0u8; 128];
        let limit = mouse.len().min(count as usize);
        let n = crate::drivers::vt::read_mouse(session, &mut mouse[..limit]);
        if n != 0 {
            publish_read(buf, &mouse[..n])?;
            return Ok(n as u64);
        }
        let ev = match raw_key(session, true) {
            Some(key) => key,
            None => {
                // Доставимый сигнал (pending ∧ ¬blocked) превращает блокирующее
                if super::signal::has_deliverable_current() {
                    return Err(Errno::EINTR);
                }
                // Соблюдать O_NONBLOCK: блокировка здесь останавливала TUI-цикл
                if STDIN_NONBLOCK[pending_slot(session)].load(core::sync::atomic::Ordering::Relaxed)
                {
                    if !DIAG_STDIN_EAGAIN.swap(true, core::sync::atomic::Ordering::Relaxed) {}
                    return Err(Errno::EAGAIN);
                }
                crate::task::scheduler::yield_current();
                continue;
            }
        };
        // Кодировать KeyEvent в байты (ANSI-последовательности для спецклавиш)
        let bytes: alloc::vec::Vec<u8> = match ev {
            KeyEvent::Char(c) => {
                let mut tmp = [0u8; 4];
                alloc::vec::Vec::from(c.encode_utf8(&mut tmp).as_bytes())
            }
            KeyEvent::Enter => alloc::vec![b'\r'],
            KeyEvent::Backspace => alloc::vec![0x7F], // DEL
            KeyEvent::Escape => alloc::vec![0x1B],
            KeyEvent::Tab => alloc::vec![b'\t'],
            KeyEvent::Up => alloc::vec![0x1B, b'[', b'A'],
            KeyEvent::Down => alloc::vec![0x1B, b'[', b'B'],
            KeyEvent::Right => alloc::vec![0x1B, b'[', b'C'],
            KeyEvent::Left => alloc::vec![0x1B, b'[', b'D'],
            KeyEvent::Home => alloc::vec![0x1B, b'[', b'H'],
            KeyEvent::End => alloc::vec![0x1B, b'[', b'F'],
            KeyEvent::PageUp => alloc::vec![0x1B, b'[', b'5', b'~'],
            KeyEvent::PageDown => alloc::vec![0x1B, b'[', b'6', b'~'],
            KeyEvent::Delete => alloc::vec![0x1B, b'[', b'3', b'~'],
            KeyEvent::Ctrl(c) => alloc::vec![(c as u8) & 0x1F],
        };
        if bytes.is_empty() {
            continue;
        }
        // Настоящий tty продолжает эхо и в raw-режиме, пока не снят ECHO.
        if crate::task::compat::with_current_compat(|cs| cs.echo).unwrap_or(false) {
            match bytes[0] {
                b'\r' | b'\n' => console_write(b"\r\n"),
                0x7F | 0x08 => console_write(b"\x08 \x08"),
                b if b >= 0x20 => console_write(&bytes),
                _ => {}
            }
        }
        let n = core::cmp::min(count as usize, bytes.len());
        publish_read(buf, &bytes[..n])?;
        if n < bytes.len() {
            STDIN_PENDING[pending_slot(session)]
                .lock()
                .extend_from_slice(&bytes[n..]);
        }
        return Ok(n as u64);
    }
}

fn read_stdin_line(buf: u64, count: u64) -> Result<u64, Errno> {
    use crate::shell::keys::{Decoder, KeyEvent};
    if count == 0 {
        return Ok(0);
    }
    let session = crate::drivers::session::current();
    // `publish_read` подпирает страницы приёмника demand paging'ом и берёт
    // его через подпирание/аллокацию кадров нельзя (инвариант 3 AGENTS.md).
    let head = {
        let mut pending = STDIN_PENDING[pending_slot(session)].lock();
        if pending.is_empty() {
            None
        } else {
            let n = core::cmp::min(count as usize, pending.len());
            Some(pending.drain(..n).collect::<alloc::vec::Vec<u8>>())
        }
    };
    if let Some(head) = head {
        let n = head.len() as u64;
        publish_read(buf, &head)?;
        return Ok(n);
    }
    let mut decoder = Decoder::new();
    let mut line: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    loop {
        // Ввод окна приходит в очередь сессии, а не в физическое кольцо: без
        {
            let head = {
                let mut pending = STDIN_PENDING[pending_slot(session)].lock();
                if pending.is_empty() {
                    None
                } else {
                    let n = core::cmp::min(count as usize, pending.len());
                    Some(pending.drain(..n).collect::<alloc::vec::Vec<u8>>())
                }
            };
            if let Some(head) = head {
                let n = head.len() as u64;
                publish_read(buf, &head)?;
                return Ok(n);
            }
        }
        let ev = match crate::drivers::vtinput::take_input_event_for(session) {
            Some(crate::drivers::vt_text::Event::Text(ch)) => Some(KeyEvent::Char(ch)),
            Some(crate::drivers::vt_text::Event::Scancode(scancode)) => decoder.feed(scancode),
            None => match crate::drivers::ps2_kbd::take_scancode() {
                Some(scancode) => decoder.feed(scancode),
                None => {
                    // Доставимый сигнал → -EINTR (см. read_stdin_raw).
                    if super::signal::has_deliverable_current() {
                        return Err(Errno::EINTR);
                    }
                    // Нет готового сканкода: дать другим задачам (и IRQ, питающему
                    crate::task::scheduler::yield_current();
                    continue;
                }
            },
        };
        let ev = match ev {
            Some(ev) => ev,
            None => continue,
        };
        match ev {
            KeyEvent::Enter | KeyEvent::Char('\n') => {
                console_write(b"\n");
                if line.len() < STDIN_LINE_MAX {
                    line.push(b'\n');
                }
                break;
            }
            KeyEvent::Tab | KeyEvent::Char('\t') => {
                for _ in 0..4 {
                    if line.len() < STDIN_LINE_MAX {
                        console_write(b" ");
                        line.push(b' ');
                    }
                }
            }
            KeyEvent::Char(c) => {
                let mut utf8 = [0u8; 4];
                let s = c.encode_utf8(&mut utf8);
                if line.len() + s.len() <= STDIN_LINE_MAX {
                    console_write(s.as_bytes());
                    line.extend_from_slice(s.as_bytes());
                }
            }
            KeyEvent::Backspace => {
                if !line.is_empty() {
                    // Erase one scalar, keeping the UTF-8 line valid.
                    while line.pop().is_some_and(|byte| byte & 0xC0 == 0x80) {}
                    console_write(b"\x08 \x08");
                }
            }
            KeyEvent::Ctrl('d') => {
                if line.is_empty() {
                    return Ok(0); // EOF
                }
            }
            _ => {}
        }
        if line.len() >= STDIN_LINE_MAX {
            break; // патологическая длина строки: отдать то, что есть
        }
    }
    let n = core::cmp::min(count as usize, line.len());
    copy_out_checked(buf, &line[..n])?;
    if n < line.len() {
        // Сохранить хвост: readline просит по одному байту за read(2).
        STDIN_PENDING[pending_slot(session)]
            .lock()
            .extend_from_slice(&line[n..]);
    }
    Ok(n as u64)
}

/// `access` (21): успех (0), когда путь существует в дереве VFS/ext2, иначе
pub fn sys_access(path: u64, mode: u64) -> Result<u64, Errno> {
    let p = read_user_cstr(path)?;
    let abs = resolve_path(&p);
    if mode & !0o7 != 0 {
        return Err(Errno::EINVAL);
    }
    // POSIX: access(2) проверяет REAL id (а не effective); обход для root всё
    let creds = current_creds();
    // REAL-проекция, но с сохранением дополнительных групп: `setgroups(2)`
    // меняет общий набор, поэтому `access(2)` обязан видеть group-класс так же,
    let real = creds.with_real_ids();
    // `access(2)` разыменовывает симлинки (висячая ссылка — ENOENT).
    let node = walk_as(&abs, true, real)?;
    let owner = node.owner();
    let file_mode = node.mode();
    let wanted = [
        (0o4, Access::Read),
        (0o2, Access::Write),
        (0o1, Access::Execute),
    ];
    for (bit, access) in wanted {
        if mode & bit != 0 && !real.may(file_mode, owner, access) {
            return Err(Errno::EACCES);
        }
    }
    Ok(0)
}

/// `memfd_create` (319): анонимный дескриптор файла в RAM.
pub fn sys_memfd_create(name: u64, flags: u64) -> Result<u64, Errno> {
    const MFD_CLOEXEC: u64 = 0x0001;
    const MFD_ALLOW_SEALING: u64 = 0x0002;
    if flags & !(MFD_CLOEXEC | MFD_ALLOW_SEALING) != 0 {
        return Err(Errno::EINVAL);
    }
    let requested = read_user_cstr(name)?;
    let node = Arc::new(MemFd::new(&alloc::format!("memfd:{requested}"))) as Arc<dyn VfsNode>;
    let obj = OpenObject::File {
        node,
        path: alloc::format!("/memfd:{requested}"),
        offset: 0,
    };
    let fd = compat::with_current_compat(|cs| {
        let fd = cs
            .fds
            .lock()
            .alloc_with_flags(obj, crate::task::fd::O_RDWR)?;
        if flags & MFD_CLOEXEC != 0 {
            cs.fds.lock().set_cloexec(fd, true);
        }
        Ok::<u64, Errno>(fd as u64)
    })
    .ok_or(Errno::EBADF)??;
    Ok(fd)
}

/// Общая часть rename/renameat/renameat2.
fn rename_paths(old: &str, new: &str, flags: u64) -> Result<u64, Errno> {
    const RENAME_NOREPLACE: u64 = 1;
    if flags & !RENAME_NOREPLACE != 0 {
        return Err(Errno::EINVAL);
    }
    let oldabs_s = resolve_path(old);
    let newabs_s = resolve_path(new);
    let oldabs = oldabs_s.trim_end_matches('/');
    let newabs = newabs_s.trim_end_matches('/');
    if oldabs.is_empty() || newabs.is_empty() {
        return Err(Errno::EINVAL);
    }
    if oldabs == newabs {
        return Ok(0);
    }
    // Источник разрешается обходчиком с проверкой креденшелов, причём конечный
    // компонент НЕ разыменовывается (rename действует на саму ссылку): обход
    let node = walk(oldabs, false)?;
    // Между ФС Linux возвращает EXDEV. В частности, mv сам копирует из
    // ramfs на ext2 порциями и только затем удаляет исходный файл.
    let mounts = vfs::mount_snapshot();
    if vfs::mount_id_for_path(&mounts, oldabs) != vfs::mount_id_for_path(&mounts, newabs) {
        return Err(Errno::EXDEV);
    }
    if node.is_directory() {
        crate::warn!(
            "[linux] rename: directory rename not supported: {} -> {}",
            oldabs,
            newabs
        );
        return Err(Errno::EACCES);
    }
    if flags & RENAME_NOREPLACE != 0 && walk(newabs, false).is_ok() {
        return Err(Errno::EEXIST);
    }
    // Разрешить и авторизовать ОБА родительских каталога до любого побочного
    // эффекта: rename, отклонённый на стороне источника, не должен успеть
    let (nparent, nname) = match newabs.rfind('/') {
        Some(0) => ("/", &newabs[1..]),
        Some(i) => (&newabs[..i], &newabs[i + 1..]),
        None => return Err(Errno::ENOENT),
    };
    if nname.is_empty() {
        return Err(Errno::EINVAL);
    }
    let (oparent, oname) = match oldabs.rfind('/') {
        Some(0) => ("/", &oldabs[1..]),
        Some(i) => (&oldabs[..i], &oldabs[i + 1..]),
        None => return Err(Errno::ENOENT),
    };
    if oname.is_empty() {
        return Err(Errno::EINVAL);
    }
    // Родители приёмника разыменовывают ссылки (rename в каталог-симлинк
    // должен попасть в его цель); *источник* намеренно остаётся
    let ndir = walk(nparent, true)?;
    // Sticky: заменяемая запись приёмника тоже защищена — чужой файл нельзя
    let target_owner = walk(newabs, false).ok().map(|n| n.owner());
    check_dir_mutation_of(&ndir, target_owner)?;
    let odir = walk(oparent, true)?;
    // Источник: `node` уже разрешён выше (конечный компонент не разыменован),
    // его владелец — тот, кого защищает sticky-бит исходного каталога.
    check_dir_mutation_of(&odir, Some(node.owner()))?;
    // Прочитать весь исходный файл.
    const RENAME_COPY_MAX: u64 = 64 * 1024 * 1024;
    let size = node.size();
    if size > RENAME_COPY_MAX {
        crate::warn!(
            "[linux] rename: source too large to copy ({} bytes): {} -> {}",
            size,
            oldabs,
            newabs
        );
        return Err(Errno::ENOMEM);
    }
    let size = size as usize;
    let mut data = ::alloc::vec::Vec::new();
    // `try_reserve` отказывает вместо abort, когда аллокатор не может
    data.try_reserve_exact(size).map_err(|_| Errno::ENOMEM)?;
    data.resize(size, 0u8);
    let mut off = 0usize;
    while off < size {
        let n = node
            .read(off as u64, &mut data[off..])
            .map_err(|_| Errno::EIO)?;
        if n == 0 {
            break;
        }
        off += n;
    }
    data.truncate(off);
    // Создать/заменить приёмник и записать содержимое.
    let target_exists = match ndir.lookup(nname) {
        Ok(_) => true,
        Err(crate::vfs::VfsError::NotFound) => false,
        Err(_) => return Err(Errno::EIO),
    };
    if target_exists {
        ndir.remove(nname).map_err(|e| {
            crate::warn!("[linux] rename: replace target failed: {:?} {}", e, newabs);
            Errno::EIO
        })?;
    }
    let target = ndir.create_file(nname).map_err(|e| {
        crate::warn!("[linux] rename: create target failed: {:?} {}", e, newabs);
        Errno::EIO
    })?;
    let mut woff = 0usize;
    while woff < data.len() {
        let n = target.write(woff as u64, &data[woff..]).map_err(|e| {
            crate::warn!("[linux] rename: write target failed: {:?} {}", e, newabs);
            Errno::EIO
        })?;
        if n == 0 {
            return Err(Errno::EIO);
        }
        woff += n;
    }
    // Удалить источник (оба родителя авторизованы до любой мутации).
    odir.remove(oname).map_err(|e| {
        crate::warn!("[linux] rename: unlink source failed: {:?} {}", e, oldabs);
        Errno::EIO
    })?;
    Ok(0)
}

pub fn sys_rename(oldpath: u64, newpath: u64) -> Result<u64, Errno> {
    let o = read_user_cstr(oldpath)?;
    let n = read_user_cstr(newpath)?;
    rename_paths(&o, &n, 0)
}

/// `renameat` (264): обе стороны разрешаются относительно своих dirfd.
pub fn sys_renameat(
    olddirfd: u64,
    oldpath: u64,
    newdirfd: u64,
    newpath: u64,
) -> Result<u64, Errno> {
    sys_renameat2(olddirfd, oldpath, newdirfd, newpath, 0)
}

/// `renameat2` (316): как renameat; учитывается только RENAME_NOREPLACE.
pub fn sys_renameat2(
    olddirfd: u64,
    oldpath: u64,
    newdirfd: u64,
    newpath: u64,
    flags: u64,
) -> Result<u64, Errno> {
    let o = at_path(olddirfd, oldpath)?;
    let n = at_path(newdirfd, newpath)?;
    rename_paths(&o, &n, flags)
}

pub fn sys_mkdir(path: u64, mode: u64) -> Result<u64, Errno> {
    sys_mkdirat(AT_FDCWD, path, mode)
}

/// `unlink` (87): удалить файл, не являющийся каталогом (git удаляет свои
/// `*.lock` вокруг каждой записи конфига). Каталоги отклоняются с `EISDIR`, как
pub fn sys_unlink(path: u64) -> Result<u64, Errno> {
    sys_unlinkat(AT_FDCWD, path, 0)
}

/// `rmdir` (84): удалить пустой каталог. Не-каталоги отклоняются с `ENOTDIR`;
pub fn sys_rmdir(path: u64) -> Result<u64, Errno> {
    sys_unlinkat(AT_FDCWD, path, AT_REMOVEDIR)
}

/// `chmod` (90): сменить биты прав файла.
/// Кто может: только root или владелец файла (`EPERM`). Биты пишутся в inode
pub fn sys_chmod(path: u64, mode: u64) -> Result<u64, Errno> {
    let p = read_user_cstr(path)?;
    let abs = resolve_path(&p);
    // `chmod(2)` разыменовывает симлинки: биты принадлежат inode цели.
    let node = walk(&abs, true)?;
    check_chmod_allowed(&node)?;
    apply_node_mode(&node, (mode & 0o7777) as u32)?;
    Ok(0)
}

/// `fchmod` (91): `chmod` на открытом дескрипторе.
/// Дескриптор резолвится под локом реестра (с клонированием узла или пути
pub fn sys_fchmod(fd: u64, mode: u64) -> Result<u64, Errno> {
    let node = fd_node(fd)?;
    check_chmod_allowed(&node)?;
    apply_node_mode(&node, (mode & 0o7777) as u32)?;
    Ok(0)
}

/// `fchmodat` (268): три аргумента, конечную ссылку разыменовываем как `chmod`.
pub fn sys_fchmodat(dirfd: u64, path: u64, mode: u64) -> Result<u64, Errno> {
    let p = at_path(dirfd, path)?;
    let abs = resolve_path(&p);
    let node = walk(&abs, true)?;
    check_chmod_allowed(&node)?;
    apply_node_mode(&node, (mode & 0o7777) as u32)?;
    Ok(0)
}

/// `faccessat` (269) передаёт 0; `faccessat2` (439) передаёт flags из r10.
pub fn sys_faccessat(dirfd: u64, path: u64, mode: u64, flags: u64) -> Result<u64, Errno> {
    if flags & !(AT_EACCESS | AT_SYMLINK_NOFOLLOW) != 0 || mode & !0o7 != 0 {
        return Err(Errno::EINVAL);
    }
    let p = at_path(dirfd, path)?;
    let abs = resolve_path(&p);
    let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
    let creds = current_creds();
    let check = if flags & AT_EACCESS != 0 {
        creds
    } else {
        // REAL-проекция с сохранением дополнительных групп (см. `sys_access`).
        creds.with_real_ids()
    };
    let node = walk_as(&abs, follow, check)?;
    let owner = node.owner();
    let file_mode = node.mode();
    for (bit, access) in [
        (0o4, Access::Read),
        (0o2, Access::Write),
        (0o1, Access::Execute),
    ] {
        if mode & bit != 0 && !check.may(file_mode, owner, access) {
            return Err(Errno::EACCES);
        }
    }
    Ok(0)
}

/// `mkdirat` (258): `mkdir` с базой AT_FDCWD/dirfd.
pub fn sys_mkdirat(dirfd: u64, path: u64, mode: u64) -> Result<u64, Errno> {
    let p = read_user_cstr(path)?;
    let (dir, name, _) = at_parent(dirfd, &p)?;
    check_dir_mutation(&dir)?;
    if dir.lookup(&name).is_ok() {
        return Err(Errno::EEXIST);
    }
    let created = dir.create_dir(&name).map_err(mutation_errno)?;
    stamp_creation_owner(&created);
    apply_node_mode(&created, (mode as u32 & 0o7777) & !current_umask())?;
    Ok(0)
}

/// `unlinkat` (263): удалить файл или каталог (rmdir) с `AT_REMOVEDIR`.
pub fn sys_unlinkat(dirfd: u64, path: u64, flags: u64) -> Result<u64, Errno> {
    if flags & !AT_REMOVEDIR != 0 {
        return Err(Errno::EINVAL);
    }
    let p = read_user_cstr(path)?;
    let (dir, name, _) = at_parent(dirfd, &p)?;
    let node = dir.lookup(&name).map_err(mutation_errno)?;
    if node.is_directory() != (flags & AT_REMOVEDIR != 0) {
        return Err(if node.is_directory() {
            Errno::EISDIR
        } else {
            Errno::ENOTDIR
        });
    }
    check_dir_mutation_of(&dir, Some(node.owner()))?;
    dir.remove(&name).map_err(|e| match e {
        vfs::VfsError::AlreadyExists if flags & AT_REMOVEDIR != 0 => Errno::ENOTEMPTY,
        other => mutation_errno(other),
    })?;
    Ok(0)
}

/// Create a symbolic link; target is never resolved by this operation.
pub fn sys_symlink(target: u64, path: u64) -> Result<u64, Errno> {
    sys_symlinkat(target, AT_FDCWD, path)
}
pub fn sys_symlinkat(target: u64, dirfd: u64, path: u64) -> Result<u64, Errno> {
    let target = read_user_cstr(target)?;
    if target.is_empty() {
        return Err(Errno::ENOENT);
    }
    let p = read_user_cstr(path)?;
    let (dir, name, _) = at_parent(dirfd, &p)?;
    check_dir_mutation(&dir)?;
    if dir.lookup(&name).is_ok() {
        return Err(Errno::EEXIST);
    }
    let node = dir
        .create_symlink(&name, target.as_bytes())
        .map_err(mutation_errno)?;
    stamp_creation_owner(&node);
    Ok(0)
}
pub fn sys_link(old: u64, new: u64) -> Result<u64, Errno> {
    sys_linkat(AT_FDCWD, old, AT_FDCWD, new, 0)
}
pub fn sys_linkat(oldfd: u64, old: u64, newfd: u64, new: u64, flags: u64) -> Result<u64, Errno> {
    const AT_SYMLINK_FOLLOW: u64 = 0x400;
    if flags & !AT_SYMLINK_FOLLOW != 0 {
        return Err(Errno::EINVAL);
    }
    let old = read_user_cstr(old)?;
    let new = read_user_cstr(new)?;
    let (source_dir, source_name, source_path) = at_parent(oldfd, &old)?;
    let mut source = source_dir.lookup(&source_name).map_err(mutation_errno)?;
    if flags & AT_SYMLINK_FOLLOW != 0 && source.is_symlink() {
        source = walk(&source_path, true)?;
    }
    if source.is_directory() {
        return Err(Errno::EPERM);
    }
    // Protected-hardlink policy: prevent a non-owner from linking privileged
    // files into a directory they control.
    let creds = current_creds();
    if !creds.is_root() && creds.euid != source.owner().0 {
        return Err(Errno::EPERM);
    }
    let (dir, name, _) = at_parent(newfd, &new)?;
    check_dir_mutation(&dir)?;
    if dir.fs_identity() == 0 || dir.fs_identity() != source.fs_identity() {
        return Err(Errno::EXDEV);
    }
    if dir.lookup(&name).is_ok() {
        return Err(Errno::EEXIST);
    }
    dir.link(&name, &source).map_err(mutation_errno)?;
    Ok(0)
}

/// `fchownat` (260): `chown` относительно AT_FDCWD/dirfd с учётом
pub fn sys_fchownat(dirfd: u64, path: u64, uid: u64, gid: u64, flags: u64) -> Result<u64, Errno> {
    if flags & !AT_SYMLINK_NOFOLLOW != 0 {
        return Err(Errno::EINVAL);
    }
    let p = at_path(dirfd, path)?;
    let abs = resolve_path(&p);
    let node = walk(&abs, flags & AT_SYMLINK_NOFOLLOW == 0)?;
    check_chown_allowed()?;
    apply_node_owner(&node, uid, gid)?;
    Ok(0)
}

/// `chown` (92): сменить владельца файла. Только root (`EPERM`); аргумент
/// `(uid_t)-1` оставляет текущий id. Только inode ext2 умеют хранить владельца,
pub fn sys_chown(path: u64, uid: u64, gid: u64) -> Result<u64, Errno> {
    let p = read_user_cstr(path)?;
    let abs = resolve_path(&p);
    // `chown(2)` разыменовывает симлинки: владелец принадлежит inode цели.
    let node = walk(&abs, true)?;
    check_chown_allowed()?;
    apply_node_owner(&node, uid, gid)?;
    Ok(0)
}

/// `fchown` (93): `chown` на открытом дескрипторе (только root).
pub fn sys_fchown(fd: u64, uid: u64, gid: u64) -> Result<u64, Errno> {
    let node = fd_node(fd)?;
    check_chown_allowed()?;
    apply_node_owner(&node, uid, gid)?;
    Ok(0)
}

/// Retain the open file/directory node for metadata operations without resolving
/// its original path again after releasing the compat registry lock.
fn fd_node(fd: u64) -> Result<Arc<dyn VfsNode>, Errno> {
    enum Found {
        File(Arc<dyn VfsNode>),
        Other,
        Absent,
    }
    let found = compat::with_current_compat(|cs| match cs.fds.lock().get(fd as u32) {
        None => Found::Absent,
        Some(OpenObject::File { node, .. } | OpenObject::Dir { node, .. }) => {
            Found::File(Arc::clone(node))
        }
        Some(_) => Found::Other,
    });
    match found {
        Some(Found::File(node)) => Ok(node),
        Some(Found::Other) => Err(Errno::EINVAL),
        Some(Found::Absent) | None => Err(Errno::EBADF),
    }
}

/// Снимок узла, который действительно открыт, даже после смены имени каталога.
fn open_vfs_node(fd: u64) -> Result<Arc<dyn VfsNode>, Errno> {
    compat::with_current_compat(|cs| match cs.fds.lock().get(fd as u32) {
        Some(OpenObject::File { node, .. } | OpenObject::Dir { node, .. }) => Ok(Arc::clone(node)),
        Some(_) => Err(Errno::EINVAL),
        None => Err(Errno::EBADF),
    })
    .ok_or(Errno::EBADF)?
}

// AT_FDCWD остаётся упомянутым, чтобы намерение (работа с dir-fd) было
const _: u64 = AT_FDCWD;

// ───────────────────── каталог / путь / fd (совместимость с Linux-бинами) ─────────────────────

/// `getdents64` (217): каталог — снимок на момент `open`. glibc передаёт
/// ленивый буфер readdir; подпираем только полные записи, вошедшие в ответ.
/// На одном CPU маска IF сохраняет fd/курсор между снимком и коммитом, пока
/// `publish_read` работает без COMPAT_STATES (его берёт обработчик #PF).
pub fn sys_getdents64(fd: u64, buf: u64, count: u64) -> Result<u64, Errno> {
    // Linux разрешает короткий ответ. Ограничиваем размер копии и время с IF=0.
    let limit = count.min(64 * 1024) as usize;
    crate::arch::cpu::without_interrupts(|| {
        let (out, next) = compat::with_current_compat(|cs| {
            let fds = cs.fds.lock();
            let OpenObject::Dir {
                children, index, ..
            } = fds.get(fd as u32).ok_or(Errno::EBADF)?
            else {
                return Err(Errno::ENOTDIR);
            };
            let mut out = Vec::new();
            let mut next = *index;
            while let Some(child) = children.get(next) {
                let name = child.name().as_bytes();
                let reclen = dirent_reclen(name.len());
                if out.len() + reclen > limit {
                    if out.is_empty() {
                        return Err(Errno::EINVAL);
                    }
                    break;
                }
                out.try_reserve(reclen).map_err(|_| Errno::ENOMEM)?;
                let d_type = d_type_for(child.is_directory(), child.is_symlink());
                next += 1;
                out.extend_from_slice(&encode_dirent64(node_ino(child), next as i64, d_type, name));
            }
            Ok((out, next))
        })
        .ok_or(Errno::EBADF)??;
        if out.is_empty() {
            return Ok(0);
        }
        publish_read(buf, &out)?;
        compat::with_current_compat(|cs| {
            let mut fds = cs.fds.lock();
            let Some(OpenObject::Dir { index, .. }) = fds.get_mut(fd as u32) else {
                return Err(Errno::EBADF);
            };
            *index = next;
            Ok(out.len() as u64)
        })
        .ok_or(Errno::EBADF)?
    })
}

/// `getcwd` (79): записать текущий рабочий каталог процесса (с NUL на конце)
pub fn sys_getcwd(buf: u64, size: u64) -> Result<u64, Errno> {
    let cwd = current_cwd();
    let bytes = cwd.as_bytes();
    let need = bytes.len() + 1; // включить NUL-терминатор
    if size < need as u64 {
        return Err(Errno::ERANGE);
    }
    check_user_ptr_writable(buf, need as u64)?;
    // Скопировать путь, затем NUL-терминатор.
    copy_out(buf, bytes)?;
    // SAFETY: байт по buf+bytes.len() лежит внутри проверенного диапазона `need`.
    unsafe {
        *((buf + bytes.len() as u64) as *mut u8) = 0;
    }
    Ok(need as u64)
}

/// `chdir` (80): разрешить `path` (относительно cwd, если относительный),
pub fn sys_chdir(path: u64) -> Result<u64, Errno> {
    let p = read_user_cstr(path)?;
    let abs = resolve_path(&p);
    // `chdir(2)` разыменовывает симлинки (`cd` в ссылку на каталог работает).
    let node = walk(&abs, true)?;
    if !node.is_directory() {
        return Err(Errno::ENOTDIR);
    }
    // Обход проверяет право поиска на родителях; `chdir(2)` дополнительно
    check_node_access(&node, Access::Execute)?;
    compat::with_current_compat(|cs| cs.cwd = abs).ok_or(Errno::EBADF)?;
    Ok(0)
}

/// `fchdir` (81): сделать cwd процесса путь, под которым открыли дескриптор
pub fn sys_fchdir(fd: u64) -> Result<u64, Errno> {
    let resolved = compat::with_current_compat(|cs| match cs.fds.lock().get(fd as u32) {
        None => Err(Errno::EBADF),
        Some(OpenObject::Dir { path, .. }) => {
            let p = path.clone();
            cs.cwd = p;
            Ok(())
        }
        Some(_) => Err(Errno::ENOTDIR),
    });
    match resolved {
        None => Err(Errno::EBADF),
        Some(Err(e)) => Err(e),
        Some(Ok(())) => Ok(0),
    }
}

/// `dup` (32): продублировать `oldfd` в наименьший свободный дескриптор и
pub fn sys_dup(oldfd: u64) -> Result<u64, Errno> {
    let r = compat::with_current_compat(|cs| cs.fds.lock().dup(oldfd as u32))
        .unwrap_or(Err(Errno::EBADF))
        .map(|fd| fd as u64);
    // Nvim делает dup() своего stdio, прежде чем спрятать его за stderr;
    let _ = &r;
    r
}

/// Верхняя граница номеров дескрипторов (soft-лимит RLIMIT_NOFILE в Linux).
/// `dup2`/`dup3` обязаны отвергать `newfd` на этой границе и выше, а не растить
pub const NOFILE_MAX: u64 = 1024;
// Запасной предел уровня таблицы (`FdSlots::try_alloc`) и эта граница слоя
const _: () = assert!(NOFILE_MAX as usize == crate::task::fd_alloc::FD_TABLE_LIMIT);

/// `dup2` (33): продублировать `oldfd` в явный дескриптор `newfd`, сначала
pub fn sys_dup2(oldfd: u64, newfd: u64) -> Result<u64, Errno> {
    if newfd >= NOFILE_MAX {
        return Err(Errno::EBADF);
    }
    // Перепайка stdio при spawn — именно там потеря RPC-канала nvim была бы

    compat::with_current_compat(|cs| {
        // `oldfd` должен быть валиден в любом случае.
        if cs.fds.lock().get(oldfd as u32).is_none() {
            return Err(Errno::EBADF);
        }
        if oldfd == newfd {
            return Ok(newfd);
        }
        cs.fds
            .lock()
            .dup_to(oldfd as u32, newfd as u32)
            .map(|fd| fd as u64)
    })
    .unwrap_or(Err(Errno::EBADF))
}

/// `dup3` (292): как `dup2`, но `oldfd == newfd` — ошибка (`EINVAL`), а
pub fn sys_dup3(oldfd: u64, newfd: u64, flags: u64) -> Result<u64, Errno> {
    if newfd >= NOFILE_MAX {
        return Err(Errno::EBADF);
    }
    if oldfd == newfd {
        return Err(Errno::EINVAL);
    }
    if flags & !O_CLOEXEC != 0 {
        return Err(Errno::EINVAL);
    }
    compat::with_current_compat(|cs| {
        let fd = cs.fds.lock().dup_to(oldfd as u32, newfd as u32)?;
        // Единственный флаг dup3 — пометить новый дескриптор close-on-exec.
        if flags & O_CLOEXEC != 0 {
            cs.fds.lock().set_cloexec(fd, true);
        }
        Ok(fd as u64)
    })
    .unwrap_or(Err(Errno::EBADF))
}

// Команды fcntl.
const F_DUPFD: u64 = 0;
const F_GETFD: u64 = 1;
const F_SETFD: u64 = 2;
const F_GETFL: u64 = 3;
const F_SETFL: u64 = 4;
const F_DUPFD_CLOEXEC: u64 = 1030;

/// `fcntl` (72): подмножество управления дескрипторами.
///     (libuv помечает им свой fork-error pipe, и execve обязан его вычищать).
///     слушателям (libuv читает до EAGAIN, так что это обязано работать);
pub fn sys_fcntl(fd: u64, cmd: u64, arg: u64) -> Result<u64, Errno> {
    use super::record_lock::{F_GETLK, F_SETLK, F_SETLKW};
    const FD_CLOEXEC: u64 = 1;
    match cmd {
        F_GETLK | F_SETLK | F_SETLKW => super::lock_sys::fcntl(fd as u32, cmd, arg),
        F_DUPFD | F_DUPFD_CLOEXEC => {
            // `arg` — выбранный вызывающим минимальный номер дескриптора.
            if arg >= NOFILE_MAX {
                return Err(Errno::EINVAL);
            }
            compat::with_current_compat(|cs| {
                let newfd = cs.fds.lock().dup_min(fd as u32, arg as u32)?;
                cs.fds.lock().set_cloexec(newfd, cmd == F_DUPFD_CLOEXEC);
                Ok(newfd as u64)
            })
            .unwrap_or(Err(Errno::EBADF))
        }
        F_GETFD => compat::with_current_compat(|cs| {
            if cs.fds.lock().get(fd as u32).is_none() {
                return Err(Errno::EBADF);
            }
            Ok(if cs.fds.lock().is_cloexec(fd as u32) {
                FD_CLOEXEC
            } else {
                0
            })
        })
        .unwrap_or(Err(Errno::EBADF)),
        F_SETFD => compat::with_current_compat(|cs| {
            if cs.fds.lock().get(fd as u32).is_none() {
                return Err(Errno::EBADF);
            }
            cs.fds.lock().set_cloexec(fd as u32, arg & FD_CLOEXEC != 0);
            Ok(0)
        })
        .unwrap_or(Err(Errno::EBADF)),
        F_GETFL | F_SETFL => {
            const O_NONBLOCK_FL: u64 = 0x800;
            const O_RDWR_FL: u64 = 2;
            // stdin — терминал текущей консольной сессии (окно ≠ boot-shell).
            let session = crate::drivers::session::current();
            compat::with_current_compat(|cs| {
                let mut fds = cs.fds.lock();
                let obj = fds.get_mut(fd as u32).ok_or(Errno::EBADF)?;
                if cmd == F_GETFL {
                    if matches!(obj, OpenObject::File { .. }) {
                        return fds.open_flags(fd as u32).ok_or(Errno::EBADF);
                    }
                    let nb = match &*obj {
                        OpenObject::PipeRead(e) | OpenObject::PipeWrite(e) => e.nonblocking(),
                        OpenObject::Socket { rx, .. } => rx.nonblocking(),
                        OpenObject::UnixListener(l) => l.inner.lock().nonblocking,
                        OpenObject::InetTcp(t) => {
                            t.nonblocking.load(core::sync::atomic::Ordering::Relaxed)
                        }
                        OpenObject::UnixSocketUnbound { nonblocking } => *nonblocking,
                        OpenObject::Eventfd { .. } => {
                            fds.open_flags(fd as u32).unwrap_or(0) & O_NONBLOCK != 0
                        }
                        // Stdin сообщает своё реальное состояние nonblocking.
                        OpenObject::Stdin => STDIN_NONBLOCK[pending_slot(session)]
                            .load(core::sync::atomic::Ordering::Relaxed),
                        _ => false,
                    };
                    Ok(if nb {
                        O_RDWR_FL | O_NONBLOCK_FL
                    } else {
                        O_RDWR_FL
                    })
                } else {
                    let on = arg & O_NONBLOCK_FL != 0;
                    match obj {
                        OpenObject::PipeRead(e) => *e = e.with_nonblocking(on),
                        OpenObject::PipeWrite(e) => *e = e.with_nonblocking(on),
                        OpenObject::Socket { rx, tx } => {
                            let nrx = rx.with_nonblocking(on);
                            let ntx = tx.with_nonblocking(on);
                            *rx = nrx;
                            *tx = ntx;
                        }
                        OpenObject::UnixListener(l) => l.inner.lock().nonblocking = on,
                        OpenObject::InetTcp(t) => t
                            .nonblocking
                            .store(on, core::sync::atomic::Ordering::Relaxed),
                        OpenObject::UnixSocketUnbound { nonblocking } => *nonblocking = on,
                        // Libuv переключает O_NONBLOCK на сыром tty.
                        OpenObject::Stdin => {
                            STDIN_NONBLOCK[pending_slot(session)]
                                .store(on, core::sync::atomic::Ordering::Relaxed);
                        }
                        _ => {}
                    }
                    fds.set_nonblocking_flag(fd as u32, on);
                    Ok(0)
                }
            })
            .unwrap_or(Err(Errno::EBADF))
        }
        _ => Err(Errno::EINVAL),
    }
}

/// `readlink` (89): скопировать цель символической ссылки по `path` в буфер
/// пользователя (контракт `docs/EXT2-LINKS.md` §4.2).
/// являющегося ссылкой, *и* для `bufsiz == 0` (Linux сначала проверяет размер).
/// `/proc/self/exe` теперь обычный узел-ссылка (контракт `docs/procfs.md` §5.4),
pub fn sys_readlink(path: u64, buf: u64, bufsiz: u64) -> Result<u64, Errno> {
    if bufsiz == 0 {
        return Err(Errno::EINVAL);
    }
    let p = read_user_cstr(path)?;
    let abs = resolve_path(&p);
    let node = walk(&abs, false)?;
    if !node.is_symlink() {
        return Err(Errno::EINVAL);
    }
    let target = node.read_link().ok_or(Errno::ENOENT)?;
    let bytes = target.as_bytes();
    let n = core::cmp::min(bytes.len() as u64, bufsiz);
    check_user_ptr_writable(buf, n)?;
    copy_out(buf, &bytes[..n as usize])?;
    Ok(n)
}

/// `readlinkat` (267): read the link entry relative to the live directory fd.
pub fn sys_readlinkat(dirfd: u64, path: u64, buf: u64, bufsiz: u64) -> Result<u64, Errno> {
    if bufsiz == 0 {
        return Err(Errno::EINVAL);
    }
    let path = read_user_cstr(path)?;
    let (dir, name, _) = at_parent(dirfd, &path)?;
    let node = dir.lookup(&name).map_err(mutation_errno)?;
    if !node.is_symlink() {
        return Err(Errno::EINVAL);
    }
    let target = node.read_link().ok_or(Errno::ENOENT)?;
    let len = core::cmp::min(target.len(), bufsiz as usize);
    super::mem_sys::populate_user_out(buf, len as u64)?;
    copy_out_checked(buf, &target.as_bytes()[..len])?;
    Ok(len as u64)
}

/// `pread64` (17): прочитать до `count` байт из `fd` по абсолютному `offset`,
pub fn sys_pread64(fd: u64, buf: u64, count: u64, offset: u64) -> Result<u64, Errno> {
    if count > COUNT_MAX {
        return Err(Errno::EINVAL);
    }
    // Как у `read(2)`: копируется `min(count, size - offset)`, поэтому требовать
    check_user_ptr_bounds(buf, count)?;
    match resolve_fd(fd as u32) {
        None => Err(Errno::EBADF),
        Some(Resolved::Console)
        | Some(Resolved::Stdin)
        | Some(Resolved::PipeRead(_))
        | Some(Resolved::PipeWrite(_))
        | Some(Resolved::Socket { .. })
        | Some(Resolved::InetTcp(_))
        | Some(Resolved::InetUdp(_))
        | Some(Resolved::Eventfd { .. })
        | Some(Resolved::Timerfd(_))
        | Some(Resolved::Signalfd(_))
        | Some(Resolved::Epoll) => Err(Errno::ESPIPE),
        Some(Resolved::Dir) => Err(Errno::EISDIR),
        Some(Resolved::File { node, .. }) => {
            let size = node.size();
            let (copied, _) = plan_read(size, offset, count);
            if copied == 0 {
                return Ok(0);
            }
            // Подпереть приёмник ДО чтения: копируется ровно `copied` =
            super::mem_sys::populate_user_out(buf, copied)?;
            let mut kbuf = try_user_buf(copied)?;
            let n = node.read(offset, &mut kbuf).map_err(|e| {
                // Настоящая ошибка чтения VFS/ext2 — не «неверный аргумент»:
                crate::error!(
                    "[linux] file read failed: {:?} ino={} off={} len={}",
                    e,
                    node.fs_ino(),
                    offset,
                    copied
                );
                Errno::EIO
            })?;
            copy_out(buf, &kbuf[..n])?;
            // ЗАМЕЧАНИЕ: смещение дескриптора намеренно НЕ обновляется.
            Ok(n as u64)
        }
    }
}

/// `pwrite64` (18): записать `count` байт в `fd` по абсолютному `offset`, НЕ
pub fn sys_pwrite64(fd: u64, buf: u64, count: u64, offset: u64) -> Result<u64, Errno> {
    if count > COUNT_MAX {
        return Err(Errno::EINVAL);
    }
    // Та же входная сторона, что у `write(2)`: подпереть ленивый источник и
    super::mem_sys::populate_user_in(buf, count)?;
    check_user_ptr(buf, count)?;
    match resolve_fd(fd as u32) {
        None => Err(Errno::EBADF),
        Some(Resolved::Stdin) => Err(Errno::ESPIPE),
        Some(Resolved::PipeRead(_)) | Some(Resolved::PipeWrite(_)) => Err(Errno::ESPIPE),
        Some(Resolved::Socket { .. }) => Err(Errno::ESPIPE),
        Some(Resolved::InetTcp(_)) | Some(Resolved::InetUdp(_)) => Err(Errno::ESPIPE),
        Some(Resolved::Eventfd { .. })
        | Some(Resolved::Epoll)
        | Some(Resolved::Timerfd(_))
        | Some(Resolved::Signalfd(_)) => Err(Errno::ESPIPE),
        Some(Resolved::Dir) => Err(Errno::EISDIR),
        Some(Resolved::Console) => {
            // Контроль доступа к терминалу, как у `write(2)`/`writev(2)`.
            crate::drivers::tty::check_access(super::tty::TtyAccess::Write)?;
            let data = copy_in(buf, count)?;
            console_write(&data);
            Ok(count)
        }
        Some(Resolved::File { node, .. }) => {
            let data = copy_in(buf, count)?;
            let n = node.write(offset, &data).map_err(write_errno)?;
            // ЗАМЕЧАНИЕ: смещение дескриптора намеренно НЕ обновляется.
            Ok(n as u64)
        }
    }
}

/// Linux x86_64 `struct statfs` (подмножество, заполненное правдоподобными значениями).
#[repr(C)]
struct LinuxStatfs {
    f_type: i64,
    f_bsize: i64,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_fsid: [i32; 2],
    f_namelen: i64,
    f_frsize: i64,
    f_flags: i64,
    f_spare: [i64; 4],
}

/// Магия суперблока ext2, сообщается в `f_type`, чтобы `df`-подобные пробы узнавали ФС.
const EXT2_SUPER_MAGIC: i64 = 0xEF53;

/// Магия ramfs (`RAMFS_MAGIC` в Linux): псевдо-ФС, у которой нет блочной
const RAMFS_MAGIC: i64 = 0x858458F6;

/// Собрать снимок `statfs`. Магия и read-only берутся с корневого узла mount;
/// `fs_stat()` остаётся старым источником ёмкости.
fn build_statfs_for(fs: Option<vfs::FsStat>, magic: Option<i64>, read_only: bool) -> LinuxStatfs {
    let flags = if read_only { 1 } else { 0 };
    match fs {
        Some(fs) => LinuxStatfs {
            f_type: magic.unwrap_or(EXT2_SUPER_MAGIC),
            f_bsize: fs.block_size as i64,
            f_blocks: fs.blocks_total,
            f_bfree: fs.blocks_free,
            f_bavail: fs.blocks_free,
            f_files: fs.inodes_total,
            f_ffree: fs.inodes_free,
            f_fsid: [0, 0],
            f_namelen: 255,
            f_frsize: fs.block_size as i64,
            f_flags: flags,
            f_spare: [0; 4],
        },
        None => LinuxStatfs {
            f_type: magic.unwrap_or(RAMFS_MAGIC),
            f_bsize: 4096,
            f_blocks: 0,
            f_bfree: 0,
            f_bavail: 0,
            f_files: 0,
            f_ffree: 0,
            f_fsid: [0, 0],
            f_namelen: 255,
            f_frsize: 4096,
            f_flags: flags,
            f_spare: [0; 4],
        },
    }
}

/// Скопировать собранный `statfs` в проверенный буфер пользователя.
fn write_statfs(
    buf: u64,
    fs: Option<vfs::FsStat>,
    magic: Option<i64>,
    read_only: bool,
) -> Result<(), Errno> {
    let sf = build_statfs_for(fs, magic, read_only);
    let bytes = unsafe {
        core::slice::from_raw_parts(
            &sf as *const LinuxStatfs as *const u8,
            core::mem::size_of::<LinuxStatfs>(),
        )
    };
    copy_out(buf, bytes)
}

/// `statfs` (137): заполнить пользовательский `struct statfs` реальной ёмкостью
/// смонтированной ФС, когда она доступна (путь обязан существовать, иначе
/// Точка монтирования обязана быть ровно `"/" + source`: `vfs::mount_at`
pub fn sys_mount(
    source: u64,
    target: u64,
    filesystemtype: u64,
    mountflags: u64,
    _data: u64,
) -> Result<u64, Errno> {
    if !current_creds().is_root() {
        return Err(Errno::EPERM);
    }
    if filesystemtype == 0 {
        return Err(Errno::EINVAL);
    }
    let fstype = read_user_cstr(filesystemtype)?;
    let source = read_user_cstr(source)?;
    let target = read_user_cstr(target)?;
    if target.len() > 15 {
        crate::warn!(
            "[linux] mount: bad_mount target too long ({} bytes; max 15): {}",
            target.len(),
            target
        );
        return Err(Errno::ENAMETOOLONG);
    }
    let expected = alloc::format!("/{}", source);
    if target != expected {
        crate::warn!(
            "[linux] mount: bad_mount {} -> {} (target must be exactly {})",
            source,
            target,
            expected
        );
        return Err(Errno::EINVAL);
    }
    match crate::drivers::usb_storage::mount_typed(&source, &target, &fstype, mountflags) {
        Ok(()) => Ok(0),
        Err(crate::drivers::usb_storage::MountError::NoDevice) => Err(Errno::ENODEV),
        Err(crate::drivers::usb_storage::MountError::NotPagh) => Err(Errno::EINVAL),
        Err(crate::drivers::usb_storage::MountError::Busy) => Err(Errno::EBUSY),
        Err(crate::drivers::usb_storage::MountError::Io) => Err(Errno::EIO),
        Err(crate::drivers::usb_storage::MountError::Invalid) => Err(Errno::EINVAL),
        Err(crate::drivers::usb_storage::MountError::ReadOnly) => Err(Errno::EROFS),
    }
}

/// `umount2(2)` (nr 166): `flags` — 0 или `MNT_FORCE` (1).
pub fn sys_umount2(target: u64, flags: u64) -> Result<u64, Errno> {
    const MNT_FORCE: u64 = 1;
    if !current_creds().is_root() {
        return Err(Errno::EPERM);
    }
    if flags & !MNT_FORCE != 0 {
        return Err(Errno::EINVAL);
    }
    let target = read_user_cstr(target)?;
    match crate::drivers::usb_storage::umount(&target, flags & MNT_FORCE != 0) {
        Ok(crate::drivers::usb_storage::UmountOutcome::Clean)
        | Ok(crate::drivers::usb_storage::UmountOutcome::Forced) => Ok(0),
        Ok(crate::drivers::usb_storage::UmountOutcome::DirtyDetach) => Err(Errno::EIO),
        Err(crate::drivers::usb_storage::MountError::Busy) => Err(Errno::EBUSY),
        Err(crate::drivers::usb_storage::MountError::Io) => Err(Errno::EIO),
        Err(_) => Err(Errno::EINVAL),
    }
}

pub fn sys_statfs(path: u64, buf: u64) -> Result<u64, Errno> {
    check_user_ptr_writable(buf, core::mem::size_of::<LinuxStatfs>() as u64)?;
    let p = read_user_cstr(path)?;
    let abs = resolve_path(&p);
    // `statfs(2)` разыменовывает симлинки, как `stat`.
    let node = walk(&abs, true)?;
    write_statfs(buf, node.fs_stat(), node.fs_magic(), node.is_read_only())?;
    Ok(0)
}

/// `fstatfs` (138): заполнить пользовательский `struct statfs` для открытого
/// дескриптора (он обязан быть валидным, иначе `EBADF`). Возвращает 0.
pub fn sys_fstatfs(fd: u64, buf: u64) -> Result<u64, Errno> {
    check_user_ptr_writable(buf, core::mem::size_of::<LinuxStatfs>() as u64)?;
    let (fs, magic, read_only) = match resolve_fd(fd as u32) {
        None => return Err(Errno::EBADF),
        Some(Resolved::File { node, .. }) => (node.fs_stat(), node.fs_magic(), node.is_read_only()),
        _ => (None, None, false),
    };
    write_statfs(buf, fs, magic, read_only)?;
    Ok(0)
}

const O_NONBLOCK: u64 = 0x800;
const O_CLOEXEC: u64 = 0x80000;
const POLLIN: i16 = 0x001;
const POLLOUT: i16 = 0x004;
const POLLERR: i16 = 0x008;
const POLLHUP: i16 = 0x010;
const POLLNVAL: i16 = 0x020;
pub fn sys_pipe(pipefd: u64) -> Result<u64, Errno> {
    sys_pipe2(pipefd, 0)
}
pub fn sys_pipe2(pipefd: u64, flags: u64) -> Result<u64, Errno> {
    if flags & !(O_NONBLOCK | O_CLOEXEC) != 0 {
        return Err(Errno::EINVAL);
    }
    check_user_ptr_writable(pipefd, 8)?;
    let pair = compat::with_current_compat(|cs| {
        // F-r4-life-3: table full → EMFILE, а не рост за FD_TABLE_LIMIT.
        let p = cs.fds.lock().pipe(flags & O_NONBLOCK != 0)?;
        if flags & O_CLOEXEC != 0 {
            cs.fds.lock().set_cloexec(p.0, true);
            cs.fds.lock().set_cloexec(p.1, true);
        }
        Ok::<(u32, u32), Errno>(p)
    })
    .ok_or(Errno::EBADF)??;

    let words = [pair.0, pair.1];
    let bytes = unsafe { core::slice::from_raw_parts(words.as_ptr() as *const u8, 8) };
    copy_out(pipefd, bytes)?;
    Ok(0)
}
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
        if super::signal::has_deliverable_current() {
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
        if super::signal::has_deliverable_current() {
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

// ─── socketpair (53) + statx (332) ───────────────────────────────────────────

const AF_UNIX: u64 = 1;
const SOCK_STREAM: u64 = 1;
const SOCK_TYPE_MASK: u64 = 0xf;
const SOCK_NONBLOCK: u64 = 0x800;
const SOCK_CLOEXEC: u64 = 0x80000;

/// `socketpair` (53): только AF_UNIX/SOCK_STREAM — канал, который libuv строит
pub fn sys_socketpair(domain: u64, sock_type: u64, protocol: u64, sv: u64) -> Result<u64, Errno> {
    if domain != AF_UNIX || protocol != 0 {
        return Err(Errno::EINVAL);
    }
    if sock_type & SOCK_TYPE_MASK != SOCK_STREAM
        || sock_type & !(SOCK_TYPE_MASK | SOCK_NONBLOCK | SOCK_CLOEXEC) != 0
    {
        return Err(Errno::EINVAL);
    }
    check_user_ptr_writable(sv, 8)?;
    let pair = compat::with_current_compat(|cs| {
        let p = cs.fds.lock().socketpair(sock_type & SOCK_NONBLOCK != 0)?;
        if sock_type & SOCK_CLOEXEC != 0 {
            cs.fds.lock().set_cloexec(p.0, true);
            cs.fds.lock().set_cloexec(p.1, true);
        }
        Ok::<(u32, u32), Errno>(p)
    })
    .ok_or(Errno::EBADF)??;
    let words = [pair.0, pair.1];
    // SAFETY: два u32-дескриптора — ровно те 8 байт, которые socketpair пишет в sv.
    let bytes = unsafe { core::slice::from_raw_parts(words.as_ptr() as *const u8, 8) };
    copy_out(sv, bytes)?;
    Ok(0)
}

const STATX_BASIC_STATS: u32 = 0x7ff;
const AT_EMPTY_PATH: u64 = 0x1000;
const STATX_SIZE_BYTES: u64 = 256;

/// Заполнить обнулённый `struct statx` (256 байт) базовыми полями, которые
fn write_statx(
    buf: u64,
    size: u64,
    mode: u32,
    ino: u64,
    times: Option<vfs::FileTimes>,
) -> Result<u64, Errno> {
    const TIME_BITS: u32 = 0x20 | 0x80 | 0x40; // STATX_ATIME, STATX_MTIME, STATX_CTIME
    let mask = if times.is_some() {
        STATX_BASIC_STATS
    } else {
        STATX_BASIC_STATS & !TIME_BITS
    };
    crate::arch::cpu::without_interrupts(|| {
        // node.times() может читать диск; перепроверить буфер после I/O.
        check_user_ptr_writable(buf, STATX_SIZE_BYTES)?;
        // SAFETY: проверены все 256 байт, смена отображения исключена до записи.
        unsafe {
            core::ptr::write_bytes(buf as *mut u8, 0, STATX_SIZE_BYTES as usize);
            core::ptr::write_unaligned(buf as *mut u32, mask); // stx_mask
            core::ptr::write_unaligned((buf + 0x04) as *mut u32, 4096); // stx_blksize
            core::ptr::write_unaligned((buf + 0x10) as *mut u32, 1); // stx_nlink
            core::ptr::write_unaligned((buf + 0x1c) as *mut u16, mode as u16); // stx_mode
            core::ptr::write_unaligned((buf + 0x20) as *mut u64, ino); // stx_ino
            core::ptr::write_unaligned((buf + 0x28) as *mut u64, size); // stx_size
            core::ptr::write_unaligned((buf + 0x30) as *mut u64, (size + 511) / 512);
            if let Some(times) = times {
                core::ptr::write_unaligned((buf + 0x40) as *mut i64, times.atime);
                core::ptr::write_unaligned((buf + 0x60) as *mut i64, times.ctime);
                core::ptr::write_unaligned((buf + 0x70) as *mut i64, times.mtime);
            }
        }
        Ok(0)
    })
}

/// `statx` (332): переводится на существующую обвязку stat. Поддерживает
pub fn sys_statx(dirfd: u64, path: u64, flags: u64, _mask: u64, buf: u64) -> Result<u64, Errno> {
    check_user_ptr_writable(buf, STATX_SIZE_BYTES)?;
    let p = read_user_cstr(path)?;
    if p.is_empty() && flags & AT_EMPTY_PATH != 0 {
        return match resolve_fd(dirfd as u32) {
            None => Err(Errno::EBADF),
            Some(Resolved::File { node, .. }) => write_node_statx(buf, &node),
            Some(Resolved::Dir) => write_node_statx(buf, &open_vfs_node(dirfd)?),
            Some(Resolved::InetTcp(_) | Resolved::InetUdp(_) | Resolved::Socket { .. }) => {
                write_statx(buf, 0, S_IFSOCK | 0o666, 1, None)
            }
            Some(_) => write_statx(buf, 0, S_IFCHR | 0o620, 1, None),
        };
    }
    let abs = resolve_path(&relative_to_fd(dirfd, p)?);
    let node = walk(&abs, flags & AT_SYMLINK_NOFOLLOW == 0)?;
    write_node_statx(buf, &node)
}

fn write_node_statx(buf: u64, node: &Arc<dyn VfsNode>) -> Result<u64, Errno> {
    let size = if node.is_symlink() {
        node.read_link().map_or(0, |target| target.len() as u64)
    } else {
        node.size()
    };
    write_statx(buf, size, stat_mode_for(node), node_ino(node), node.times())
}
