//! Syscall'ы AF_INET-сокетов поверх собственного стека TCP/IP ядра (примитивы

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use super::errno::Errno;
use crate::net::{self, IpEndpoint};
use crate::task::compat;
use crate::task::fd::OpenObject;

#[path = "inet_loopback.rs"]
mod loopback;

pub const AF_INET: u64 = 2;
const AF_INET6: u64 = 10;

pub(super) fn is_inet_family(domain: u64) -> bool {
    matches!(domain, AF_INET | AF_INET6)
}

const SOCK_STREAM: u64 = 1;
const SOCK_DGRAM: u64 = 2;
const SOCK_RAW: u64 = 3;
const SOCK_TYPE_MASK: u64 = 0xf;
const SOCK_NONBLOCK: u64 = 0o_4000;
const SOCK_CLOEXEC: u64 = 0o_2000000;

const SOL_SOCKET: u64 = 1;
const SO_ERROR: u64 = 4;
const SO_TYPE: u64 = 3;

/// Один AF_INET stream-сокет. `handle` равен `None` до connect(2).
pub struct InetTcp {
    pub handle: crate::sync::spinlock::Spinlock<Option<net::SocketHandle>>,
    pub nonblocking: AtomicBool,
    pub so_error: AtomicU32,
    pub connected: AtomicBool,
    pub eof: AtomicBool,
    /// `shutdown(SHUT_RD)` (nr 48): приём закрыт, последующие `recv` → `Ok(0)`.
    pub read_shut: AtomicBool,
    /// `shutdown(SHUT_WR)` (nr 48): передача закрыта, FIN уже заказан, а
    pub write_shut: AtomicBool,
    /// Порт, зарезервированный `bind(2)` (`0` — сокет не привязан). Слушатель
    pub bound_port: AtomicU32,
    /// `listen(2)` был вызван: сокет принимает соединения.
    pub listening: AtomicBool,
    /// Локальный TCP-транспорт не занимает слот сетевого устройства.
    local: crate::sync::spinlock::Spinlock<Option<loopback::Endpoint>>,
}

impl InetTcp {
    fn new(nonblocking: bool) -> Self {
        Self {
            handle: crate::sync::spinlock::Spinlock::new(None),
            nonblocking: AtomicBool::new(nonblocking),
            so_error: AtomicU32::new(0),
            connected: AtomicBool::new(false),
            eof: AtomicBool::new(false),
            read_shut: AtomicBool::new(false),
            write_shut: AtomicBool::new(false),
            bound_port: AtomicU32::new(0),
            listening: AtomicBool::new(false),
            local: crate::sync::spinlock::Spinlock::new(None),
        }
    }
}

/// Один AF_INET datagram-сокет, привязанный к эфемерному локальному порту.
pub struct InetUdp {
    /// Семейство fd сохраняется, даже когда ::ffff:a.b.c.d ушёл в стек как IPv4.
    ipv6: bool,
    /// Текущий UDP-хэндл: `bind(2)` перепривязывает сокет на другой порт,
    pub handle: AtomicUsize,
    pub nonblocking: AtomicBool,
    /// Назначение по умолчанию, запомненное connect(2): последующие
    pub peer: crate::sync::spinlock::Spinlock<Option<IpEndpoint>>,
    /// `bind(2)` уже вызван; повторный — `EINVAL`, как в Linux.
    pub bound: AtomicBool,
}

/// На проводе IPv4, но recvfrom/getpeername на dual-stack fd должны вернуть
/// sockaddr_in6. В частности, musl сверяет семейство и адрес с nameserver.
fn socket_endpoint(ep: IpEndpoint, ipv6: bool) -> IpEndpoint {
    if let (true, net::IpAddr::V4(v4)) = (ipv6, ep.addr) {
        let mut octets = [0; 16];
        octets[10..12].fill(0xff);
        octets[12..].copy_from_slice(&v4.octets());
        return IpEndpoint::new(net::IpAddr::V6(net::Ipv6Addr(octets)), ep.port);
    }
    ep
}

impl InetUdp {
    pub(super) fn next_len(&self) -> Option<usize> {
        net::udp_next_len(self.handle.load(Ordering::Relaxed))
    }

    pub(super) fn readiness(&self, events: u32) -> u32 {
        const IN: u32 = 1;
        const OUT: u32 = 4;
        events
            & if self.next_len().is_some() {
                IN | OUT
            } else {
                OUT
            }
    }
}

impl Drop for InetUdp {
    fn drop(&mut self) {
        // Последняя ссылка (включая dup/CLONE_FILES и выполняющийся recv).
        net::udp_remove(*self.handle.get_mut());
    }
}

/// Разобрать `sockaddr_in` ИЛИ `sockaddr_in6` в [`IpEndpoint`].
pub(super) fn parse_sockaddr_ep(addr: u64, len: u64) -> Result<IpEndpoint, Errno> {
    use super::check_user_ptr;
    if addr == 0 || len < 8 {
        return Err(Errno::EINVAL);
    }
    check_user_ptr(addr, 8)?;
    // SAFETY: диапазон проверен выше
    let family = unsafe { core::ptr::read_unaligned(addr as *const u16) };
    match family as u64 {
        AF_INET => {
            let (port, o) = parse_sockaddr_in(addr, len)?;
            Ok(IpEndpoint::new(net::IpAddr::V4(net::Ipv4Addr(o)), port))
        }
        AF_INET6 => {
            // struct sockaddr_in6: family(2) port(2) flowinfo(4) addr(16) scope(4)
            if len < 28 {
                return Err(Errno::EINVAL);
            }
            check_user_ptr(addr, 28)?;
            // SAFETY: диапазон проверен выше
            let port = u16::from_be(unsafe { core::ptr::read_unaligned((addr + 2) as *const u16) });
            // SAFETY: как выше
            let octets: [u8; 16] =
                unsafe { core::ptr::read_unaligned((addr + 8) as *const [u8; 16]) };
            let v6 = net::Ipv6Addr(octets);
            let ep_addr = match v6.to_v4_mapped() {
                Some(v4) => net::IpAddr::V4(net::Ipv4Addr(v4.octets())),
                None => net::IpAddr::V6(v6),
            };
            Ok(IpEndpoint::new(ep_addr, port))
        }
        _ => Err(Errno::EAFNOSUPPORT),
    }
}

fn parse_sockaddr_in(addr: u64, len: u64) -> Result<(u16, [u8; 4]), Errno> {
    use super::check_user_ptr;
    if addr == 0 || len < 8 {
        return Err(Errno::EINVAL);
    }
    check_user_ptr(addr, 8)?;
    // SAFETY: диапазон проверен выше
    let family = unsafe { core::ptr::read_unaligned(addr as *const u16) };
    if family as u64 != AF_INET && family as u64 != AF_INET6 {
        return Err(Errno::EAFNOSUPPORT);
    }
    // SAFETY: как выше
    let port = u16::from_be(unsafe { core::ptr::read_unaligned((addr + 2) as *const u16) });
    // SAFETY: как выше
    let octets: [u8; 4] = unsafe { core::ptr::read_unaligned((addr + 4) as *const [u8; 4]) };
    Ok((port, octets))
}

/// `socket(AF_INET[6], ...)`: STREAM → ленивый TCP-слот, DGRAM → привязанный UDP-сокет.
pub fn sys_socket_in(domain: u64, ty: u64) -> Result<u64, Errno> {
    if !is_inet_family(domain) {
        return Err(Errno::EAFNOSUPPORT);
    }
    let base = ty & SOCK_TYPE_MASK;
    if base == SOCK_RAW {
        // Пакетный уровень (raw IP/AF_PACKET) не реализован. Гейт — тот же,
        if !compat::current_creds().may_use_raw_socket() {
            return Err(Errno::EPERM);
        }
        return Err(Errno::EOPNOTSUPP);
    }
    if base != SOCK_STREAM && base != SOCK_DGRAM {
        return Err(Errno::EINVAL);
    }

    let nonblocking = ty & SOCK_NONBLOCK != 0;
    let cloexec = ty & SOCK_CLOEXEC != 0;
    compat::with_current_compat(|cs| match base {
        SOCK_STREAM => {
            let sock = Arc::new(InetTcp::new(nonblocking));
            let fd = cs.fds.lock().alloc_with_flags(
                OpenObject::InetTcp(sock),
                crate::task::fd::O_RDWR | (ty & SOCK_NONBLOCK),
            )?;
            if cloexec {
                cs.fds.lock().set_cloexec(fd, true);
            }
            Ok(fd as u64)
        }
        _ => {
            let handle = net::udp_open().map_err(|_| Errno::ENOMEM)?;
            let sock = Arc::new(InetUdp {
                ipv6: domain == AF_INET6,
                handle: AtomicUsize::new(handle),
                nonblocking: AtomicBool::new(nonblocking),
                peer: crate::sync::spinlock::Spinlock::new(None),
                bound: AtomicBool::new(false),
            });
            let fd = cs.fds.lock().alloc_with_flags(
                OpenObject::InetUdp(sock),
                crate::task::fd::O_RDWR | (ty & SOCK_NONBLOCK),
            )?;
            if cloexec {
                cs.fds.lock().set_cloexec(fd, true);
            }
            Ok(fd as u64)
        }
    })
    .unwrap_or(Err(Errno::EBADF))
}

/// Отказ стека в errno `bind(2)`/`listen(2)`.
fn bind_errno(e: net::BindError) -> Errno {
    match e {
        net::BindError::AddrInUse => Errno::EADDRINUSE,
        net::BindError::NoDevice => Errno::ENETDOWN,
    }
}

/// Достать объект AF_INET-сокета по fd (ровно один из двух вариантов).
fn inet_object(fd: u64) -> (Option<Arc<InetTcp>>, Option<Arc<InetUdp>>) {
    compat::with_current_compat(|cs| match cs.fds.lock().get(fd as u32) {
        Some(OpenObject::InetTcp(t)) => (Some(Arc::clone(t)), None),
        Some(OpenObject::InetUdp(u)) => (None, Some(Arc::clone(u))),
        _ => (None, None),
    })
    .unwrap_or((None, None))
}

/// `bind` (49) на AF_INET/INET6-сокете.
/// Для TCP 127.0.0.1 всегда остаётся внутри машины. Wildcard обслуживает NET.
pub fn sys_bind_inet(fd: u64, addr: u64, len: u64) -> Result<u64, Errno> {
    let ep = parse_sockaddr_ep(addr, len)?;
    if !compat::current_creds().may_bind_port(ep.port) {
        return Err(Errno::EACCES);
    }
    if ep.addr == loopback::LOCALHOST {
        let sock = tcp_sock(fd).map_err(|_| Errno::EADDRNOTAVAIL)?;
        return loopback::bind(&sock, ep.port);
    }
    let wildcard = match ep.addr {
        net::IpAddr::V4(a) => a == net::Ipv4Addr::UNSPECIFIED,
        net::IpAddr::V6(a) => a == net::Ipv6Addr::UNSPECIFIED,
    };
    if !wildcard {
        return Err(Errno::EADDRNOTAVAIL);
    }
    let (tcp, udp) = inet_object(fd);
    if let Some(sock) = tcp {
        // Уже привязан или уже подключён — `bind(2)` не перепривязывает (EINVAL).
        if sock.bound_port.load(Ordering::Relaxed) != 0 || sock.handle.lock().is_some() {
            return Err(Errno::EINVAL);
        }
        let (handle, port) = net::tcp_listen(ep.port).map_err(bind_errno)?;
        sock.bound_port.store(port as u32, Ordering::Relaxed);
        *sock.handle.lock() = Some(handle);
        return Ok(0);
    }
    if let Some(sock) = udp {
        if sock.bound.load(Ordering::Relaxed) {
            return Err(Errno::EINVAL);
        }
        let old = sock.handle.load(Ordering::Relaxed);
        let handle = net::udp_bind(old, ep.port).map_err(bind_errno)?;
        sock.handle.store(handle, Ordering::Relaxed);
        sock.bound.store(true, Ordering::Relaxed);
        return Ok(0);
    }
    Err(Errno::ENOTSOCK)
}

/// `listen` (50) на AF_INET TCP-сокете.
pub fn sys_listen_inet(fd: u64, backlog: u64) -> Result<u64, Errno> {
    let (tcp, udp) = inet_object(fd);
    let Some(sock) = tcp else {
        return if udp.is_some() {
            Err(Errno::EOPNOTSUPP)
        } else {
            Err(Errno::ENOTSOCK)
        };
    };
    if let Some(result) = loopback::listen(&sock, backlog) {
        return result;
    }
    if sock.listening.load(Ordering::Relaxed) {
        return Ok(0);
    }
    if sock.bound_port.load(Ordering::Relaxed) == 0 {
        let (handle, port) = net::tcp_listen(0).map_err(bind_errno)?;
        sock.bound_port.store(port as u32, Ordering::Relaxed);
        *sock.handle.lock() = Some(handle);
    }
    sock.listening.store(true, Ordering::Relaxed);
    Ok(0)
}

/// `connect` на AF_INET TCP fd.
pub fn sys_connect_tcp(fd: u64, addr: u64, len: u64) -> Result<u64, Errno> {
    let remote = parse_sockaddr_ep(addr, len)?;
    let (sock, nonblocking) =
        compat::with_current_compat(|cs| match cs.fds.lock().get(fd as u32) {
            Some(OpenObject::InetTcp(t)) => {
                Some((Arc::clone(t), t.nonblocking.load(Ordering::Relaxed)))
            }
            _ => None,
        })
        .unwrap_or(None)
        .ok_or(Errno::ENOTSOCK)?;

    if let net::IpAddr::V4(ip) = remote.addr {
        if ip.octets()[0] == 127 {
            if remote.addr != loopback::LOCALHOST {
                return Err(Errno::ECONNREFUSED);
            }
            return loopback::connect(&sock, remote.port);
        }
    }
    if sock.local.lock().is_some() {
        return Err(Errno::EISCONN);
    }
    let mut guard = sock.handle.lock();
    if guard.is_some() {
        return Err(Errno::EISCONN);
    }
    let handle = net::tcp_connect_buffered(remote, 16 * 1024, 16 * 1024).map_err(|_| {
        sock.so_error.store(0, Ordering::Relaxed);
        Errno::ENETUNREACH
    })?;
    *guard = Some(handle);
    drop(guard);

    if nonblocking {
        // POSIX неблокирующий connect: завершение всплывает через SO_ERROR.
        sock.so_error.store(0, Ordering::Relaxed);
        return Err(Errno::EINPROGRESS);
    }

    // Блокирующий режим: ограниченное ожидание по стенным часам, а не по
    const CONNECT_TIMEOUT_MS: u64 = 5_000;
    // Сколько отказавший/недостижимый партнёр может держать вызывающего до
    const CONNECT_REFUSED_MS: u64 = 200;
    let deadline = crate::task::scheduler::ticks() + CONNECT_TIMEOUT_MS;
    let refused_at = crate::task::scheduler::ticks() + CONNECT_REFUSED_MS;
    loop {
        if net::tcp_established(handle) {
            sock.connected.store(true, Ordering::Relaxed);
            sock.so_error.store(0, Ordering::Relaxed);
            return Ok(0);
        }
        let now = crate::task::scheduler::ticks();
        if now >= refused_at && net::tcp_dead_before_established(handle) {
            sock.so_error.store(111, Ordering::Relaxed); // ECONNREFUSED
            return Err(Errno::ECONNREFUSED);
        }
        if now >= deadline {
            sock.so_error.store(110, Ordering::Relaxed); // ETIMEDOUT
            return Err(Errno::ETIMEDOUT);
        }
        crate::task::scheduler::yield_current();
    }
}

/// `send`/`sendto`/`write` на AF_INET TCP fd.
/// пробуждает ожидание `EBADF` (та же проверка владения, что у [`tcp_read`]).
pub fn tcp_write(fd: u64, data: &[u8]) -> Result<usize, Errno> {
    tcp_send(fd, data, false)
}

pub(super) fn tcp_send(fd: u64, data: &[u8], dontwait: bool) -> Result<usize, Errno> {
    let sock = tcp_sock(fd)?;
    if !sock.connected.load(Ordering::Relaxed) {
        sock.readiness(0);
        if !sock.connected.load(Ordering::Relaxed) {
            return Err(Errno::ENOTCONN);
        }
    }
    let nb = dontwait || sock.nonblocking.load(Ordering::Relaxed);
    if let Some(channel) = loopback::channel(&sock) {
        return channel.write(&sock, data, nb);
    }
    let mut sent_all: usize = 0;
    loop {
        // Половина, закрытая `shutdown(SHUT_WR)`, больше не принимает байты.
        if sock.write_shut.load(Ordering::Relaxed) {
            return Err(Errno::EPIPE);
        }
        // `close` забрал сетевой handle: соединения больше нет. `None` здесь —
        let handle = match *sock.handle.lock() {
            Some(h) => h,
            None => return Err(Errno::EPIPE),
        };
        let n = net::tcp_send_chunk(handle, &data[sent_all..]);
        sent_all += n;
        if sent_all >= data.len() {
            return Ok(sent_all);
        }
        if nb {
            return if sent_all > 0 {
                Ok(sent_all)
            } else {
                Err(Errno::EAGAIN)
            };
        }
        if sock.so_error.load(Ordering::Relaxed) != 0 {
            return Err(Errno::EPIPE);
        }
        crate::task::scheduler::yield_current();
        // Тот же вопрос, что у чтения: закрытый из соседнего потока дескриптор
        // не меняет состояние TCP, поэтому без проверки владения ожидание было
        if !tcp_socket_owned(&sock) {
            return if sent_all > 0 {
                Ok(sent_all)
            } else {
                Err(Errno::EBADF)
            };
        }
    }
}

/// `recv`/`read` на AF_INET TCP fd.
pub fn tcp_read(fd: u64, dst: &mut [u8]) -> Result<usize, Errno> {
    tcp_recv(fd, dst, false, false)
}

pub(super) fn tcp_recv(
    fd: u64,
    dst: &mut [u8],
    dontwait: bool,
    peek: bool,
) -> Result<usize, Errno> {
    let sock = tcp_sock(fd)?;
    let nb = dontwait || sock.nonblocking.load(Ordering::Relaxed);
    if let Some(channel) = loopback::channel(&sock) {
        return channel.read(&sock, dst, nb, peek);
    }
    let mut handle = sock.handle.lock().ok_or(Errno::ENOTCONN)?;
    loop {
        // `shutdown(SHUT_RD)` закрывает приём: `recv` отвечает `0`, как после
        if sock.read_shut.load(Ordering::Relaxed) {
            // Linux отбрасывает входящие байты после `SHUT_RD`. Здесь они
            if let Some(h) = *sock.handle.lock() {
                let mut sink = [0u8; 1024];
                while net::tcp_recv_chunk(h, &mut sink) > 0 {}
            }
            return Ok(0);
        }
        if sock.eof.load(Ordering::Relaxed) {
            return Ok(0);
        }
        let n = if peek {
            net::tcp_peek_chunk(handle, dst)
        } else {
            net::tcp_recv_chunk(handle, dst)
        };
        if n > 0 {
            return Ok(n);
        }
        if net::tcp_rx_at_eof(handle) {
            sock.eof.store(true, Ordering::Relaxed);
            return Ok(0);
        }
        if nb {
            return Err(Errno::EAGAIN);
        }
        crate::task::scheduler::yield_current();
        // Проснувшись, первым делом спрашиваем таблицу fd. Закрытый из
        if !tcp_socket_owned(&sock) {
            return Err(Errno::EBADF);
        }
        // `close` мог забрать handle, пока мы спали; не трогаем освобождённый
        handle = match *sock.handle.lock() {
            Some(h) => h,
            None => return Ok(0),
        };
    }
}

/// Ссылается ли ещё хоть один дескриптор текущего процесса на `sock`.
/// владение, закрытие последнего fd — потеря владения и повод разбудить
fn tcp_socket_owned(sock: &Arc<InetTcp>) -> bool {
    let id = Arc::as_ptr(sock) as usize;
    compat::with_current_compat(|cs| cs.fds.lock().holds_inet_tcp(id)).unwrap_or(false)
}

/// `close` на AF_INET TCP fd.
pub fn tcp_close_fd(fd: u64) {
    if let Ok(sock) = tcp_sock(fd) {
        if let Some(h) = sock.handle.lock().take() {
            net::tcp_close(h);
        }
    }
}

/// Применить `shutdown(2)` (nr 48) к AF_INET TCP-сокету.
/// `sock.handle.lock()` берётся на один оператор (копия [`net::SocketHandle`])
/// и отпускается до `NET`-лока внутри `tcp_shutdown_wr` — порядок «handle →
pub fn tcp_apply_shutdown(sock: &Arc<InetTcp>, read: bool, write: bool) {
    if let Some(channel) = loopback::channel(sock) {
        if read {
            channel.rx.shutdown_read();
        }
        if write {
            channel.tx.shutdown_write();
        }
        return;
    }
    if read {
        sock.read_shut.store(true, Ordering::Relaxed);
    }
    if write && !sock.write_shut.swap(true, Ordering::Relaxed) {
        if let Some(h) = *sock.handle.lock() {
            net::tcp_shutdown_wr(h);
        }
    }
}

pub(super) fn tcp_sock(fd: u64) -> Result<Arc<InetTcp>, Errno> {
    compat::with_current_compat(|cs| match cs.fds.lock().get(fd as u32) {
        Some(OpenObject::InetTcp(t)) => Some(Arc::clone(t)),
        _ => None,
    })
    .unwrap_or(None)
    .ok_or(Errno::ENOTSOCK)
}

/// `connect` на AF_INET UDP fd: запомнить партнёра для write()/send().
pub fn udp_connect_fd(fd: u64, addr: u64, len: u64) -> Result<u64, Errno> {
    let sock = udp_sock(fd)?;
    *sock.peer.lock() = Some(parse_sockaddr_ep(addr, len)?);
    Ok(0)
}

/// write(2)/send(2) на подключённом AF_INET UDP fd.
pub fn udp_write_fd(fd: u64, data: &[u8]) -> Result<usize, Errno> {
    let sock = udp_sock(fd)?;
    let peer = sock.peer.lock().ok_or(Errno::ENOTCONN)?;
    let handle = sock.handle.load(Ordering::Relaxed);

    net::udp_sendto(handle, data, peer)
        .map(|_| data.len())
        .map_err(|_| Errno::EIO)
}

// ── UDP (путь резолвера glibc) ──────────────────────────────────────────────

fn udp_sock(fd: u64) -> Result<Arc<InetUdp>, Errno> {
    compat::with_current_compat(|cs| match cs.fds.lock().get(fd as u32) {
        Some(OpenObject::InetUdp(u)) => Some(Arc::clone(u)),
        _ => None,
    })
    .unwrap_or(None)
    .ok_or(Errno::ENOTSOCK)
}

/// `sendto` на AF_INET UDP fd. NULL-адрес означает «подключённую» семантику,
pub fn udp_sendto_fd(fd: u64, data: &[u8], addr: u64, len: u64) -> Result<usize, Errno> {
    let sock = udp_sock(fd)?;
    let ep = parse_sockaddr_ep(addr, len)?;
    let handle = sock.handle.load(Ordering::Relaxed);

    net::udp_sendto(handle, data, ep)
        .map(|_| data.len())
        .map_err(|_| Errno::EIO)
}

/// socklen_t — входной предел копии. При NULL-адресе Linux игнорирует длину.
pub(super) fn addr_capacity(addr: u64, len: u64) -> Result<Option<usize>, Errno> {
    if addr == 0 {
        return Ok(None);
    }
    super::mem_sys::populate_user_out(len, 4)?;
    super::check_user_ptr_writable(len, 4)?;
    // SAFETY: проверены все четыре байта socklen_t, выравнивание не требуется.
    let want = unsafe { core::ptr::read_unaligned(len as *const i32) };
    usize::try_from(want).map(Some).map_err(|_| Errno::EINVAL)
}

/// Копируем не более входной ёмкости, возвращаем полную длину адреса.
pub(super) fn publish_addr(
    addr: u64,
    len: u64,
    want: usize,
    src: Option<IpEndpoint>,
) -> Result<(), Errno> {
    let size = copy_sockaddr(addr, want, src)?;
    super::io_sys::copy_out_checked(len, &size.to_ne_bytes())
}

/// `recvmsg` возвращает длину в самом msghdr, `recvfrom` — через socklen_t*.
pub(super) fn copy_sockaddr(addr: u64, want: usize, src: Option<IpEndpoint>) -> Result<u32, Errno> {
    let mut sa = [0u8; 28];
    let size = if let Some(ep) = src {
        sa[2..4].copy_from_slice(&ep.port.to_be_bytes());
        match ep.addr {
            net::IpAddr::V4(v4) => {
                sa[..2].copy_from_slice(&(AF_INET as u16).to_ne_bytes());
                sa[4..8].copy_from_slice(&v4.octets());
                16
            }
            net::IpAddr::V6(v6) => {
                sa[..2].copy_from_slice(&(AF_INET6 as u16).to_ne_bytes());
                sa[8..24].copy_from_slice(&v6.octets());
                28
            }
        }
    } else {
        0
    };
    let n = want.min(size);
    if n > 0 {
        super::mem_sys::populate_user_out(addr, n as u64)?;
        super::io_sys::copy_out_checked(addr, &sa[..n])?;
    }
    Ok(size as u32)
}

/// `recvfrom`/`recvmsg` на AF_INET/INET6 UDP fd. Усечение до размера
/// приёмного буфера делает вызывающий после выхода из-под лока стека.
pub(super) fn udp_recv(
    sock: &InetUdp,
    dontwait: bool,
) -> Result<(alloc::vec::Vec<u8>, IpEndpoint), Errno> {
    let deadline_spins: u32 = 5000;
    let mut spins = 0u32;
    loop {
        if let Some((data, ep)) = net::udp_recvfrom(sock.handle.load(Ordering::Relaxed)) {
            return Ok((data, socket_endpoint(ep, sock.ipv6)));
        }
        if dontwait || sock.nonblocking.load(Ordering::Relaxed) || spins >= deadline_spins {
            return Err(Errno::EAGAIN);
        }
        if super::signal::has_deliverable_current() {
            return Err(Errno::EINTR);
        }
        crate::task::scheduler::yield_current();
        spins += 1;
    }
}

/// `getsockopt` для AF_INET fd: настоящий `SO_ERROR`, честный `SO_TYPE`.
pub fn getsockopt_in(
    tcp: &InetTcp,
    level: u64,
    optname: u64,
    optval: u64,
    optlen: u64,
) -> Result<u64, Errno> {
    if level != SOL_SOCKET {
        return Err(Errno::EINVAL);
    }
    let value: u32 = match optname {
        SO_ERROR => {
            tcp.readiness(0);
            tcp.so_error.swap(0, Ordering::Relaxed)
        }
        SO_TYPE => SOCK_STREAM as u32,
        _ => return Err(Errno::EINVAL),
    };
    write_opt(optval, optlen, value)
}

pub(super) fn write_opt(optval: u64, optlen: u64, value: u32) -> Result<u64, Errno> {
    use super::check_user_ptr_writable;
    check_user_ptr_writable(optlen, 4)?;
    let want = unsafe { core::ptr::read_unaligned(optlen as *const u32) };
    if want < 4 {
        return Err(Errno::EINVAL);
    }
    check_user_ptr_writable(optval, 4)?;
    unsafe {
        core::ptr::write_unaligned(optval as *mut u32, value);
        core::ptr::write_unaligned(optlen as *mut u32, 4u32);
    }
    Ok(0)
}
