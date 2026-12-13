//! Планирование файловых I/O syscall'ов и эффектные обработчики.
#![allow(dead_code)]

use super::errno::Errno;

/// `whence` для `lseek`: поставить смещение `delta` от начала файла.
pub const SEEK_SET: u32 = 0;
/// `whence` для `lseek`: поставить смещение `delta` от текущего смещения.
pub const SEEK_CUR: u32 = 1;
/// `whence` для `lseek`: поставить смещение `delta` от конца файла.
pub const SEEK_END: u32 = 2;

/// Первые компоненты пути, которые сохраняют корень VFS своей базой.
/// тестируемая единица: `resolve_path` НЕ должен переписывать `/proc/...` в
pub const ROOT_KEEPING_COMPONENTS: [&str; 5] = ["mnt", "dev", "proc", "sys", "tmp"];

/// USB-тома монтируются в корень (`/usb0p1`), а не под `/mnt`: `mount(2)`
fn is_usb_root(component: &str) -> bool {
    component.starts_with("usb")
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
