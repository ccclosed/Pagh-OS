//! Векторный ввод-вывод Linux x86_64. Записи пользователя нельзя держать
//! заимствованными через блокирующую операцию с предыдущим буфером.

use super::{
    check_user_ptr, console_write, copy_in, resolve_fd, set_fd_offset, sys_pread64, sys_pwrite64,
    sys_read, write_errno, write_pipe, Errno, Resolved, COUNT_MAX,
};
use crate::arch::x86_64::linux::{cmsg, inet_sock, mem_sys, tty};

/// Сначала проверить весь массив, затем перечитать каждую пару перед I/O.
/// Нулевое число записей не требует валидного указателя или открытого fd.
fn entries(iov: u64, count: u64) -> Result<impl Iterator<Item = Result<(u64, u64), Errno>>, Errno> {
    const SIZE: u64 = cmsg::IOV_SIZE as u64;
    if count > cmsg::IOV_MAX as u64 {
        return Err(Errno::EINVAL);
    }
    if count != 0 {
        mem_sys::populate_user_in(iov, count * SIZE)?;
        check_user_ptr(iov, count * SIZE)?;
    }
    Ok((0..count).map(move |i| {
        let ptr = iov + i * SIZE;
        check_user_ptr(ptr, SIZE)?;
        // SAFETY: проверены оба u64. На одном CPU между проверкой и чтением
        // нет блокирующих вызовов. Выравнивание массива не требуется.
        let [base, len] = unsafe { (ptr as *const [u64; 2]).read_unaligned() };
        Ok((base, len))
    }))
}

/// Для позиционных операций смещение увеличивается на фактическое число байт.
/// Короткое чтение или запись завершает вектор, пустой буфер пропускается.
fn transfer(
    iov: u64,
    count: u64,
    mut perform: impl FnMut(u64, u64, u64) -> Result<u64, Errno>,
) -> Result<u64, Errno> {
    let mut total = 0;
    for entry in entries(iov, count)? {
        let (base, len) = entry?;
        if len != 0 {
            let n = perform(base, len, total)?;
            total += n;
            if n < len {
                break;
            }
        }
    }
    Ok(total)
}

pub fn sys_readv(fd: u64, iov: u64, count: u64) -> Result<u64, Errno> {
    transfer(iov, count, |base, len, _| sys_read(fd, base, len))
}

pub fn sys_preadv(fd: u64, iov: u64, count: u64, offset: u64) -> Result<u64, Errno> {
    transfer(iov, count, |base, len, total| {
        sys_pread64(fd, base, len, offset + total)
    })
}

pub fn sys_pwritev(fd: u64, iov: u64, count: u64, offset: u64) -> Result<u64, Errno> {
    transfer(iov, count, |base, len, total| {
        sys_pwrite64(fd, base, len, offset + total)
    })
}

/// `writev` фиксирует цель один раз и публикует файловое смещение в конце.
pub fn sys_writev(fd: u64, iov: u64, count: u64) -> Result<u64, Errno> {
    if count == 0 {
        return Ok(0);
    }
    let entries = entries(iov, count)?;
    let target = resolve_fd(fd as u32).ok_or(Errno::EBADF)?;
    match target {
        Resolved::Stdin | Resolved::PipeRead(_) => return Err(Errno::EBADF),
        Resolved::Dir => return Err(Errno::EISDIR),
        Resolved::Eventfd { .. } | Resolved::Epoll => return Err(Errno::EINVAL),
        _ => {}
    }

    let mut total = 0;
    for entry in entries {
        let (base, len) = entry?;
        if len == 0 {
            continue;
        }
        if len > COUNT_MAX && !matches!(target, Resolved::InetTcp(_)) {
            return Err(Errno::EINVAL);
        }
        mem_sys::populate_user_in(base, len)?;
        check_user_ptr(base, len)?;
        let data = copy_in(base, len)?;
        let n = match &target {
            Resolved::Console => {
                crate::drivers::tty::check_access(tty::TtyAccess::Write)?;
                console_write(&data);
                len
            }
            Resolved::PipeWrite(tx) | Resolved::Socket { tx, .. } => write_pipe(tx, &data)? as u64,
            Resolved::InetTcp(_) => inet_sock::tcp_write(fd, &data)? as u64,
            Resolved::File { node, offset } => {
                // Сохранить прежнюю семантику файлов: продолжить после короткой записи.
                total += node.write(offset + total, &data).map_err(write_errno)? as u64;
                continue;
            }
            _ => return Err(Errno::EINVAL),
        };
        total += n;
        if n < len {
            break;
        }
    }
    if let Resolved::File { offset, .. } = target {
        set_fd_offset(fd as u32, offset + total);
    }
    Ok(total)
}
