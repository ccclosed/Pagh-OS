//! Помощники уровня устройства, общие для boot-пути и shell-меню `disk`.

use crate::drivers::block::{plan_read_chunk, validate_byte_range};
use crate::fs::FsError;

/// Читает ровно `dst.len()` байт с произвольного байтового смещения.
///
/// Публичный `BlockDevice` остаётся секторным (512 байт), поэтому неполные
/// сектора читаются через один фиксированный scratch-буфер на стеке. Буфер не
/// зависит от размера запроса; переполнения смещений и известной ёмкости дают
/// обычную ошибку файловой системы, а короткая передача не принимается.
pub fn read_bytes(
    dev: &dyn crate::drivers::BlockDevice,
    offset: u64,
    dst: &mut [u8],
) -> Result<(), crate::fs::FsError> {
    let end = validate_byte_range(dev.geometry(), dev.is_dead(), offset, dst.len())
        .map_err(|_| FsError::IoError)?;
    if dst.is_empty() {
        return Ok(());
    }

    let mut scratch = [0u8; crate::drivers::block::LEGACY_SECTOR_SIZE];
    let mut cursor = offset;
    let mut dst_offset = 0usize;
    while cursor < end {
        let remaining = dst.len().checked_sub(dst_offset).ok_or(FsError::IoError)?;
        let chunk = plan_read_chunk(cursor, remaining).map_err(|_| FsError::IoError)?;
        dev.read_exact(chunk.sector, &mut scratch)
            .map_err(|_| FsError::IoError)?;
        let scratch_end = chunk
            .sector_offset
            .checked_add(chunk.byte_len)
            .ok_or(FsError::IoError)?;
        let dst_end = dst_offset
            .checked_add(chunk.byte_len)
            .ok_or(FsError::IoError)?;
        dst[dst_offset..dst_end].copy_from_slice(&scratch[chunk.sector_offset..scratch_end]);
        let byte_len = u64::try_from(chunk.byte_len).map_err(|_| FsError::IoError)?;
        cursor = cursor.checked_add(byte_len).ok_or(FsError::IoError)?;
        dst_offset = dst_end;
    }
    if dst_offset != dst.len() {
        return Err(FsError::IoError);
    }
    Ok(())
}

/// Наибольшее смещение в байтах, которое осматривает зонд.
/// Один MiB — минимальное окно, вмещающее всё, что должен распознать
const PROBE_LIMIT: u64 = 1024 * 1024;

/// Шаг зонда в байтах: один блок ФС (8 секторов устройства).
const PROBE_CHUNK: u64 = 4096;

/// Классифицирует первый MiB `dev` для [`crate::fs::format_policy`].
pub fn probe_boot_area(dev: &dyn crate::drivers::BlockDevice) -> crate::fs::format_policy::Probe {
    use crate::fs::format_policy::Probe;

    const SECTORS_PER_CHUNK: u64 = PROBE_CHUNK / 512;
    let mut buf = alloc::vec![0u8; PROBE_CHUNK as usize];
    let mut probe = match dev.read_exact(0, &mut buf) {
        Ok(_) => Probe::new(&buf),
        Err(_) => return Probe::unreadable(),
    };
    let mut sector = SECTORS_PER_CHUNK;
    while !probe.is_decided() {
        let Some(byte_offset) = sector.checked_mul(512) else {
            break;
        };
        if byte_offset >= PROBE_LIMIT {
            break;
        }
        match dev.read_exact(sector, &mut buf) {
            Ok(_) => probe.feed(&buf),
            Err(_) => return Probe::unreadable(),
        }
        let Some(next) = sector.checked_add(SECTORS_PER_CHUNK) else {
            break;
        };
        sector = next;
    }
    probe
}
