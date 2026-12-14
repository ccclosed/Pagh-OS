//! Реестр консольных сессий: чья задача владеет какой консолью.
//! Этот модуль — единственный владелец ответа «чей экран/кольцо/cwd сейчас
//! # Почему атомики, а не один Spinlock
//! брать ещё один лок нельзя (нереентерабельность, инвариант 3).

use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use super::session_route::{self, MAX_SESSIONS};
use crate::sync::spinlock::{Spinlock, SpinlockGuard};

/// PID задачи-владельца каждой сессии. `[0]` не используется: boot-сессия
/// существует всегда и ничьей задачей не «владеет».
static OWNERS: [AtomicU64; MAX_SESSIONS] = [const { AtomicU64::new(0) }; MAX_SESSIONS];

/// Жива ли сессия (её задача запущена). Сбрасывается при завершении задачи.
static LIVE: [AtomicBool; MAX_SESSIONS] = [const { AtomicBool::new(false) }; MAX_SESSIONS];

/// Привязки pid → сессия для compat-детей (`lxrun` в окне).
static BINDS: Spinlock<BTreeMap<u64, u64>> = Spinlock::new(BTreeMap::new());

/// Число привязок — быстрый признак «можно не брать лок».
/// Пока окон нет (обычная boot-консоль), маршрут не берёт ни одного лока: это
static BIND_COUNT: AtomicU32 = AtomicU32::new(0);

/// Консольная сессия текущей задачи: `0` — boot, `>= 1` — окно.
/// лок. Никогда не берёт лок писателя консоли — вызывающие уже могут держать
pub fn current() -> usize {
    let pid = crate::task::scheduler::current_pid_atomic();
    let mut owners = [0u64; MAX_SESSIONS];
    for (slot, owner) in owners.iter_mut().zip(OWNERS.iter()) {
        *slot = owner.load(Ordering::Relaxed);
    }
    let bind = if BIND_COUNT.load(Ordering::Relaxed) == 0 {
        None
    } else {
        BINDS.lock().get(&pid).copied()
    };
    session_route::route(pid, &owners, bind)
}

/// Консольная сессия текущей задачи без блокировки на таблице привязок.
/// где лок уже держится, и ждать его там нельзя. При занятом локе задача
/// теряется, а в окно уходит только вывод самой задачи сессии (её владелец
/// известен из атомика и в локе не нуждается).
pub fn current_try() -> usize {
    let pid = crate::task::scheduler::current_pid_atomic();
    let mut owners = [0u64; MAX_SESSIONS];
    for (slot, owner) in owners.iter_mut().zip(OWNERS.iter()) {
        *slot = owner.load(Ordering::Relaxed);
    }
    let bind = if BIND_COUNT.load(Ordering::Relaxed) == 0 {
        None
    } else {
        BINDS.try_lock().and_then(|binds| binds.get(&pid).copied())
    };
    session_route::route(pid, &owners, bind)
}

/// Записать задачу-владельца сессии (вызывается при её спавне).
pub fn set_owner(session: usize, pid: u64) {
    if session != session_route::BOOT_SESSION && session < MAX_SESSIONS {
        OWNERS[session].store(pid, Ordering::Relaxed);
        LIVE[session].store(true, Ordering::Relaxed);
    }
}

/// pid задачи-владельца сессии (`0` — нет).
pub fn owner(session: usize) -> u64 {
    if session < MAX_SESSIONS {
        OWNERS[session].load(Ordering::Relaxed)
    } else {
        0
    }
}

/// Жива ли сессия: её задача запущена и ещё не вышла.
pub fn live(session: usize) -> bool {
    session != session_route::BOOT_SESSION
        && session < MAX_SESSIONS
        && LIVE[session].load(Ordering::Relaxed)
}

/// Привязать задачу `pid` к сессии (для compat-детей сессии).
pub fn bind(pid: u64, session: usize) {
    let mut binds = BINDS.lock();
    if session == session_route::BOOT_SESSION || session >= MAX_SESSIONS {
        binds.remove(&pid);
    } else {
        binds.insert(pid, session as u64);
    }
    BIND_COUNT.store(binds.len() as u32, Ordering::Relaxed);
}

/// Сессия, к которой привязана задача (`0` — boot-сессия или нет привязки).
pub fn bound_session(pid: u64) -> usize {
    if pid == 0 || BIND_COUNT.load(Ordering::Relaxed) == 0 {
        return session_route::BOOT_SESSION;
    }
    BINDS
        .lock()
        .get(&pid)
        .map(|s| *s as usize)
        .unwrap_or(session_route::BOOT_SESSION)
}

/// Унаследовать привязку родителя fork-ребёнком (`lxrun`-программа сделала
pub fn inherit_bind(child: u64) {
    let session = current();
    if session != session_route::BOOT_SESSION {
        bind(child, session);
    }
}

/// Снять привязку задачи (вызывается на её выходе, чтобы таблица не росла).
pub fn unbind(pid: u64) {
    let mut binds = BINDS.lock();
    if binds.remove(&pid).is_some() {
        BIND_COUNT.store(binds.len() as u32, Ordering::Relaxed);
    }
}

/// Сколько fd устройств **каждой** сессии открыто (`vtfb{N}`, `vtinput{N}`,
static OPEN_FDS: [AtomicU32; MAX_SESSIONS] = [const { AtomicU32::new(0) }; MAX_SESSIONS];

/// PID задачи-клиента, открывшей устройства сессии (`0` — клиентов нет).
static OPEN_CLIENT: [AtomicU64; MAX_SESSIONS] = [const { AtomicU64::new(0) }; MAX_SESSIONS];

/// Сериализует `open`/`close` устройств и завершение сессии. Новый `open`
/// может занять слот только после сброса писателя предыдущей сессии.
static OPEN_LOCK: Spinlock<()> = Spinlock::new(());

/// Сессия, которую должен подхватить следующий [`session_entry`].
static PENDING: AtomicU64 = AtomicU64::new(0);

/// PID клиента, открывшего устройства слота (для focus-latch); `0` — нет.
pub fn open_client(session: usize) -> u64 {
    if session < MAX_SESSIONS {
        OPEN_CLIENT[session].load(Ordering::Relaxed)
    } else {
        0
    }
}

/// Сколько fd устройств конкретной сессии открыто (для диагностики/тестов).
pub fn open_fds(session: usize) -> u32 {
    if session < MAX_SESSIONS {
        OPEN_FDS[session].load(Ordering::Relaxed)
    } else {
        0
    }
}

/// Суммарное число открытых fd всех терминальных сессий (диагностика).
pub fn total_open_fds() -> u32 {
    OPEN_FDS
        .iter()
        .map(|count| count.load(Ordering::Relaxed))
        .sum()
}

/// Результат [`note_open`]: почему `open` устройства сессии удался/нет.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionOpen {
    /// Сессия уже была жива, клиент подключился к ней.
    Attached,
    /// Сессия поднята этим `open` (первый клиент).
    Started,
    /// Сессия уже принадлежит другому живому клиенту — `EBUSY`.
    Busy,
    /// Сессию поднять нельзя (нет фреймбуфера/PMM) — `ENODEV`.
    Unavailable,
}

/// Учесть `open` устройства сессии: поднять сессию, если она ещё не запущена.
/// обязан ответить `ENODEV`, а не отдать fd на мёртвое окно.
pub fn note_open(session: usize) -> SessionOpen {
    note_open_as(session, crate::task::scheduler::current_pid())
}

/// [`note_open`] от имени конкретного процесса.
pub fn note_open_as(session: usize, opener: u64) -> SessionOpen {
    if session == session_route::BOOT_SESSION || session >= MAX_SESSIONS {
        return SessionOpen::Unavailable;
    }
    // `live` + снятие reap — та же гонка, что в #174: клиент закрывает оба
    let _serial = OPEN_LOCK.lock();
    let outcome = if live(session) {
        // Живая сессия с клиентами — не наша: два окна не должны делить
        let client = OPEN_CLIENT[session].load(Ordering::Relaxed);
        if OPEN_FDS[session].load(Ordering::Relaxed) > 0 && client != 0 && client != opener {
            return SessionOpen::Busy;
        }
        clear_reap(session);
        SessionOpen::Attached
    } else {
        if !start(session) {
            return SessionOpen::Unavailable;
        }
        SessionOpen::Started
    };
    clear_reap(session);
    OPEN_CLIENT[session].store(opener, Ordering::Relaxed);
    OPEN_FDS[session].fetch_add(1, Ordering::Relaxed);
    outcome
}

/// Учесть `close` устройства сессии; на последнем — запросить выход.
pub fn note_close(session: usize) {
    if session == session_route::BOOT_SESSION || session >= MAX_SESSIONS {
        return;
    }
    let _serial = OPEN_LOCK.lock();
    let mut cur = OPEN_FDS[session].load(Ordering::Relaxed);
    loop {
        if cur == 0 {
            return;
        }
        match OPEN_FDS[session].compare_exchange_weak(
            cur,
            cur - 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => {
                if cur == 1 {
                    request_reap(session);
                }
                return;
            }
            Err(actual) => cur = actual,
        }
    }
}

/// Поднять сессию: offscreen-консоль плюс задача `shell_main_session`.
fn start(session: usize) -> bool {
    if !crate::drivers::framebuffer::init_session(session) {
        return false;
    }
    clear_reap(session);
    // Новая генерация окна начинает с чистого ввода: недоставленный хвост
    crate::drivers::vt_mouse::reset(session);
    crate::drivers::vtinput::reset_session(session);
    PENDING.store(session as u64, Ordering::Relaxed);
    // Инвариант 6: путь спавна идёт с замаскированными прерываниями — тик не
    // должен увидеть задачу раньше, чем её владелец записан (иначе первый же
    x86_64::instructions::interrupts::without_interrupts(|| {
        let pid = crate::task::scheduler::kernel_thread_spawn_named(session_entry, "shell-term");
        set_owner(session, pid);
    });
    true
}

/// Точка входа задачи сессии: подхватить номер из [`PENDING`] и запустить REPL.
fn session_entry() {
    // Сессию ищем по pid-владельцу: `set_owner` записан спавнером под
    // поэтому гонки двух одновременных спавнов через общий слот нет. `PENDING`
    // остаётся запасным путём для вырожденного случая (владелец не записан).
    let pid = crate::task::scheduler::current_pid();
    let session = (1..MAX_SESSIONS)
        .find(|slot| OWNERS[*slot].load(Ordering::Relaxed) == pid)
        .unwrap_or_else(|| PENDING.load(Ordering::Relaxed) as usize);
    // Владелец записан спавнером под маскированными прерываниями; повторная
    // запись делает задачу владельцем и в вырожденном случае (pid переиспользован
    // спавном и этим моментом, должен остаться в силе.
    set_owner(session, crate::task::scheduler::current_pid());
    crate::shell::shell_main_session(session)
}

/// Запрошен ли reap сессии (последний fd закрыт).
static REAP_REQUESTED: [AtomicBool; MAX_SESSIONS] =
    [const { AtomicBool::new(false) }; MAX_SESSIONS];

/// Попросить сессию завершиться (последний `close` её устройств).
/// Асинхронно убить kernel-поток нельзя: он может держать лок/ресурс в момент
pub fn request_reap(session: usize) {
    if session != session_route::BOOT_SESSION && session < MAX_SESSIONS {
        REAP_REQUESTED[session].store(true, Ordering::Relaxed);
    }
}

/// Снять запрос reap (новая сессия в том же слоте).
pub fn clear_reap(session: usize) {
    if session < MAX_SESSIONS {
        REAP_REQUESTED[session].store(false, Ordering::Relaxed);
    }
}

/// Выход задачи сессии: забыть сессию, погасить её писателя и завершить задачу.
pub fn exit(session: usize) -> ! {
    exit_locked(session, OPEN_LOCK.lock())
}

fn exit_locked(session: usize, serial: SpinlockGuard<'_, ()>) -> ! {
    OPEN_FDS[session].store(0, Ordering::Relaxed);
    // #172: задания, размер окна и foreground-группа — тоже по сессии.
    crate::shell::jobs::clear_session(session);
    crate::drivers::tty::reset_session(session);
    crate::drivers::framebuffer::reset_session(session);
    reset(session);
    // exit_current не возвращается, поэтому освобождаем лок до смены задачи.
    drop(serial);
    crate::task::scheduler::exit_current()
}

/// Проверить запрос reap и, если он есть, выйти (граница цикла shell).
pub fn check_reap(session: usize) {
    if session != session_route::BOOT_SESSION
        && session < MAX_SESSIONS
        && REAP_REQUESTED[session].load(Ordering::Relaxed)
    {
        // Быстрый open мог отменить запрос между первой проверкой и взятием лока.
        let serial = OPEN_LOCK.lock();
        if REAP_REQUESTED[session].load(Ordering::Relaxed) {
            exit_locked(session, serial);
        }
    }
}

/// Забыть сессию: владелец, признак жизни и все её привязки.
/// (контракт `vtfb1`: кадры не возвращаются в PMM, пока отображены).
pub fn reset(session: usize) {
    if session == session_route::BOOT_SESSION || session >= MAX_SESSIONS {
        return;
    }
    // Сброс фокуса в vtinput ещё использует PID клиента этой сессии.
    crate::drivers::vt_mouse::reset(session);
    crate::drivers::vtinput::reset_session(session);
    OPEN_CLIENT[session].store(0, Ordering::Relaxed);
    let mut binds = BINDS.lock();
    binds.retain(|_, s| *s != session as u64);
    BIND_COUNT.store(binds.len() as u32, Ordering::Relaxed);
    OWNERS[session].store(0, Ordering::Relaxed);
    LIVE[session].store(false, Ordering::Relaxed);
}
