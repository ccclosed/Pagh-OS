//! Локальные IPv4 stream-сокеты. Порт принадлежит открытому сокету до закрытия
//! последней копии fd. Реестр не держит ни слушателя, ни очередь accept в живых.
//! Пакеты на 127.0.0.1 никогда не попадают в NET и не требуют сетевой карты.

use super::{tcp_socket_owned, InetTcp, AF_INET, SOCK_CLOEXEC, SOCK_NONBLOCK};
use crate::arch::x86_64::linux::{check_user_ptr_writable, errno::Errno, io_sys, signal};
use crate::net::{IpAddr, Ipv4Addr};
use crate::sync::spinlock::Spinlock;
use crate::task::fd::{self, OpenObject, PipeEndpoint, PipeReadResult, PipeWriteResult};
use crate::task::{compat, scheduler};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use core::sync::atomic::{AtomicU16, Ordering};

pub(super) const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1));
static PORTS: Spinlock<BTreeMap<u16, Weak<InetTcp>>> = Spinlock::new(BTreeMap::new());
const FIRST: u16 = 49152;
static NEXT: AtomicU16 = AtomicU16::new(FIRST);

pub(super) enum Endpoint {
    Bound {
        backlog: usize,
        pending: VecDeque<Channel>,
    },
    Stream(Channel),
}

#[derive(Clone)]
pub(super) struct Channel {
    peer: u16,
    pub(super) rx: Arc<PipeEndpoint>,
    pub(super) tx: Arc<PipeEndpoint>,
}

/// Вызывается под PORTS. Убираем мёртвые Weak при повторном использовании
/// порта; число записей ограничено пространством номеров портов.
fn reserve(
    ports: &mut BTreeMap<u16, Weak<InetTcp>>,
    sock: &Arc<InetTcp>,
    port: u16,
) -> Result<u16, Errno> {
    let free = |p| ports.get(&p).is_none_or(|s| s.strong_count() == 0);
    let port = if port == 0 {
        (FIRST..=u16::MAX)
            .map(|_| NEXT.fetch_add(1, Ordering::Relaxed) | FIRST)
            .find(|&p| free(p))
            .ok_or(Errno::EADDRNOTAVAIL)?
    } else if free(port) {
        port
    } else {
        return Err(Errno::EADDRINUSE);
    };
    ports.insert(port, Arc::downgrade(sock));
    sock.bound_port.store(port as u32, Ordering::Relaxed);
    Ok(port)
}

pub(super) fn bind(sock: &Arc<InetTcp>, port: u16) -> Result<u64, Errno> {
    let mut ports = PORTS.lock();
    let mut local = sock.local.lock();
    if local.is_some() || sock.handle.lock().is_some() {
        return Err(Errno::EINVAL);
    }
    reserve(&mut ports, sock, port)?;
    *local = Some(Endpoint::Bound {
        backlog: 0,
        pending: VecDeque::new(),
    });
    Ok(0)
}

pub(super) fn listen(sock: &InetTcp, limit: u64) -> Option<Result<u64, Errno>> {
    match sock.local.lock().as_mut()? {
        Endpoint::Stream(_) => Some(Err(Errno::EINVAL)),
        Endpoint::Bound { backlog, .. } => {
            *backlog = (limit as usize).clamp(1, 128);
            sock.listening.store(true, Ordering::Relaxed);
            Some(Ok(0))
        }
    }
}

pub(super) fn connect(sock: &Arc<InetTcp>, port: u16) -> Result<u64, Errno> {
    // PORTS сериализует bind/connect, включая встречный connect двух задач.
    let mut ports = PORTS.lock();
    let mut local = sock.local.lock();
    if sock.handle.lock().is_some() || matches!(*local, Some(Endpoint::Stream(_))) {
        return Err(Errno::EISCONN);
    }
    if sock.listening.load(Ordering::Relaxed) {
        return Err(Errno::EINVAL);
    }
    let server = ports
        .get(&port)
        .and_then(Weak::upgrade)
        .filter(|s| !Arc::ptr_eq(s, sock))
        .ok_or(Errno::ECONNREFUSED)?;
    let mut listener = server.local.lock();
    let Some(Endpoint::Bound { backlog, pending }) = listener.as_mut() else {
        return Err(Errno::ECONNREFUSED);
    };
    if pending.len() >= *backlog {
        return Err(Errno::ECONNREFUSED);
    }
    let client = if local.is_some() {
        sock.bound_port.load(Ordering::Relaxed) as u16
    } else {
        reserve(&mut ports, sock, 0)?
    };
    let ((rx, tx), (srx, stx)) = fd::socket_pair_endpoints(false, false);
    pending.push_back(Channel {
        peer: client,
        rx: srx,
        tx: stx,
    });
    *local = Some(Endpoint::Stream(Channel { peer: port, rx, tx }));
    sock.connected.store(true, Ordering::Relaxed);
    sock.so_error.store(0, Ordering::Relaxed);
    if sock.nonblocking.load(Ordering::Relaxed) {
        Err(Errno::EINPROGRESS)
    } else {
        Ok(0)
    }
}

pub(super) fn channel(sock: &InetTcp) -> Option<Channel> {
    match sock.local.lock().as_ref()? {
        Endpoint::Stream(c) => Some(c.clone()),
        _ => None,
    }
}

fn wait(sock: &Arc<InetTcp>, nb: bool) -> Result<(), Errno> {
    if nb {
        return Err(Errno::EAGAIN);
    }
    if signal::has_deliverable_current() {
        return Err(Errno::EINTR);
    }
    scheduler::sleep_ticks(1);
    if !tcp_socket_owned(sock) {
        return Err(Errno::EBADF);
    }
    Ok(())
}

impl Channel {
    pub(super) fn read(
        &self,
        sock: &Arc<InetTcp>,
        dst: &mut [u8],
        nb: bool,
        peek: bool,
    ) -> Result<usize, Errno> {
        if dst.is_empty() {
            return Ok(0);
        }
        loop {
            match if peek {
                self.rx.peek(dst)
            } else {
                self.rx.read(dst)
            } {
                PipeReadResult::Data(n) => return Ok(n),
                PipeReadResult::Eof => return Ok(0),
                PipeReadResult::WouldBlock => wait(sock, nb)?,
            }
        }
    }

    pub(super) fn write(&self, sock: &Arc<InetTcp>, data: &[u8], nb: bool) -> Result<usize, Errno> {
        if data.is_empty() {
            return Ok(0);
        }
        loop {
            match self.tx.write(data) {
                PipeWriteResult::Data(n) => return Ok(n),
                PipeWriteResult::TooLarge => return Err(Errno::EMSGSIZE),
                PipeWriteResult::Broken => return Err(Errno::EPIPE),
                PipeWriteResult::WouldBlock => wait(sock, nb)?,
            }
        }
    }
}

/// sockaddr_in: длина на входе ограничивает копию, на выходе всегда полная.
fn write_addr(addr: u64, len: u64, port: u16) -> Result<u64, Errno> {
    check_user_ptr_writable(len, 4)?;
    // SAFETY: доступность четырёх байтов socklen_t проверена выше.
    let cap = unsafe { core::ptr::read_unaligned(len as *const u32) };
    if cap > i32::MAX as u32 {
        return Err(Errno::EINVAL);
    }
    let mut sa = [0u8; 16];
    sa[..2].copy_from_slice(&(AF_INET as u16).to_ne_bytes());
    sa[2..4].copy_from_slice(&port.to_be_bytes());
    sa[4..8].copy_from_slice(&[127, 0, 0, 1]);
    io_sys::copy_out_checked(addr, &sa[..cap.min(16) as usize])?;
    io_sys::copy_out_checked(len, &16u32.to_ne_bytes())?;
    Ok(0)
}

impl InetTcp {
    pub(crate) fn sockname(&self, addr: u64, len: u64, peer: bool) -> Result<u64, Errno> {
        if let Some(handle) = *self.handle.lock() {
            let status = crate::net::tcp_status(handle).ok_or(Errno::ENOTCONN)?;
            if peer && !status.established {
                return Err(Errno::ENOTCONN);
            }
            let ep = if peer { status.remote } else { status.local };
            let cap = super::addr_capacity(addr, len)?.ok_or(Errno::EFAULT)?;
            super::publish_addr(addr, len, cap, Some(ep))?;
            return Ok(0);
        }
        let port = if peer {
            channel(self).ok_or(Errno::ENOTCONN)?.peer
        } else {
            if self.local.lock().is_none() {
                return Err(Errno::EOPNOTSUPP);
            }
            self.bound_port.load(Ordering::Relaxed) as u16
        };
        write_addr(addr, len, port)
    }

    pub(crate) fn accept(self: &Arc<Self>, addr: u64, len: u64, flags: u64) -> Result<u64, Errno> {
        if flags & !(SOCK_NONBLOCK | SOCK_CLOEXEC) != 0 {
            return Err(Errno::EINVAL);
        }
        let stream = loop {
            let candidate = match self.local.lock().as_mut() {
                Some(Endpoint::Bound { backlog, pending }) if *backlog > 0 => pending.pop_front(),
                _ => return Err(Errno::EINVAL),
            };
            if let Some(c) = candidate {
                break c;
            }
            wait(self, self.nonblocking.load(Ordering::Relaxed))?;
        };
        if addr != 0 {
            write_addr(addr, len, stream.peer)?;
        }
        let child = Arc::new(Self::new(flags & SOCK_NONBLOCK != 0));
        child.connected.store(true, Ordering::Relaxed);
        child
            .bound_port
            .store(self.bound_port.load(Ordering::Relaxed), Ordering::Relaxed);
        *child.local.lock() = Some(Endpoint::Stream(stream));
        compat::with_current_compat(|cs| {
            let mut fds = cs.fds.lock();
            let new_fd = fds.alloc_with_flags(
                OpenObject::InetTcp(child),
                fd::O_RDWR | (flags & SOCK_NONBLOCK),
            )?;
            fds.set_cloexec(new_fd, flags & SOCK_CLOEXEC != 0);
            Ok(new_fd as u64)
        })
        .unwrap_or(Err(Errno::EBADF))
    }

    /// Общие биты poll/epoll. Не держим COMPAT_STATES через сетевой стек.
    pub(crate) fn readiness(&self, events: u32) -> u32 {
        const IN: u32 = 1;
        const OUT: u32 = 4;
        const HUP: u32 = 16;
        const RDHUP: u32 = 0x2000;
        match self.local.lock().as_ref() {
            Some(Endpoint::Bound { pending, .. }) => {
                if pending.is_empty() {
                    0
                } else {
                    events & IN
                }
            }
            Some(Endpoint::Stream(c)) => {
                let mut r = 0;
                if c.rx.read_ready() {
                    r |= events & IN;
                }
                if c.tx.write_ready() || c.tx.peer_closed() {
                    r |= events & OUT;
                }
                if c.rx.peer_closed() {
                    r |= events & RDHUP;
                    if c.tx.peer_closed() {
                        r |= HUP;
                    }
                }
                r
            }
            None => {
                let Some(handle) = *self.handle.lock() else {
                    return HUP;
                };
                let Some(s) = crate::net::tcp_status(handle) else {
                    self.so_error.store(111, Ordering::Relaxed);
                    return 8 | HUP;
                };
                // До SYN+ACK сокет ещё не готов принять ClientHello.
                if !s.established {
                    return 0;
                }
                self.connected.store(true, Ordering::Relaxed);
                let mut ready = 0;
                if s.readable {
                    ready |= IN;
                }
                if s.writable {
                    ready |= OUT;
                }
                if s.eof || self.read_shut.load(Ordering::Relaxed) {
                    ready |= IN | RDHUP;
                }
                ready & events
            }
        }
    }
}
