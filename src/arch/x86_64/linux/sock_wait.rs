//! Чистая политика ожидания блокирующего чтения/записи сокета.
//! витке брался глобальный compat-лок. Теперь ожидание — `sleep_ticks(1)`
//!    ОБЩЕЙ очереди и уменьшаются только при уничтожении конца, а локальный

/// Что делать блокирующему чтению, если очередь не дала данных.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WaitVerdict {
    /// Очередь ещё может продвинуться: уступить CPU и перечитать.
    Continue,
    /// Пишущих концов не осталось — вернуть `Ok(0)` (EOF, как `close` пира).
    Eof,
    /// Читающий конец больше не принадлежит ни одному fd — вернуть `EBADF`.
    Ebadf,
}

/// Решение по двум наблюдаемым фактам.
/// Порядок важен: сначала проверяется владение, потому что оставшийся «пишущий
pub fn wait_verdict(endpoint_referenced: bool, peer_writers: usize) -> WaitVerdict {
    if !endpoint_referenced {
        WaitVerdict::Ebadf
    } else if peer_writers == 0 {
        WaitVerdict::Eof
    } else {
        WaitVerdict::Continue
    }
}

// ─── Ожидание: сон вместо busy-spin и SO_RCVTIMEO ───────────────────────────
// берёт глобальный compat-лок) и `sleep_ticks(1)` (`hlt` до ближайшего тика).
// Блокирующий ввод-вывод обязан спать вторым способом: тик LAPIC — 1 мс

/// Что делать блокирующему ЧТЕНИЮ, у которого очередь ответила `WouldBlock`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReadStep {
    /// Спать до следующего тика и перечитать очередь (не busy-spin).
    Sleep,
    /// `SO_RCVTIMEO` истёк — вернуть `EAGAIN`.
    TimedOut,
    /// Пишущих концов не осталось — `Ok(0)` (EOF, как `close` пира).
    Eof,
    /// Читающий конец больше не принадлежит ни одному fd — `EBADF`.
    Ebadf,
}

/// Что делать блокирующей ЗАПИСИ, у которой очередь полна.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WriteStep {
    /// Спать до следующего тика и переписать.
    Sleep,
    /// `SO_SNDTIMEO` истёк — вернуть `EAGAIN` (Linux: короткая запись/`EAGAIN`).
    TimedOut,
    /// Ни один fd процесса больше не ссылается на пишущий конец — `EBADF`.
    Ebadf,
}

/// Решение для блокирующего чтения: владение очередью, живые писатели и
/// Порядок — тот же, что у [`wait_verdict`] (владение, затем EOF), и таймаут
pub fn read_step(referenced: bool, peer_writers: usize, timed_out: bool) -> ReadStep {
    match wait_verdict(referenced, peer_writers) {
        WaitVerdict::Ebadf => ReadStep::Ebadf,
        WaitVerdict::Eof => ReadStep::Eof,
        WaitVerdict::Continue if timed_out => ReadStep::TimedOut,
        WaitVerdict::Continue => ReadStep::Sleep,
    }
}

/// Решение для блокирующей записи: владение пишущим концом и истёкший таймаут.
/// Порядок: сначала владение (fd закрыли из соседнего потока — ждать больше
pub fn write_step(writer_referenced: bool, timed_out: bool) -> WriteStep {
    match write_verdict(writer_referenced) {
        WriteVerdict::Ebadf => WriteStep::Ebadf,
        WriteVerdict::Continue if timed_out => WriteStep::TimedOut,
        WriteVerdict::Continue => WriteStep::Sleep,
    }
}

/// `struct timeval` из `setsockopt(SO_RCVTIMEO|SO_SNDTIMEO)` → миллисекунды.
/// `tv_usec = 1` обязан остаться ненулевым таймаутом, иначе просьба вызывающего
pub fn timeout_ms_from_timeval(sec: i64, usec: i64) -> Option<u64> {
    if sec < 0 || usec < 0 {
        return None;
    }
    Some(
        (sec as u64)
            .saturating_mul(1000)
            .saturating_add((usec as u64 + 999) / 1000),
    )
}

/// Дедлайн `SO_RCVTIMEO`/`SO_SNDTIMEO` в тиках планировщика.
/// астрономическое переполнение счётчика тиков ожидание не ломает (иначе
pub struct Deadline {
    start: u64,
    span: u64,
}

impl Deadline {
    /// Завести дедлайн по длительности в тиках (`0` — без таймаута).
    pub fn from_ticks(timeout_ticks: u64, now: u64) -> Option<Self> {
        if timeout_ticks == 0 {
            None
        } else {
            Some(Self {
                start: now,
                // Любой ненулевой таймаут — хотя бы один тик, иначе он истёк бы
                span: timeout_ticks.max(1),
            })
        }
    }

    /// Истёк ли таймаут к тику `now`.
    pub fn expired(&self, now: u64) -> bool {
        now.wrapping_sub(self.start) >= self.span
    }
}

// ─── Зеркало для блокирующей ЗАПИСИ ────────────────────────────────────────

/// Что делать блокирующему писателю, если очередь не приняла данные.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WriteVerdict {
    /// Пишущий конец ещё принадлежит таблице fd: уступить CPU и перезаписать.
    Continue,
    /// Ни один fd процесса больше не ссылается на пишущий конец — `EBADF`.
    Ebadf,
}

/// Решение по одному наблюдаемому факту — [`WriteVerdict`].
pub fn write_verdict(writer_referenced: bool) -> WriteVerdict {
    if writer_referenced {
        WriteVerdict::Continue
    } else {
        WriteVerdict::Ebadf
    }
}
