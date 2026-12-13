//! Чистая упаковка записей `getdents64`.
#![allow(dead_code)]

use alloc::vec;
use alloc::vec::Vec;

/// Значение `d_type`: неизвестный тип.
pub const DT_UNKNOWN: u8 = 0;
/// Значение `d_type`: каталог.
pub const DT_DIR: u8 = 4;
/// Значение `d_type`: regular-файл.
pub const DT_REG: u8 = 8;

/// Значение `d_type`: символическая ссылка.
pub const DT_LNK: u8 = 10;

/// Фиксированный заголовок `linux_dirent64` перед именем переменной длины:
pub const DIRENT_HEADER: usize = 19;

/// `d_type` для записи каталога по виду узла в VFS.
/// Проверка симлинка идёт первой: `/proc/self/exe` — ссылка, а не каталог, и
#[inline]
pub fn d_type_for(is_directory: bool, is_symlink: bool) -> u8 {
    if is_symlink {
        DT_LNK
    } else if is_directory {
        DT_DIR
    } else {
        DT_REG
    }
}

/// Вычислить `d_reclen`, выровненный на 8, для записи с именем длиной `name_len`
#[inline]
pub fn dirent_reclen(name_len: usize) -> usize {
    (DIRENT_HEADER + name_len + 1 + 7) & !7
}

/// Упаковать одну запись `linux_dirent64` в свежевыделенный, полностью
/// Буфер стартует обнулённым, поэтому байт сразу за именем гарантированно `0`,
pub fn encode_dirent64(d_ino: u64, d_off: i64, d_type: u8, name: &[u8]) -> Vec<u8> {
    let reclen = dirent_reclen(name.len());
    let mut rec = vec![0u8; reclen];
    rec[0..8].copy_from_slice(&d_ino.to_le_bytes());
    rec[8..16].copy_from_slice(&d_off.to_le_bytes());
    rec[16..18].copy_from_slice(&(reclen as u16).to_le_bytes());
    rec[18] = d_type;
    rec[DIRENT_HEADER..DIRENT_HEADER + name.len()].copy_from_slice(name);
    // rec[DIRENT_HEADER + name.len()] остаётся 0 (NUL-терминатор).
    rec
}

/// Прочитать обратно поле `d_reclen` закодированной записи (чистый аксессор для
#[inline]
pub fn record_reclen(rec: &[u8]) -> u16 {
    u16::from_le_bytes([rec[16], rec[17]])
}
