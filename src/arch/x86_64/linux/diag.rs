//! Чистая логика диагностики для слоя совместимости с x86_64-бинарями.
#![allow(dead_code)]

use alloc::collections::BTreeSet;

/// Решить, логировать ли диагностику `-ENOSYS` для номера syscall `nr`, записав
/// контракт [`BTreeSet::insert`] (`true`, когда значение вставлено впервые),
pub fn should_log_nosys(seen: &mut BTreeSet<u64>, nr: u64) -> bool {
    seen.insert(nr)
}

/// Нормализовать запрошенный код выхода процесса к значению, которое Linux
pub fn exit_code_byte(code: u64) -> u8 {
    (code & 0xFF) as u8
}
