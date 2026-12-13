//! Чистый учёт ссылок на адресное пространство (CR3) для решений о сносе.
//! проснётся, — use-after-free таблиц страниц, и каждая страница таблиц, которую
//! обязан consult ВСЕ:
//!     более поздний тик. Их CR3 ещё во владении и будет освобождён reaper'ом,

#![allow(dead_code)]

/// Одна регистрация живой задачи: её pid и физический PML4, на котором она работает.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AsRef {
    /// Идентификатор задачи.
    pub pid: u64,
    /// Физический адрес пользовательского PML4 задачи (`Tcb::cr3`).
    pub cr3: u64,
}

/// В каком реестре планировщика найдена блокирующая ссылка. Сообщается в
/// строке лога, объясняющей, почему адресное пространство не освободили.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Registry {
    /// Ready-очередь (включая кооперативно блокированные syscall'ы).
    Ready,
    /// `STOPPED_TASKS` (фреймы, припаркованные SIGSTOP/SIGTSTP).
    Stopped,
    /// `PENDING_REAPS` (сняты, ещё не собраны).
    PendingReap,
}

impl Registry {
    /// Короткое имя для строк лога ядра.
    pub fn name(self) -> &'static str {
        match self {
            Registry::Ready => "ready",
            Registry::Stopped => "stopped",
            Registry::PendingReap => "pending-reap",
        }
    }
}

/// Первая регистрация в снимке ОДНОГО реестра, которая ссылается на `cr3` и не
/// один реестр, но reaper ЕСТЬ в `PENDING_REAPS` со своим pid и не должен
pub fn referencing_pid<I>(cr3: u64, exclude_pid: u64, tasks: I) -> Option<u64>
where
    I: IntoIterator<Item = AsRef>,
{
    tasks
        .into_iter()
        .find(|t| t.pid != exclude_pid && t.cr3 == cr3)
        .map(|t| t.pid)
}

/// Полная политика сноса по снимкам всех трёх реестров: первая задача (и реестр,
/// захвата их локов ядром (`READY_QUEUE` → `STOPPED_TASKS` → `PENDING_REAPS`);
/// ядро применяет [`referencing_pid`] по одному локу за раз, а эта
pub fn referenced_by(
    cr3: u64,
    exclude_pid: u64,
    ready: &[AsRef],
    stopped: &[AsRef],
    pending: &[AsRef],
) -> Option<(u64, Registry)> {
    for (tasks, registry) in [
        (ready, Registry::Ready),
        (stopped, Registry::Stopped),
        (pending, Registry::PendingReap),
    ] {
        if let Some(pid) = referencing_pid(cr3, exclude_pid, tasks.iter().copied()) {
            return Some((pid, registry));
        }
    }
    None
}
