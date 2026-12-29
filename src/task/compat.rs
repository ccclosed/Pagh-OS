//! Состояние совместимости на `Compat_Process` (design "Compat_Process additions").
#![allow(dead_code)]

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::{String, ToString};
use alloc::sync::Arc;

use alloc::vec::Vec;

use crate::arch::x86_64::linux::compat_guard::CompatEntry;
use crate::arch::x86_64::linux::cred::Creds;
use crate::arch::x86_64::linux::mem::VmRegionSet;
use crate::arch::x86_64::linux::signal_frame::{
    flush_cont_bits, flush_stop_bits, sigbit, SigAltStack, SignalAction, SIGNAL_COUNT,
};
use crate::ipc::window::RangeAllocator;
use crate::memory::layout::{IPC_WINDOW_BASE, IPC_WINDOW_END};
use crate::sync::spinlock::Spinlock;
use crate::vfs::elf::LoadSegment;

use super::fd::FdTable;

/// Всё состояние совместимости с Linux, привязанное к `Compat_Process`.
#[derive(Clone)]
pub struct CompatState {
    /// Таблица разделяется только при CLONE_FILES. Порядок локов:
    /// COMPAT_STATES -> fds; ни один из них не держится через I/O/yield.
    pub fds: Arc<Spinlock<FdTable>>,
    /// Program break + учёт регионов анонимных `mmap`.
    pub vm: Arc<Spinlock<VmRegionSet>>,
    /// Физический адрес PML4, на котором исполняется процесс (`0` — слот не
    pub pml4: u64,
    /// Аллокатор VA под временные отображения клиентских страниц серверу
    pub ipc_window: Arc<Spinlock<RangeAllocator>>,
    /// `FS.base`, задаётся через `arch_prctl(ARCH_SET_FS)` (R2.9).
    pub fs_base: u64,
    /// Thread id, сообщённый `set_tid_address` (R2.10).
    pub tid: u64,
    /// Id родительского процесса для getppid/wait4.
    pub ppid: u64,
    /// Id процесса, общий для всех потоков группы.
    pub tgid: u64,
    /// Id группы процессов (Linux `pgid`), независимый от группы потоков.
    pub pgid: u64,
    /// Передан ли процессу шеллом управляющий терминал как JOB'у (`lxrun` /
    pub tty_job: bool,
    /// Адрес, очищаемый и будимый futex'ом при выходе потока.
    pub clear_child_tid: u64,
    /// Создаёт ли выход зомби, видимого для wait4.
    pub waitable: bool,
    /// Голова списка robust-futex Linux и размер ABI-структуры.
    pub robust_head: u64,
    pub robust_len: u64,
    /// Текущий рабочий каталог процесса в *ядерной* форме пути (свежий процесс
    /// относительно него, поэтому хранимое значение обязано быть ядерным путём,
    pub cwd: String,
    /// Уже залогированные неподдерживаемые номера syscall'ов, чтобы диагностика
    pub nosys_logged: BTreeSet<u64>,
    /// Находится ли управляющий tty в raw-режиме (ICANON снят через TCSETS).
    pub raw_mode: bool,
    /// Эхо-печатает ли управляющий tty введённые символы (ECHO в c_lflag).
    pub echo: bool,
    /// Нормализованный код выхода (младший байт запрошенного кода) после
    pub exit_code: Option<u8>,
    /// Абсолютный путь VFS exec'нутого образа, сообщаемый через
    pub exe_path: String,
    /// `/proc/self/cmdline`: argv процесса, каждый аргумент с NUL на конце
    pub cmdline: Vec<u8>,
    /// Отображённые `PT_LOAD` сегменты исполняемого файла для `/proc/self/maps`.
    pub image_segments: Vec<LoadSegment>,
    /// `st_ino` узла VFS исполняемого файла, как его сообщает `stat(2)`. Файл
    pub image_ino: u64,
    /// Отображённые `PT_LOAD` сегменты ELF-интерпретатора (пусто для статических образов).
    pub interp_segments: Vec<LoadSegment>,
    /// `st_ino` узла VFS интерпретатора (0 для статических образов) для
    pub interp_ino: u64,
    /// Путь ELF-интерпретатора, если он загружался (для `/proc/self/maps`).
    pub interp_path: String,
    /// Что было на fd 0/1/2 НА МОМЕНТ execve (после вычистки close-on-exec).
    pub exec_stdio: [&'static str; 3],
    /// Переопределения rlimit на процесс из `prlimit64`/`setrlimit`
    pub rlimits: BTreeMap<u64, (u64, u64)>,
    /// Маска создания режима файлов процесса (`umask(2)`); применяется к битам
    pub umask: u32,
    /// Креденшелы процесса (real/effective/saved id пользователя и группы).
    pub creds: Creds,
    /// Переопределения битов прав по идентичности inode VFS (`fs_ino` или
    pub mode_overrides: BTreeMap<u64, u32>,
    /// Общая таблица диспозиций сигналов (`sigaction`). В `Arc`, чтобы клоны
    pub sig: Arc<Spinlock<SignalTable>>,
    /// Битсет ожидающих сигналов потока (в Linux pending-сигналы принадлежат
    pub sig_pending: u64,
    /// Маска заблокированных сигналов потока (`rt_sigprocmask`). Биты
    pub sig_blocked: u64,
    /// Исходная маска для rt_sigreturn после sigsuspend.
    pub suspend_mask: Option<u64>,
    /// Альтернативный стек сигналов, зарегистрированный `sigaltstack(2)`.
    pub sig_altstack: SigAltStack,
    /// Ставится, когда процесс замечен входящим в syscall через гейт `int 0x80`
    /// (`linux::INT80_ENTRY`). Инвариант 2 из AGENTS.md запрещает такой вход для
    pub int80_entry: bool,
    /// Сообщён ли уже отказ доставки при входе через int80 для этого процесса
    pub int80_refused_logged: bool,
}

/// Таблица диспозиций, общая для группы потоков.
#[derive(Clone)]
pub struct SignalTable {
    /// Диспозиция сигналов 1..=64 (индекс `sig - 1`); при создании процесса все
    pub handlers: [SignalAction; SIGNAL_COUNT],
}

impl CompatState {
    /// Построить начальное compat-состояние свежезапущенного Linux-бинаря:
    pub fn new(fds: FdTable, vm: Arc<Spinlock<VmRegionSet>>, tid: u64) -> Self {
        Self::new_with_parent(fds, vm, tid, 1)
    }
    pub fn new_with_parent(
        fds: FdTable,
        vm: Arc<Spinlock<VmRegionSet>>,
        tid: u64,
        ppid: u64,
    ) -> Self {
        Self {
            fds: Arc::new(Spinlock::new(fds)),
            vm,
            pml4: 0,
            ipc_window: Arc::new(Spinlock::new(
                RangeAllocator::new(IPC_WINDOW_BASE, IPC_WINDOW_END)
                    .expect("IPC window is non-empty"),
            )),
            fs_base: 0,
            tid,
            ppid,
            tgid: tid,
            pgid: tid,
            tty_job: false,
            clear_child_tid: 0,
            waitable: true,
            robust_head: 0,
            robust_len: 0,
            cwd: "/mnt".to_string(),
            nosys_logged: BTreeSet::new(),
            raw_mode: false,
            echo: true,
            exit_code: None,
            exe_path: String::new(),
            cmdline: Vec::new(),
            image_segments: Vec::new(),
            image_ino: 0,
            interp_segments: Vec::new(),
            interp_ino: 0,
            interp_path: String::new(),
            exec_stdio: ["?", "?", "?"],
            rlimits: BTreeMap::new(),
            umask: 0o022,
            creds: Creds::ROOT,
            mode_overrides: BTreeMap::new(),
            sig: Arc::new(Spinlock::new(SignalTable {
                handlers: [SignalAction::default(); SIGNAL_COUNT],
            })),
            sig_pending: 0,
            sig_blocked: 0,
            suspend_mask: None,
            sig_altstack: SigAltStack::default(),
            int80_entry: false,
            int80_refused_logged: false,
        }
    }
}

// ─── реестр CompatState текущего процесса ────────────────────────────────────
// `nosys_logged`). Поле в транзиентном `Tcb` поэтому не может владеть этим

/// Авторитетный реестр [`CompatState`] по pid.
/// НЕ должны держать этот лок через операции, блокирующиеся в ожидании
/// локом, отпускают его, выполняют блокирующую работу, затем ненадолго берут
static COMPAT_STATES: Spinlock<BTreeMap<u64, CompatState>> = Spinlock::new(BTreeMap::new());
static EXITED_CHILDREN: Spinlock<BTreeMap<(u64, u64), u8>> = Spinlock::new(BTreeMap::new());

/// Зарегистрировать `state` как [`CompatState`] процесса `pid`, заменив прежнюю
pub fn install_compat(pid: u64, state: CompatState) {
    COMPAT_STATES.lock().insert(pid, state);
}

/// Удалить и вернуть [`CompatState`] процесса `pid`, если он есть. Вызывается
pub fn current_addr_in_writable_mmap(addr: u64) -> bool {
    with_current_compat(|cs| {
        cs.vm
            .lock()
            .mmaps
            .iter()
            .any(|m| addr >= m.base && addr < m.base + m.pages * 4096 && m.writable)
    })
    .unwrap_or(false)
}

pub fn compat_is_raw(pid: u64) -> bool {
    COMPAT_STATES
        .lock()
        .get(&pid)
        .map(|cs| cs.raw_mode)
        .unwrap_or(false)
}

pub fn remove_compat(pid: u64) -> Option<CompatState> {
    let state = COMPAT_STATES.lock().remove(&pid);
    // exit_group может снять чужой поток прямо из ожидания F_SETLKW.
    crate::arch::x86_64::linux::lock_sys::cancel_wait(pid);
    state
}

/// Опубликованное адресное пространство compat-процесса `pid` (гибридный IPC, S3).
/// «адресного пространства клиента нет»: `capture_user`/`page_flags_in` обязаны
/// Лок реестра держится только на чтение поля: обход чужого PML4 и любой
/// пиннинг страниц идут уже без него (инвариант 4 AGENTS.md).
pub fn compat_pml4(pid: u64) -> Option<u64> {
    let raw = COMPAT_STATES.lock().get(&pid)?.pml4;
    let pml4 = super::space::published(raw)?;
    if pml4 == crate::memory::vmm::kernel_pml4_phys() {
        return None;
    }
    Some(pml4)
}
/// Существует ли ещё compat-процесс/поток с этим pid (используется foreground-
pub fn compat_exists(pid: u64) -> bool {
    COMPAT_STATES.lock().contains_key(&pid)
}

/// [`compat_exists`] для kill-путей обработчиков исключений: не входит в реестр,
/// если его лок уже удерживает ЭТО ядро.
/// Контракт `with_current_compat`: замыкание исполняется только когда у текущего
/// `COMPAT_STATES.lock()` с уже снятым IF → вечный спин (F-r4-arch-1).
pub fn compat_exists_for_exit(pid: u64) -> bool {
    if compat_lock_held() {
        true
    } else {
        compat_exists(pid)
    }
}

/// Аварийно отпустить [`COMPAT_STATES`], удержанный прерванным замыканием
/// Вызывающий обязан затем завершить текущую задачу через
/// реестра. Возвращает `false`, когда лок не удерживался (обычный kill-путь).
/// Отпускает лок только НАСТОЯЩИЙ владелец учёта. Вытесненная задача может
pub fn abandon_held_registry() -> bool {
    let pid = super::scheduler::current_pid();
    if !COMPAT_ENTRY.abandon(pid) {
        return false;
    }
    // SAFETY: прерванный кадр задачи (владелец guard'а) не будет возобновлён:
    // обработчик исключения немедленно завершает задачу через exit_current, а
    // её стек ядра освобождает reaper. Глубже вложенных удержаний
    // COMPAT_STATES не бывает (лок нереентерабелен и берётся только здесь).
    unsafe {
        COMPAT_STATES.force_unlock();
    }
    crate::error!(
        "[COMPAT] abandoned COMPAT_STATES held by interrupted with_current_compat (exit recovery)"
    );
    true
}
/// Уведомить `parent`, что `child` сменил состояние, как SIGCHLD в Linux.
/// сигнал. Вызов идёт после отпускания локов реестра, поэтому `send_signal` может
fn notify_parent_sigchld(parent: u64) {
    if parent == 0 {
        return;
    }
    let _ = crate::arch::x86_64::linux::signal::send_signal(
        parent,
        crate::arch::x86_64::linux::signal_frame::SIGCHLD,
    );
}

pub fn finish_compat_exit(pid: u64) {
    // Ребёнок больше не принадлежит консольной сессии: привязка pid → сессия
    crate::drivers::session::unbind(pid);
    // Один CPU: удаление живого ребёнка и публикация статуса — один переход
    // без вытеснения. Иначе wait4 между ними вернёт ложный ECHILD, после
    // которого EXITED_CHILDREN навсегда сохранит не собранный родителем статус.
    let state = crate::arch::cpu::without_interrupts(|| {
        let state = remove_compat(pid)?;
        if state.waitable && state.ppid != 0 {
            EXITED_CHILDREN
                .lock()
                .insert((state.ppid, pid), state.exit_code.unwrap_or(0));
        }
        // Выход ПЕРЕКРЫВАЕТ любой ожидающий отчёт о stop/continue для этого
        // ребёнка: следующий `wait4` родителя должен увидеть выход, а не
        clear_child_state_events(state.ppid, pid);
        Some(state)
    });
    // Уведомление и Drop fd/VM могут делать существенно больше работы:
    // ни лок реестра, ни дополнительная маскировка IF на них не распространяются.
    if let Some(state) = state.filter(|s| s.waitable) {
        notify_parent_sigchld(state.ppid);
    }
}
/// Потребить один ожидающий сигнал по `mask` для signalfd.
pub fn take_signalfd_signal(mask: u64) -> Option<u64> {
    let mut states = COMPAT_STATES.lock();
    let state = states.get_mut(&crate::task::scheduler::current_pid())?;
    let matching = state.sig_pending & mask & !state.sig_blocked;
    if matching == 0 {
        return None;
    }
    let signal = matching.trailing_zeros() as u64 + 1;
    state.sig_pending &= !(1u64 << (signal - 1));
    Some(signal)
}

/// Читаем ли signalfd с `mask` прямо сейчас.
/// ОБЯЗАН вызываться без удержания `COMPAT_STATES`. `with_current_compat`
/// проверка готовности fd под локом), должен читать `cs.sig_pending`/
pub fn signalfd_readable(mask: u64) -> bool {
    debug_assert!(
        !compat_lock_held(),
        "signalfd_readable re-entered COMPAT_STATES (non-reentrant spinlock)"
    );
    with_current_compat(|cs| cs.sig_pending & mask & !cs.sig_blocked != 0).unwrap_or(false)
}

pub fn current_ppid() -> u64 {
    with_current_compat(|s| s.ppid).unwrap_or(1)
}
fn child_matches(wanted: i64, child: u64) -> bool {
    wanted == -1 || (wanted > 0 && child == wanted as u64)
}
pub fn reap_child(parent: u64, wanted: i64) -> Option<(u64, u8)> {
    let mut z = EXITED_CHILDREN.lock();
    let k = z
        .keys()
        .find(|(p, c)| *p == parent && child_matches(wanted, *c))
        .copied()?;
    z.remove(&k).map(|v| (k.1, v))
}
pub fn has_child(parent: u64, wanted: i64) -> bool {
    if COMPAT_STATES
        .lock()
        .iter()
        .any(|(p, s)| s.waitable && s.ppid == parent && child_matches(wanted, *p))
    {
        return true;
    }
    EXITED_CHILDREN
        .lock()
        .keys()
        .any(|(p, c)| *p == parent && child_matches(wanted, *c))
}

// ─── события stop/continue детей (`wait4` WUNTRACED / WCONTINUED) ────────────
// Порядок локов для всех четырёх хелперов ниже: STOPPED_CHILDREN, затем

/// Дети в состоянии остановки: `(parent, child) -> сигнал остановки`.
static STOPPED_CHILDREN: Spinlock<BTreeMap<(u64, u64), u8>> = Spinlock::new(BTreeMap::new());
/// Дети, возобновлённые `SIGCONT` после последнего запроса родителя: `(parent, child)`.
static CONTINUED_CHILDREN: Spinlock<BTreeSet<(u64, u64)>> = Spinlock::new(BTreeSet::new());

/// Родитель, которому принадлежит отчёт stop/continue (`None`, когда у ребёнка
fn reporting_parent(child: u64) -> Option<u64> {
    COMPAT_STATES
        .lock()
        .get(&child)
        .filter(|cs| cs.waitable && cs.ppid != 0)
        .map(|cs| cs.ppid)
}

/// Записать, что `child` остановился по `sig`: следующий `wait4(WUNTRACED)`
pub fn note_child_stopped(child: u64, sig: u64) {
    let Some(parent) = reporting_parent(child) else {
        return;
    };
    STOPPED_CHILDREN.lock().insert((parent, child), sig as u8);
    CONTINUED_CHILDREN.lock().remove(&(parent, child));
    notify_parent_sigchld(parent);
}

/// Записать, что `child` возобновлён: следующий `wait4(WCONTINUED)` родителя
pub fn note_child_continued(child: u64) {
    let Some(parent) = reporting_parent(child) else {
        return;
    };
    STOPPED_CHILDREN.lock().remove(&(parent, child));
    CONTINUED_CHILDREN.lock().insert((parent, child));
    notify_parent_sigchld(parent);
}

/// Убрать все ожидающие отчёты stop/continue для `(parent, child)`: ребёнок
fn clear_child_state_events(parent: u64, child: u64) {
    STOPPED_CHILDREN.lock().remove(&(parent, child));
    CONTINUED_CHILDREN.lock().remove(&(parent, child));
}

/// Извлечь один ожидающий отчёт об остановке для `parent`, подходящий под
pub fn reap_child_stop(parent: u64, wanted: i64) -> Option<(u64, u8)> {
    let mut m = STOPPED_CHILDREN.lock();
    let k = m
        .keys()
        .find(|(p, c)| *p == parent && child_matches(wanted, *c))
        .copied()?;
    m.remove(&k).map(|sig| (k.1, sig))
}

/// Извлечь один ожидающий отчёт о продолжении для `parent`, подходящий под
pub fn reap_child_continued(parent: u64, wanted: i64) -> Option<u64> {
    let mut s = CONTINUED_CHILDREN.lock();
    let k = s
        .iter()
        .find(|(p, c)| *p == parent && child_matches(wanted, *c))
        .copied()?;
    s.remove(&k);
    Some(k.1)
}

/// Сообщается ли `child` сейчас как остановленный (по реестру событий)?
pub fn child_is_stopped(child: u64) -> bool {
    STOPPED_CHILDREN.lock().keys().any(|(_, c)| *c == child)
}

// ─── правка pending-битов для магии stop/continue ───────────────────────────

/// Снять все ожидающие биты класса остановки у `pid` (это делает генерация
pub fn clear_stop_pending(pid: u64) -> bool {
    COMPAT_STATES
        .lock()
        .get_mut(&pid)
        .map(|cs| cs.sig_pending = flush_stop_bits(cs.sig_pending))
        .is_some()
}

/// Снять ожидающий бит `SIGCONT` у `pid` (это делает генерация stop-сигнала).
pub fn clear_cont_pending(pid: u64) -> bool {
    COMPAT_STATES
        .lock()
        .get_mut(&pid)
        .map(|cs| cs.sig_pending = flush_cont_bits(cs.sig_pending))
        .is_some()
}

/// Битсет ожидающих сигналов `pid` (диагностика + in-QEMU тесты).
pub fn pending_of(pid: u64) -> u64 {
    COMPAT_STATES
        .lock()
        .get(&pid)
        .map(|cs| cs.sig_pending)
        .unwrap_or(0)
}

/// Клонировать compat-состояние текущего процесса для нового потока `child`.
pub fn clone_current_compat(
    child: u64,
    tls: Option<u64>,
    clear_child_tid: u64,
    active_pml4: u64,
) -> bool {
    clone_current_compat_with_files(child, tls, clear_child_tid, active_pml4, true)
}

/// clone(CLONE_VM): память общая, но таблица fd общая только с CLONE_FILES.
pub fn clone_current_compat_with_files(
    child: u64,
    tls: Option<u64>,
    clear_child_tid: u64,
    active_pml4: u64,
    share_files: bool,
) -> bool {
    let parent = super::scheduler::current_pid();
    let mut states = COMPAT_STATES.lock();
    let Some(mut child_state) = states.get(&parent).cloned() else {
        return false;
    };
    let Some(child_space) = super::space::thread_shared(child_state.pml4, active_pml4) else {
        return false;
    };
    // Общий PML4 потока: тот же адрес, что у родителя, и (когда родитель
    child_state.pml4 = child_space;
    // Linux clone(CLONE_VM) без CLONE_VFORK отключает altstack: иначе
    // одновременно доставленные сигналы пишут один и тот же rt_sigframe.
    child_state.sig_altstack = SigAltStack::default();
    if !share_files {
        let copied = child_state.fds.lock().clone();
        child_state.fds = Arc::new(Spinlock::new(copied));
    }
    child_state.tid = child;

    child_state.ppid = parent;
    child_state.waitable = false;
    child_state.clear_child_tid = clear_child_tid;
    child_state.exit_code = None;
    // У нового потока нет сигналов в очереди (в Linux pending-набор ребёнка
    child_state.sig_pending = 0;
    // Входной путь у каждого потока свой: его определяет первый syscall нового потока.
    child_state.int80_entry = false;
    child_state.int80_refused_logged = false;
    if let Some(base) = tls {
        child_state.fs_base = base;
    }
    states.insert(child, child_state);
    true
}

/// Клонировать полное compat-состояние родителя для форкнутого ребёнка.
/// поставит ребёнка в очередь. Слот ребёнка обязан смениться на него
pub fn fork_current_compat(child: u64, clear_child_tid: u64, child_pml4: u64) -> bool {
    fork_current_compat_with_files(child, clear_child_tid, child_pml4, false)
}

pub fn fork_current_compat_with_files(
    child: u64,
    clear_child_tid: u64,
    child_pml4: u64,
    share_files: bool,
) -> bool {
    let parent = super::scheduler::current_pid();
    let mut states = COMPAT_STATES.lock();
    let Some(parent_state) = states.get(&parent) else {
        return false;
    };
    let parent_tgid = parent_state.tgid;
    let Some(child_space) = super::space::forked(parent_state.pml4, child_pml4) else {
        return false;
    };
    let mut child_state = parent_state.clone();
    child_state.pml4 = child_space;
    // fork наследует отдельную таблицу: open/close ребёнка не меняют родителя.
    if !share_files {
        let copied_fds = parent_state.fds.lock().clone();
        child_state.fds = Arc::new(Spinlock::new(copied_fds));
    }

    // Fork: ребёнок владеет приватным адресным пространством (глубоко
    {
        let vm_copy = child_state.vm.lock().clone();
        child_state.vm = Arc::new(Spinlock::new(vm_copy));
    }
    // Окно IPC живёт в том же адресном пространстве, что и mmap-учёт:
    {
        let window_copy = child_state.ipc_window.lock().clone();
        child_state.ipc_window = Arc::new(Spinlock::new(window_copy));
    }
    // Fork глубоко копирует и таблицу диспозиций сигналов (в Linux ребёнок
    {
        let sig_copy = child_state.sig.lock().clone();
        child_state.sig = Arc::new(Spinlock::new(sig_copy));
    }
    child_state.tid = child;
    child_state.tgid = child;
    child_state.ppid = parent_tgid;
    child_state.waitable = true;
    child_state.clear_child_tid = clear_child_tid;
    child_state.exit_code = None;
    // Fork не наследует поставленные в очередь сигналы (в Linux pending-набор
    child_state.sig_pending = 0;
    child_state.int80_entry = false;
    child_state.int80_refused_logged = false;
    states.insert(child, child_state);
    true
}
pub fn fs_base_for(pid: u64) -> Option<u64> {
    COMPAT_STATES.lock().get(&pid).map(|s| s.fs_base)
}

/// Снимок креденшелов ТЕКУЩЕГО процесса или [`Creds::ROOT`] для нативной
pub fn current_creds() -> Creds {
    with_current_compat(|cs| cs.creds).unwrap_or(Creds::ROOT)
}

/// Заменить креденшелы ТЕКУЩЕГО процесса. Возвращает `false`, когда у
pub fn set_current_creds(creds: Creds) -> bool {
    with_current_compat(|cs| {
        cs.creds = creds;
    })
    .is_some()
}

/// Креденшелы произвольного зарегистрированного процесса (используются `kill`,
pub fn creds_of(pid: u64) -> Option<Creds> {
    COMPAT_STATES.lock().get(&pid).map(|s| s.creds)
}
pub fn current_tgid() -> u64 {
    with_current_compat(|s| s.tgid).unwrap_or_else(super::scheduler::current_pid)
}
pub fn current_clear_child_tid() -> u64 {
    with_current_compat(|s| s.clear_child_tid).unwrap_or(0)
}
pub fn current_robust_list() -> (u64, u64) {
    with_current_compat(|s| (s.robust_head, s.robust_len)).unwrap_or((0, 0))
}
/// Восстановлено при слиянии origin/main: очистке futex при выходе потока это
pub fn clear_tid_for(pid: u64) -> u64 {
    COMPAT_STATES
        .lock()
        .get(&pid)
        .map(|s| s.clear_child_tid)
        .unwrap_or(0)
}
pub fn robust_for(pid: u64) -> (u64, u64) {
    COMPAT_STATES
        .lock()
        .get(&pid)
        .map(|s| (s.robust_head, s.robust_len))
        .unwrap_or((0, 0))
}
pub fn group_member_pids(tgid: u64, except: u64) -> alloc::vec::Vec<u64> {
    COMPAT_STATES
        .lock()
        .iter()
        .filter_map(|(pid, s)| (s.tgid == tgid && *pid != except).then_some(*pid))
        .collect()
}

/// Есть ли в таблицах fd любого процесса открытый файл или каталог под
/// `umount2` обязан ответить `EBUSY`, а не оторвать ФС у живого писателя:
/// блокирующую работу — инвариант 4 в `AGENTS.md`.
pub fn fds_open_under(prefix: &str) -> bool {
    let states = COMPAT_STATES.lock();
    let under = |path: &str| {
        path == prefix
            || path.starts_with(prefix) && path.as_bytes().get(prefix.len()) == Some(&b'/')
    };
    for state in states.values() {
        for fd in 0..crate::task::fd_alloc::FD_TABLE_LIMIT {
            match state.fds.lock().get(fd as u32) {
                Some(crate::task::fd::OpenObject::File { path, .. })
                | Some(crate::task::fd::OpenObject::Dir { path, .. }) => {
                    if under(path) {
                        return true;
                    }
                }
                _ => {}
            }
        }
    }
    false
}

/// Все зарегистрированные задачи группы потоков `tgid`, включая лидера, по
/// Результат — СНИМОК: лок реестра отпускается до того, как вызывающий
/// превращает pid в узлы VFS (AGENTS.md, инвариант 4).
pub fn thread_group_pids(tgid: u64) -> alloc::vec::Vec<u64> {
    COMPAT_STATES
        .lock()
        .iter()
        .filter_map(|(pid, s)| (s.tgid == tgid).then_some(*pid))
        .collect()
}

/// Все зарегистрированные pid группы процессов `pgid`, по возрастанию.
/// вызывающие отпускают лок реестра, затем доставляют сигналы (инвариант 4).
pub fn group_pids(pgid: u64) -> alloc::vec::Vec<u64> {
    COMPAT_STATES
        .lock()
        .iter()
        .filter_map(|(pid, s)| (s.pgid == pgid).then_some(*pid))
        .collect()
}

/// Группа процессов вызывающего (с откатом к его tgid).
pub fn current_pgid() -> u64 {
    with_current_compat(|cs| cs.pgid).unwrap_or_else(current_tgid)
}

/// Задать группу процессов `pid`.
pub fn set_pgid(pid: u64, pgid: u64) {
    if let Some(state) = COMPAT_STATES.lock().get_mut(&pid) {
        state.pgid = pgid;
    }
}

/// Группа процессов `pid` или `None`, когда у него нет compat-состояния.
pub fn pgid_of(pid: u64) -> Option<u64> {
    COMPAT_STATES.lock().get(&pid).map(|s| s.pgid)
}

/// Пометить `pid` как терминальный JOB: шелл передал ему управляющий терминал
pub fn mark_tty_job(pid: u64) {
    if let Some(state) = COMPAT_STATES.lock().get_mut(&pid) {
        state.tty_job = true;
    }
}

/// Является ли `pid` терминальным job'ом? `false` для неизвестного pid.
pub fn is_tty_job(pid: u64) -> bool {
    COMPAT_STATES
        .lock()
        .get(&pid)
        .map(|s| s.tty_job)
        .unwrap_or(false)
}

/// Снимок `(pid, tgid)` всех зарегистрированных compat-процессов/потоков по
/// возрастанию pid. Одно взятие лока на весь поиск целей для широковещательного
/// `kill(-1)`, который не должен обходить реестр, пока в него доставляются
pub fn compat_pid_tgid_snapshot() -> alloc::vec::Vec<(u64, u64)> {
    COMPAT_STATES
        .lock()
        .iter()
        .map(|(pid, s)| (*pid, s.tgid))
        .collect()
}

/// `tgid` процесса `pid` (с откатом к самому `pid`, когда compat-состояния нет).
pub fn tgid_of(pid: u64) -> u64 {
    COMPAT_STATES
        .lock()
        .get(&pid)
        .map(|s| s.tgid)
        .unwrap_or(pid)
}

/// Перезаписать записанный код выхода ещё зарегистрированного процесса
pub fn set_exit_code_of(pid: u64, code: u8) -> bool {
    COMPAT_STATES
        .lock()
        .get_mut(&pid)
        .map(|cs| {
            cs.exit_code = Some(code);
        })
        .is_some()
}

/// Пометить сигнал `sig` ожидающим для процесса `pid`. Возвращает false, когда
pub fn set_pending(pid: u64, sig: u64) -> bool {
    COMPAT_STATES
        .lock()
        .get_mut(&pid)
        .map(|cs| {
            cs.sig_pending |= sigbit(sig);
        })
        .is_some()
}

/// Атомарно выбрать доставимый сигнал с наименьшим номером для ТЕКУЩЕГО процесса
pub fn pick_pending_signal() -> Option<(u64, SignalAction, u64, SigAltStack)> {
    let pid = super::scheduler::current_pid();
    let mut states = COMPAT_STATES.lock();
    let cs = states.get_mut(&pid)?;
    let deliverable = cs.sig_pending & !cs.sig_blocked;
    if deliverable == 0 {
        return None;
    }
    // `sigbit(N)` — это `1 << (N - 1)`, поэтому номер сигнала — индекс младшего
    let sig = deliverable.trailing_zeros() as u64 + 1;
    cs.sig_pending &= !(1u64 << (sig - 1));
    let action = cs.sig.lock().handlers[(sig - 1) as usize];
    Some((sig, action, cs.sig_blocked, cs.sig_altstack))
}

/// Выполнить `f` над [`CompatState`] процесса `pid` (любого, не только текущего),
/// Лок держится всё время `f` (то же правило, что у [`with_current_compat`]: `f`
/// не должен блокироваться или повторно входить в реестр).
pub fn with_pid_compat<R>(pid: u64, f: impl FnOnce(&mut CompatState) -> R) -> Option<R> {
    COMPAT_STATES.lock().get_mut(&pid).map(f)
}

/// Доставимый сигнал с наименьшим номером для ТЕКУЩЕГО процесса БЕЗ потребления:
pub fn peek_deliverable_signal() -> Option<(u64, SignalAction, u64, SigAltStack)> {
    let pid = super::scheduler::current_pid();
    let states = COMPAT_STATES.lock();
    let cs = states.get(&pid)?;
    let deliverable = cs.sig_pending & !cs.sig_blocked;
    if deliverable == 0 {
        return None;
    }
    let sig = deliverable.trailing_zeros() as u64 + 1;
    let action = cs.sig.lock().handlers[(sig - 1) as usize];
    Some((sig, action, cs.sig_blocked, cs.sig_altstack))
}

/// Заблокировать `mask` в ТЕКУЩЕМ процессе на время работы обработчика
pub fn block_during_handler(mask: u64) {
    with_current_compat(|cs| {
        cs.sig_blocked |= mask & !crate::arch::x86_64::linux::signal_frame::UNBLOCKABLE_MASK
    });
}

/// Диспозиция, установленная сейчас для `sig` в ТЕКУЩЕМ процессе (`None`, когда
pub fn current_action(sig: u64) -> Option<SignalAction> {
    COMPAT_STATES
        .lock()
        .get(&super::scheduler::current_pid())
        .map(|cs| cs.sig.lock().handlers[(sig - 1) as usize])
}

pub fn current_has_compat() -> bool {
    let pid = super::scheduler::current_pid();
    COMPAT_STATES.lock().contains_key(&pid)
}

/// Записать, что ТЕКУЩИЙ процесс вошёл в syscall через `int 0x80` (нарушение
/// инварианта 2 из AGENTS.md для Compat_Process). No-op для нативной задачи — у
pub fn note_int80_entry() {
    with_current_compat(|cs| cs.int80_entry = true);
}

/// Замечен ли ТЕКУЩИЙ процесс на входном пути `int 0x80`?
pub fn current_int80_entry() -> bool {
    with_current_compat(|cs| cs.int80_entry).unwrap_or(false)
}

/// Пометить отказ доставки при входе через int80 как сообщённый для ТЕКУЩЕГО
pub fn note_int80_refused() -> bool {
    with_current_compat(|cs| {
        let first = !cs.int80_refused_logged;
        cs.int80_refused_logged = true;
        first
    })
    .unwrap_or(false)
}

/// Выполнить `f` над [`CompatState`] текущего процесса, вернув `Some(f(..))`,
/// Лок `COMPAT_STATES` держится всё время `f`, поэтому `f` не должен
/// должен звать [`with_current_compat`] повторно (дедлок на том же локе).
pub fn with_current_compat<R>(f: impl FnOnce(&mut CompatState) -> R) -> Option<R> {
    let pid = super::scheduler::current_pid();
    COMPAT_ENTRY.enter(pid);
    let out = {
        let mut guard = COMPAT_STATES.lock();
        guard.get_mut(&pid).map(f)
    };
    COMPAT_ENTRY.exit(pid);
    out
}

/// Кто и насколько глубоко вошёл в [`with_current_compat`] — pid владельца и
/// `with_current_compat` (код ядра трогает память пользователя под локом), не
/// должен повторно входить в реестр — спинлок нереентерабелен, и второй
/// `lock()` заблокировал бы CPU. Ответ обязан быть про ТЕКУЩУЮ задачу: голый
static COMPAT_ENTRY: CompatEntry = CompatEntry::new();

/// Находится ли kernel-контекст ТЕКУЩЕЙ задачи уже внутри [`with_current_compat`].
/// Не «лок кем-то удерживается»: вытесненный владелец лок не держит (спинлок
pub fn compat_lock_held() -> bool {
    COMPAT_ENTRY.is_inside(super::scheduler::current_pid())
}
