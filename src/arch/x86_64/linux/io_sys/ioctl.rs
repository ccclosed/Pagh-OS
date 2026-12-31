//! Диспетчер ioctl и обработчики консоли, терминалов и framebuffer.

use super::*;
use crate::arch::x86_64::linux::tty;
use tty::{TIOCGPGRP, TIOCSPGRP, TOSTOP};

/// `ioctl` (16): маршрутизация запросов к устройствам и терминалам.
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
    if request == tty::TIOCGWINSZ {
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
    match tty::winsize_request(request) {
        Some(tty::WinsizeRequest::Get) => {
            check_user_ptr_writable(arg, tty::WINSIZE_SIZE as u64)?;
            let ws = crate::drivers::tty::winsize_for(session);
            copy_out(arg, &tty::encode_winsize(&ws))?;
            Ok(0)
        }
        Some(tty::WinsizeRequest::Set) => {
            // `copy_in` проверяет диапазон и отображаемость страниц (precondition
            let raw = copy_in(arg, tty::WINSIZE_SIZE as u64)?;
            let ws = tty::decode_winsize(&raw).ok_or(Errno::EINVAL)?;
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
    if tty::winsize_request(request).is_some() {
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
            let target = tty::decode_pgrp_arg(raw)?;
            let live = !compat::group_pids(target).is_empty();
            tty::may_set_foreground(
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
