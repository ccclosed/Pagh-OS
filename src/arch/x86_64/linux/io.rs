//! Планирование файловых I/O syscall'ов и эффектные обработчики.
#![allow(dead_code)]

use super::errno::Errno;

/// `whence` для `lseek`: поставить смещение `delta` от начала файла.
pub const SEEK_SET: u32 = 0;
/// `whence` для `lseek`: поставить смещение `delta` от текущего смещения.
pub const SEEK_CUR: u32 = 1;
/// `whence` для `lseek`: поставить смещение `delta` от конца файла.
pub const SEEK_END: u32 = 2;

/// `close_range`: таблица fd должна стать частной для вызывающего потока.
pub const CLOSE_RANGE_UNSHARE: u32 = 1 << 1;
/// `close_range`: выставить `FD_CLOEXEC` вместо немедленного закрытия.
pub const CLOSE_RANGE_CLOEXEC: u32 = 1 << 2;

/// Проверенный диапазон существующих слотов fd и способ его обработки.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloseRange {
    pub fds: core::ops::Range<usize>,
    pub cloexec: bool,
}

/// `first..=last` включителен, но обход ограничен выделенной таблицей.
/// `last == u32::MAX` не переполняется и не заставляет обходить миллиарды fd.
pub fn plan_close_range(
    first: u32,
    last: u32,
    flags: u32,
    capacity: usize,
) -> Result<CloseRange, Errno> {
    if first > last || flags & !(CLOSE_RANGE_UNSHARE | CLOSE_RANGE_CLOEXEC) != 0 {
        return Err(Errno::EINVAL);
    }
    let start = (first as usize).min(capacity);
    let end = (u64::from(last) + 1).min(capacity as u64) as usize;
    Ok(CloseRange {
        fds: start..end,
        cloexec: flags & CLOSE_RANGE_CLOEXEC != 0,
    })
}

/// Первые компоненты пути, которые сохраняют корень VFS своей базой.
/// тестируемая единица: `resolve_path` НЕ должен переписывать `/proc/...` в
pub const ROOT_KEEPING_COMPONENTS: [&str; 5] = ["mnt", "dev", "proc", "sys", "tmp"];

/// USB-тома монтируются в корень (`/usb0p1`), а не под `/mnt`: `mount(2)`.
/// Сохраняем ту же грамматику, что и политика `mount(2)`: `usbN` или `usbNpM`,
/// без ведущих нулей; номер раздела начинается с единицы.
fn is_usb_root(component: &str) -> bool {
    let Some(rest) = component.strip_prefix("usb") else {
        return false;
    };
    let (device, partition) = match rest.split_once('p') {
        Some((device, partition)) => (device, Some(partition)),
        None => (rest, None),
    };
    valid_decimal(device, true) && partition.map_or(true, |part| valid_decimal(part, false))
}

fn valid_decimal(value: &str, allow_zero: bool) -> bool {
    if value.is_empty()
        || !value.bytes().all(|byte| byte.is_ascii_digit())
        || (value.len() > 1 && value.starts_with('0'))
    {
        return false;
    }
    match value.parse::<u32>() {
        Ok(number) => number <= 999_999 && (allow_zero || number != 0),
        Err(_) => false,
    }
}

/// Разрешается ли `abs` (абсолютный нормализованный гостевой путь) от корня
pub fn guest_path_keeps_root(abs: &str) -> bool {
    let first = abs.trim_start_matches('/').split('/').next().unwrap_or("");
    ROOT_KEEPING_COMPONENTS.contains(&first) || is_usb_root(first)
}

/// Спланировать `read` `count` байт со смещения `off` файла длины `size`.
/// значит `new_off == off`) вместо underflow. `off + copied` переполниться не
pub fn plan_read(size: u64, off: u64, count: u64) -> (u64, u64) {
    let copied = core::cmp::min(count, size.saturating_sub(off));
    let new_off = off + copied;
    (copied, new_off)
}

/// Спланировать `lseek` к новому абсолютному смещению.
/// Абсолютное смещение считается в `i128`, чтобы не переполниться на границе
pub fn plan_lseek(whence: u32, cur: u64, size: u64, delta: i64) -> Result<u64, Errno> {
    let base: u64 = match whence {
        SEEK_SET => 0,
        SEEK_CUR => cur,
        SEEK_END => size,
        _ => return Err(Errno::EINVAL),
    };

    let absolute = base as i128 + delta as i128;
    if absolute < 0 || absolute > u64::MAX as i128 {
        return Err(Errno::EINVAL);
    }
    Ok(absolute as u64)
}
