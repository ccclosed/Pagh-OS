//! Чистая маршрутизация «задача → консольная сессия» (host-tested).
//! `flush`, чтение скан-кода, `cwd`) обязан разрешить, чей экземпляр он трогает,
//! Поэтому решение вынесено в чистую функцию над снимком: владельцы сессий

/// Сколько всего консольных сессий поддерживает ядро, включая boot-сессию 0.
pub const MAX_SESSIONS: usize = 4;

/// Индекс boot-сессии: единственная сессия, которая рисует на реальный экран.
pub const BOOT_SESSION: usize = 0;

/// Разрешить, в какую сессию маршрутизировать I/O задачи `pid`.
/// 1. `pid` — собственная задача сессии `s >= 1` (её pid записан владельцем):
///    возвращается `s`. Владелец сильнее привязки: задача сессии не может быть
/// у boot-сессии нет pid-владельца, она существует всегда.
pub fn route(pid: u64, owners: &[u64; MAX_SESSIONS], bind: Option<u64>) -> usize {
    if pid != 0 {
        for (session, owner) in owners.iter().enumerate().skip(1) {
            if *owner != 0 && *owner == pid {
                return session;
            }
        }
    }
    match bind {
        Some(session) if (session as usize) < MAX_SESSIONS => session as usize,
        _ => BOOT_SESSION,
    }
}
