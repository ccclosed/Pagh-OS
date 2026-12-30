use crate::memory::{pmm, vmm};
use crate::sync::spinlock::Spinlock;
use crate::task::as_refs;
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use core::sync::atomic::{AtomicU64, Ordering};
use x86_64::structures::paging::PageTableFlags;

/// Блок управления задачей (TCB), сведённый ровно к состоянию, из которого
/// меняет несущую структуру. `ps` всё равно должен показывать, что машина что-то
static TASK_NAMES: Spinlock<alloc::collections::BTreeMap<u64, &'static str>> =
    Spinlock::new(alloc::collections::BTreeMap::new());

/// Записать/обновить отображаемое имя задачи.
pub fn set_task_name(pid: u64, name: &'static str) {
    TASK_NAMES.lock().insert(pid, name);
}

/// Забыть отображаемое имя задачи (вызывается при удалении её фрейма).
pub fn forget_task_name(pid: u64) {
    TASK_NAMES.lock().remove(&pid);
}

/// Все именованные ядерные задачи как `(pid, name)`, по возрастанию pid.
pub fn task_names_snapshot() -> alloc::vec::Vec<(u64, &'static str)> {
    TASK_NAMES.lock().iter().map(|(p, n)| (*p, *n)).collect()
}

/// Отображаемое имя `pid`, если оно есть.
pub fn task_name(pid: u64) -> Option<&'static str> {
    TASK_NAMES.lock().get(&pid).copied()
}

pub struct Tcb {
    pub pid: u64,
    /// Единственное состояние, из которого восстанавливает переключение: сохранённый стек ядра.
    pub kernel_rsp: u64,
    /// Физический адрес PML4 этой задачи (перезагружается в CR3 при переключении).
    pub cr3: u64,
}

impl Tcb {
    /// Построить готовую задачу. Точка входа не хранится в `Tcb`; она зашита в
    pub fn new(pid: u64, kernel_rsp: u64, cr3: u64) -> Self {
        Tcb {
            pid,
            kernel_rsp,
            cr3,
        }
    }
}

static READY_QUEUE: Spinlock<VecDeque<Tcb>> = Spinlock::new(VecDeque::new());

// Реестр фреймов — ловит устаревшие/двойные восстановления в момент их
// (pid -> rsp, live); каждое восстановление обязано найти соответствующий live-
static FRAME_LEDGER: Spinlock<alloc::collections::BTreeMap<u64, (u64, bool)>> =
    Spinlock::new(alloc::collections::BTreeMap::new());
static KFRAME_ERRS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

fn stamp_save(pid: u64, rsp: u64) {
    FRAME_LEDGER.lock().insert(pid, (rsp, true));
}

fn stamp_restore(pid: u64, rsp: u64) {
    let prev = {
        let mut led = FRAME_LEDGER.lock();
        let prev = led.get(&pid).copied();
        led.insert(pid, (rsp, false));
        prev
    };
    if let Some((saved, live)) = prev {
        if saved != rsp {
            crate::error!(
                "[SCHED] STALE RESTORE pid={} rsp=0x{:x} but last saved rsp=0x{:x} (live={})",
                pid,
                rsp,
                saved,
                live
            );
        } else if !live {
            crate::error!(
                "[SCHED] DOUBLE RESTORE pid={} rsp=0x{:x} (frame already consumed once)",
                pid,
                rsp
            );
        }
    }
}
static NEXT_PID: AtomicU64 = AtomicU64::new(1);
static TICK_COUNT: AtomicU64 = AtomicU64::new(0);
static CURRENT_PID: Spinlock<u64> = Spinlock::new(0);

/// Зеркало текущего pid для путей, которым лок планировщика брать нельзя.
/// где второй лок запрещён (нереентерабельность, инвариант 3). Зеркало
static CURRENT_PID_ATOMIC: AtomicU64 = AtomicU64::new(0);

/// Pid'ы, запросившие выход, но ещё не снятые тиком.
/// записать pid, который обработчик тика НЕ должен возвращать в очередь. Это
static EXITING_PIDS: Spinlock<BTreeSet<u64>> = Spinlock::new(BTreeSet::new());

/// Пометить `pid` как выходящий: следующий тик, увидевший его текущим, снимает
fn mark_exiting(pid: u64) {
    EXITING_PIDS.lock().insert(pid);
}

/// Атомарно проверить и очистить метку выхода `pid`. Возвращает `true`, когда
/// pid ожидал выхода (и вызывающий обязан снять его с ротации).
fn take_exiting(pid: u64) -> bool {
    EXITING_PIDS.lock().remove(&pid)
}

/// Pid'ы с ожидающим запросом STOP: когда фрейм этой задачи в следующий раз
static STOP_REQUESTED: Spinlock<BTreeSet<u64>> = Spinlock::new(BTreeSet::new());

/// Фреймы задач, припаркованных в состоянии остановки: `pid -> (сохранённый
/// Инварианты:
///     reaper выхода обязан использовать ИМЕННО этот cr3 (см. [`pend_reap_with`]).
static STOPPED_TASKS: Spinlock<BTreeMap<u64, (u64, u64)>> = Spinlock::new(BTreeMap::new());

/// Попросить припарковать `pid` при следующем сохранении его фрейма. Идемпотентно.
pub fn mark_stop_requested(pid: u64) {
    STOP_REQUESTED.lock().insert(pid);
}

/// Атомарно проверить и очистить запрос остановки `pid`.
fn take_stop_requested(pid: u64) -> bool {
    STOP_REQUESTED.lock().remove(&pid)
}

/// Припаркован ли `pid` сейчас в состоянии остановки?
pub fn is_stopped(pid: u64) -> bool {
    STOPPED_TASKS.lock().contains_key(&pid)
}

/// Припарковать только что сохранённый фрейм задачи: проверить + поставить
fn park_stopped(pid: u64, rsp: u64, cr3: u64) {
    // Запрос, приведший сюда — и любой запрос, всё ещё стоящий для задачи, чей
    STOP_REQUESTED.lock().remove(&pid);
    check_frame("park-stopped", pid, rsp);
    stamp_save(pid, rsp);
    STOPPED_TASKS.lock().insert(pid, (rsp, cr3));
}

/// Припарковать задачи, чьи фреймы УЖЕ сохранены: вычерпать их из
/// Только один порядок локов (READY_QUEUE → STOPPED_TASKS), и первый лок
pub fn stop_ready_pids(pids: &[u64]) -> usize {
    let mut frames: alloc::vec::Vec<(u64, u64, u64)> = alloc::vec::Vec::new();
    {
        let mut q = READY_QUEUE.lock();
        let mut i = 0;
        while i < q.len() {
            if pids.contains(&q[i].pid) {
                if let Some(t) = q.remove(i) {
                    frames.push((t.pid, t.kernel_rsp, t.cr3));
                }
            } else {
                i += 1;
            }
        }
    }
    let n = frames.len();
    for (pid, rsp, cr3) in frames {
        park_stopped(pid, rsp, cr3);
    }
    n
}

/// Вернуть припаркованную задачу в ротацию с её точным сохранённым фреймом,
pub fn resume_stopped(pid: u64) -> bool {
    // Возобновлённая задача не остановлена: ещё не исполненный запрос остановки
    // не должен парковать её на следующем тике (POSIX: SIGCONT отбрасывает
    STOP_REQUESTED.lock().remove(&pid);
    let Some((rsp, cr3)) = STOPPED_TASKS.lock().remove(&pid) else {
        return false;
    };
    requeue(Tcb {
        pid,
        kernel_rsp: rsp,
        cr3,
    });
    true
}

/// Забыть запрос остановки, который перекрыло внешнее событие (задачу убивают
pub fn cancel_stop_request(pid: u64) {
    STOP_REQUESTED.lock().remove(&pid);
}

/// Удалить и вернуть сохранённый фрейм припаркованной задачи. Вызывающий
fn take_stopped_frame(pid: u64) -> Option<(u64, u64)> {
    STOPPED_TASKS.lock().remove(&pid)
}

/// Отложенная работа очистки выхода для одной снятой задачи (реестр reap).
struct ExitReap {
    /// Адресное пространство, в котором работала задача (`current_pml4_phys()`,
    cr3: u64,
}

/// Pid'ы, чей выход исполнен тиком, но чья память ещё не возвращена. Задача
static PENDING_REAPS: Spinlock<BTreeMap<u64, ExitReap>> = Spinlock::new(BTreeMap::new());

/// Ожидание `clone(CLONE_VM|CLONE_VFORK)` (vfork / `posix_spawn`).
/// Родитель не должен вернуться в userspace, пока ребёнок не `execve`-нётся
/// испортить память ребёнка, но обязан дождаться события как в Linux.
/// Одна карта `child -> (parent, done)` под одним локом: уведомление и
struct VforkWait {
    parent: u64,
    done: bool,
}

static VFORK_WAITS: Spinlock<BTreeMap<u64, VforkWait>> = Spinlock::new(BTreeMap::new());

/// Зарегистрировать ожидание родителя за vfork-ребёнка (до `spawn`).
pub fn vfork_register(child: u64, parent: u64) {
    VFORK_WAITS.lock().insert(
        child,
        VforkWait {
            parent,
            done: false,
        },
    );
}

/// vfork-ребёнок сделал `execve` или снят с ротации: разбудить родителя.
/// Идемпотентно и дёшево для обычных (не-vfork) задач: карта пуста, лок
pub fn vfork_child_done(child: u64) {
    if let Some(entry) = VFORK_WAITS.lock().get_mut(&child) {
        entry.done = true;
        crate::debug!("[SCHED] vfork child {} woke parent {}", child, entry.parent);
    }
}

/// Дождаться, пока vfork-ребёнок `execve`-нётся или завершится, и снять запись.
pub fn vfork_wait(child: u64) {
    loop {
        {
            let mut waits = VFORK_WAITS.lock();
            match waits.get_mut(&child) {
                Some(entry) if entry.done => {
                    waits.remove(&child);
                    return;
                }
                // Нет записи — значит ребёнок уже уведомил и запись сняли
                None => return,
                Some(_) => {}
            }
        }
        yield_current();
    }
}

/// Поставить память снятой задачи в очередь на возврат и отпустить её штамп
fn pend_reap(pid: u64) {
    pend_reap_with(pid, vmm::current_pml4_phys());
}

/// Поставить память НЕ-текущей задачи в очередь на возврат вместе с адресным
fn pend_reap_with(pid: u64, cr3: u64) {
    // vfork-родитель ждёт `execve`/выход ребёнка; выход в любом виде
    vfork_child_done(pid);
    PENDING_REAPS.lock().insert(pid, ExitReap { cr3 });
    FRAME_LEDGER.lock().remove(&pid);
    // Задача вне ротации: удалить и её отображаемое имя, иначе `ps` продолжал бы
    forget_task_name(pid);
}

/// Снять ТЕКУЩУЮ выполняющуюся задачу прямо сейчас (тик решил, что она больше не
pub fn drop_current_now() {
    let pid = current_pid();
    let _ = take_exiting(pid);
    STOP_REQUESTED.lock().remove(&pid);
    pend_reap(pid);
}

/// Вернуть ресурсы ОДНОЙ снятой задачи (сначала самую старую): снять отображение
/// владении: пропускается, если PML4 — ядерный, всё ещё установлен в CR3 (потоки
fn reap_exited_tasks() {
    let cur = current_pid();
    let Some((pid, cr3)) = PENDING_REAPS
        .lock()
        .iter()
        .find(|(p, _)| **p != cur)
        .map(|(k, v)| (*k, v.cr3))
    else {
        return;
    };

    // Стек ядра: реально отображённые страницы слота pid (guard-страница — нет).
    let (_guard, stack_base, _top) = crate::memory::layout::kernel_stack_for_pid(pid);
    for page in 0..crate::memory::layout::KERNEL_STACK_PAGES {
        let vaddr = stack_base + page * crate::memory::layout::PAGE_SIZE;
        if let Some(phys) = vmm::virt_to_phys(vaddr) {
            if vmm::unmap(vaddr).is_ok() {
                pmm::free_frame(phys);
            }
        }
    }

    // Приватное пользовательское адресное пространство.
    if cr3 != vmm::kernel_pml4_phys() && cr3 != vmm::current_pml4_phys() {
        // Тот же учёт, что в `drop_exclusive_user_space`: живая задача в ЛЮБОМ
        if let Some((other, registry)) = cr3_referenced_by(cr3, pid) {
            crate::trace!(
                "[SCHED] reap pid={}: user space 0x{:x} still used by {} task {}",
                pid,
                cr3,
                registry.name(),
                other
            );
        } else {
            vmm::drop_user_space(cr3);
        }
    }

    // Освободить FXSAVE-область задачи.
    crate::task::fpu::free(pid);

    PENDING_REAPS.lock().remove(&pid);
}

/// PID, зарезервированный за idle-задачей.
pub const IDLE_PID: u64 = 0;

/// Idle-задача, явно представленная настоящим `Tcb`. Во время работы обновляется
/// «idle-задача» был один владелец.
static IDLE_TASK: Spinlock<Tcb> = Spinlock::new(Tcb {
    pid: IDLE_PID,
    kernel_rsp: 0,
    cr3: 0,
});

/// `true`, когда `pid` — idle-задача.
#[inline]
pub fn is_idle(pid: u64) -> bool {
    pid == IDLE_PID
}

/// Сохранить указатель стека idle-задачи (вызывается при её вытеснении).
#[inline]
fn save_idle_rsp(rsp: u64) {
    stamp_save(IDLE_PID, rsp);
    IDLE_TASK.lock().kernel_rsp = rsp;
}

/// Сохранённый указатель стека idle-задачи (планируется, когда больше нечего).
#[inline]
fn idle_rsp() -> u64 {
    IDLE_TASK.lock().kernel_rsp
}

pub fn init() {
    crate::debug!("Scheduler initialized (Round Robin)");
}
pub fn tick() {
    TICK_COUNT.fetch_add(1, Ordering::Relaxed);
}
pub fn ticks() -> u64 {
    TICK_COUNT.load(Ordering::Relaxed)
}

/// Заблокировать вызывающий поток примерно на `n` тиков таймера, засыпая между
/// ~`n / TICK_HZ` секунд. У вызывающего ОБЯЗАНЫ быть включены прерывания (у
/// вечным. Ожидание переживает (астрономическое) переполнение счётчика тиков
pub fn sleep_ticks(n: u64) {
    let start = ticks();
    while ticks().wrapping_sub(start) < n {
        // `hlt` с замаскированным IF спит вечно (разбудит только NMI), а окно
        crate::arch::cpu::enable_interrupts();
        crate::arch::cpu::halt();
    }
}
/// Отладочная растяжка: проверить, что сохранённый фрейм контекста по `rsp`
pub fn check_frame(who: &str, pid: u64, rsp: u64) {
    if rsp == 0 {
        return;
    }
    // Растяжка не должна падать на собственном входе: испорченный фрейм может
    if (rsp as i64) >= 0 || rsp < 0xffff_8000_0000_0000 {
        crate::warn!(
            "[SCHED] BAD FRAME ({}) pid={} rsp=0x{:x}: non-canonical or user-space stack pointer, not probed",
            who,
            pid,
            rsp
        );
        return;
    }
    // Ядерные потоки (шелл, idle и т. д.) используют ядерный yield-фрейм, чья
    // селектор сегмента. Проверка его на ring-3 инварианты всегда даёт ложный BAD
    let is_compat = crate::task::compat::compat_exists(pid);
    let rd = |off: u64| unsafe { core::ptr::read_volatile((rsp + off) as *const u64) };
    let rip = rd(128);
    let cs = rd(136);
    let rf = rd(144);
    let rip_canonical = (((rip as i64) << 16) >> 16) as u64 == rip;
    let rf_ok = rf & 0x2 != 0;
    // Ядерные потоки ВСЕГДА должны нести селектор кода ядра по [+136] и RIP
    let kcs = crate::arch::x86_64::gdt::Selectors::kernel_code().0 as u64;
    // Ring-3 фрейм (CS с RPL=3, правдоподобный селектор) валиден даже для задач
    let ring3 = cs & 3 == 3 && cs != 0 && cs < 0x40;
    let cs_ok = if is_compat {
        cs != 0 && cs < 0x40
    } else {
        cs == kcs || ring3
    };
    let rip_ok = if is_compat || ring3 {
        rip_canonical
    } else {
        rip_canonical && rip >= 0xffff_8000_0000_0000
    };
    if !(rip_ok && cs_ok && rf_ok) {
        if !is_compat && KFRAME_ERRS.fetch_add(1, core::sync::atomic::Ordering::Relaxed) >= 8 {
            return;
        }
        crate::error!(
            "[SCHED] BAD FRAME ({}) pid={} rsp=0x{:x} rip=0x{:x} cs=0x{:x} rflags=0x{:x}",
            who,
            pid,
            rsp,
            rip,
            cs,
            rf
        );
        let mut i = 0u64;
        while i < 21 {
            crate::error!("  frame[+0x{:02x}] 0x{:016x}", i * 8, rd(i * 8));
            i += 1;
        }
    }
}

pub fn spawn(tcb: Tcb) -> u64 {
    let pid = tcb.pid;
    let mut q = READY_QUEUE.lock();
    if q.iter().any(|t| t.pid == pid) {
        // Второй фрейм для pid, уже стоящего в очереди, НЕЛЬЗЯ класть: дубликат
        crate::error!(
            "[SCHED] DOUBLE ENQUEUE (spawn) pid={} rsp=0x{:x} - duplicate not enqueued",
            pid,
            tcb.kernel_rsp
        );
        return pid;
    }
    check_frame("spawn", pid, tcb.kernel_rsp);
    stamp_save(pid, tcb.kernel_rsp);
    // Каждая задача получает FXSAVE-область сразу: будет ли она когда-либо
    crate::task::fpu::area_for(pid);
    q.push_back(tcb);
    // `processes` в `/proc/stat`: каждая успешно поставленная в очередь новая
    crate::task::stat::count_process();
    pid
}
pub fn schedule() -> Option<Tcb> {
    READY_QUEUE.lock().pop_front()
}
pub fn requeue(tcb: Tcb) {
    let mut q = READY_QUEUE.lock();
    if q.iter().any(|t| t.pid == tcb.pid) {
        // См. `spawn`: дубликат, уже стоящий в очереди, отбрасывается, а не
        crate::error!(
            "[SCHED] DOUBLE ENQUEUE pid={} rsp=0x{:x} - duplicate dropped",
            tcb.pid,
            tcb.kernel_rsp
        );
        return;
    }
    check_frame("enqueue", tcb.pid, tcb.kernel_rsp);
    stamp_save(tcb.pid, tcb.kernel_rsp);
    q.push_back(tcb);
}
pub fn remove_ready_pids(pids: &[u64]) {
    READY_QUEUE.lock().retain(|t| !pids.contains(&t.pid));
}
pub fn next_pid() -> u64 {
    NEXT_PID.fetch_add(1, Ordering::Relaxed)
}
pub fn set_current_pid(pid: u64) {
    *CURRENT_PID.lock() = pid;
    CURRENT_PID_ATOMIC.store(pid, Ordering::Relaxed);
}
pub fn current_pid() -> u64 {
    *CURRENT_PID.lock()
}

/// Текущий pid без взятия лока планировщика (см. [`CURRENT_PID_ATOMIC`]).
/// но без риска дедлока там, где лок уже держится (или держать его нельзя).
pub fn current_pid_atomic() -> u64 {
    CURRENT_PID_ATOMIC.load(Ordering::Relaxed)
}

/// Число задач, которые могут выполняться прямо сейчас: ready-очередь плюс
/// Ненадолго берёт лок ready-очереди; вызывающие — обычный контекст
/// ядра/syscall, никогда обработчик тика (он должен оставаться безлоковым, кроме
pub fn ready_count() -> u64 {
    let queued = READY_QUEUE.lock().len() as u64;
    queued + if is_idle(current_pid()) { 0 } else { 1 }
}

/// Счётчики живых задач плюс последний выданный pid, для `/proc/loadavg`.
/// Порядок локов как в остальном планировщике: `READY_QUEUE` (внутри
pub fn loadavg_counts() -> (u64, u64, u64) {
    let runnable = ready_count();
    let stopped = STOPPED_TASKS.lock().len() as u64;
    let last_pid = NEXT_PID.load(Ordering::Relaxed).saturating_sub(1);
    (runnable, runnable + stopped, last_pid)
}
/// Экспоненциально затухающие средние нагрузки за 1/5/15 минут, fixed point
/// предел. `loadavg_counts` берёт локы ready/stopped, поэтому это должно
static LOADAVG: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
static LOADAVG_LAST_TICK: AtomicU64 = AtomicU64::new(0);
/// Окна в секундах: 1, 5 и 15 минут.
const LOADAVG_WINDOWS: [u64; 3] = [60, 300, 900];
const LOADAVG_ONE: u64 = 1 << 16;

/// Текущие средние нагрузки за 1/5/15 минут в сотых (`123` = `1.23`).
pub fn load_averages() -> (u32, u32, u32) {
    let now = ticks();
    let last = LOADAVG_LAST_TICK.swap(now, Ordering::Relaxed);
    let (runnable, _total, _last_pid) = loadavg_counts();
    let dt = now.saturating_sub(last);
    let tick_hz = crate::arch::x86_64::apic::TICK_HZ;
    if dt > 0 && tick_hz > 0 {
        for (index, seconds) in LOADAVG_WINDOWS.iter().enumerate() {
            let window = tick_hz.saturating_mul(*seconds);
            if window == 0 {
                continue;
            }
            let old = LOADAVG[index].load(Ordering::Relaxed);
            let (decay, add) = if dt >= window {
                // Прошло больше одного полного окна: старое значение полностью
                (0, LOADAVG_ONE)
            } else {
                let decay = LOADAVG_ONE.saturating_sub(dt.saturating_mul(LOADAVG_ONE) / window);
                let add = runnable.saturating_mul(LOADAVG_ONE).saturating_mul(dt) / window;
                (decay, add)
            };
            let new = old.saturating_mul(decay) / LOADAVG_ONE + add;
            LOADAVG[index].store(new, Ordering::Relaxed);
        }
    }
    let hundredths = |index: usize| {
        let value = LOADAVG[index].load(Ordering::Relaxed);
        ((value.saturating_mul(100)) / LOADAVG_ONE).min(u32::MAX as u64) as u32
    };
    (hundredths(0), hundredths(1), hundredths(2))
}

/// Подготовить входящую задачу к исполнению: TSS RSP0, зеркало syscall-стека и
fn activate_task(pid: u64) {
    if is_idle(pid) {
        return;
    }
    let top = crate::memory::layout::kernel_stack_for_pid(pid).2;
    crate::arch::x86_64::gdt::set_kernel_stack(top);
    crate::arch::x86_64::syscall::set_syscall_kernel_stack(top);
    // FS.base — часть контекста задачи, поэтому он пишется при КАЖДОМ
    // пространства — это `[EXC #14] addr=FS.base` в `__errno_location`. Ноль —
    let base = crate::task::compat::fs_base_for(pid).unwrap_or(0);
    x86_64::registers::model_specific::FsBase::write(x86_64::VirtAddr::new(base));
}

pub fn kernel_thread_spawn(entry: fn()) -> u64 {
    kernel_thread_spawn_named(entry, "kernel")
}

/// Запустить ядерный поток и запомнить отображаемое имя (см. [`TASK_NAMES`]).
pub fn kernel_thread_spawn_named(entry: fn(), name: &'static str) -> u64 {
    let pid = next_pid();
    set_task_name(pid, name);
    let (_guard_base, stack_base, stack_top) = crate::memory::layout::kernel_stack_for_pid(pid);

    for page in 0..crate::memory::layout::KERNEL_STACK_PAGES {
        let vaddr = stack_base + page * crate::memory::layout::PAGE_SIZE;
        let frame = pmm::alloc_frame().expect("SCHED: PMM OOM");
        let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;
        vmm::map(frame, vaddr, flags).expect("SCHED: VMM map fail");
    }

    let kernel_cs = crate::arch::x86_64::gdt::Selectors::kernel_code().0 as u64;
    let kernel_ss = crate::arch::x86_64::gdt::Selectors::kernel_data().0 as u64;

    unsafe {
        // Собрать начальный фрейм ядерного потока так, чтобы его байтовая
        let mut rsp = stack_top;

        // Long-mode IRETQ ВСЕГДА снимает пять слов — RIP, CS, RFLAGS, RSP, SS —
        // Синтетический ring0-фрейм обязан поэтому давать и слова RSP/SS;
        rsp -= 8;
        (rsp as *mut u64).write(kernel_ss); // [+160] SS
        rsp -= 8;
        (rsp as *mut u64).write(stack_top); // [+152] RSP after iretq
        rsp -= 8;
        (rsp as *mut u64).write(0x202u64); // [+144] RFLAGS (IF set)
        rsp -= 8;
        (rsp as *mut u64).write(kernel_cs); // [+136] CS

        let trampoline = crate::task::switch::kernel_thread_trampoline as *const () as u64;
        rsp -= 8;
        (rsp as *mut u64).write(trampoline); // [+128] RIP -> trampoline

        // ── 15 слотов GPR, пишутся от старших к младшим под порядок pop ────
        rsp -= 8;
        (rsp as *mut u64).write(0); // [+120] rax
        rsp -= 8;
        (rsp as *mut u64).write(0); // [+112] rbx
        rsp -= 8;
        (rsp as *mut u64).write(0); // [+104] rcx
        rsp -= 8;
        (rsp as *mut u64).write(0); // [+96]  rdx
        rsp -= 8;
        (rsp as *mut u64).write(0); // [+88]  rsi
        rsp -= 8;
        (rsp as *mut u64).write(entry as u64); // [+80]  rdi = entry
        rsp -= 8;
        (rsp as *mut u64).write(0); // [+72]  rbp
        rsp -= 8;
        (rsp as *mut u64).write(0); // [+64]  r8
        rsp -= 8;
        (rsp as *mut u64).write(0); // [+56]  r9
        rsp -= 8;
        (rsp as *mut u64).write(0); // [+48]  r10
        rsp -= 8;
        (rsp as *mut u64).write(0); // [+40]  r11
        rsp -= 8;
        (rsp as *mut u64).write(0); // [+32]  r12
        rsp -= 8;
        (rsp as *mut u64).write(0); // [+24]  r13
        rsp -= 8;
        (rsp as *mut u64).write(0); // [+16]  r14
        rsp -= 8;
        (rsp as *mut u64).write(0); // [+8]   r15

        // ── Слово RFLAGS, снимаемое `popfq` (младший адрес = итоговый rsp) ──
        rsp -= 8;
        (rsp as *mut u64).write(0x002u64); // [+0] RFLAGS-for-popfq (IF=0 invariant)

        let tcb = Tcb {
            pid,
            kernel_rsp: rsp,
            // Ядерный поток не привязан к пользовательскому адресному
            // пространству: даже если spawn вызван под временным CR3
            // (`with_user_space`), Tcb.cr3 должен быть PML4 ядра.
            cr3: vmm::kernel_pml4_phys(),
        };
        spawn(tcb);
        pid
    }
}

#[no_mangle]
pub extern "C" fn scheduler_tick_irq(current_rsp: u64) -> u64 {
    let tick = TICK_COUNT.fetch_add(1, Ordering::Relaxed);

    if tick % 100 == 0 {
        crate::trace!("Tick {} RSP=0x{:x}", tick, current_rsp);
    }

    let cur = current_pid();

    if (current_rsp & (1 << 47)) == 0 {
        crate::error!("[SCHED] RSP in user space! RSP=0x{:x}", current_rsp);
        crate::arch::cpu::halt_loop();
    }

    // Учёт тиков `/proc/stat`: засчитать ЭТОТ тик ровно одной корзине до любой
    // SAFETY: `current_rsp` — фрейм, который `irq32_stub` только что положил для
    // текущей задачи (168 байт на её приватном стеке ядра); проверка выше
    // доказала, что это указатель верхней половины, а прерывания замаскированы на
    let interrupted_cs =
        unsafe { (*(current_rsp as *const crate::arch::x86_64::linux::trap_frame::IrqFrame)).cs };
    crate::task::stat::charge(crate::task::stat::classify_tick(
        interrupted_cs,
        is_idle(cur),
        crate::arch::cpu::in_halt(),
    ));

    if is_idle(cur) {
        // Idle-задача была вытеснена: сохранить указатель её стека в явной
        save_idle_rsp(current_rsp);
    } else if take_exiting(cur) {
        // Текущая задача запросила выход (Requirement 12.4): НЕ возвращать её в
        crate::trace!("[SCHED] task {} exited", cur);
        pend_reap(cur);
    } else {
        // Сохранить FPU/SSE-состояние уходящей задачи до того, как его
        crate::task::fpu::save_if_user(cur, current_rsp);
        let cr3 = vmm::current_pml4_phys();
        // Доставка сигнала с пути тика: ПОСЛЕДНИЙ шанс для задачи, которая
        let tick = crate::arch::x86_64::linux::signal::tick_action(current_rsp);
        if tick == crate::arch::x86_64::linux::signal::TickAction::Kill {
            // Тик убил эту задачу (фатальное действие по умолчанию или её
            crate::trace!("[SCHED] task {} killed by tick-delivered signal", cur);
            drop_current_now();
        } else if take_stop_requested(cur) {
            // Задаче доставлен stop-сигнал (с пути тика выше или с пути возврата
            crate::trace!("[SCHED] task {} parked (stopped)", cur);
            park_stopped(cur, current_rsp, cr3);
        } else {
            requeue(Tcb {
                pid: cur,
                kernel_rsp: current_rsp,
                cr3,
            });
        }
    }

    // Освободить память ранее снятых задач (сначала старых, не больше одной за
    reap_exited_tasks();

    crate::arch::x86_64::apic::send_eoi();

    let next = match schedule() {
        Some(tcb) => tcb,
        None => {
            // Ничего не готово: запустить idle-задачу.
            set_current_pid(IDLE_PID);
            if !is_idle(cur) {
                crate::task::stat::count_context_switch();
            }
            let rsp = idle_rsp();
            check_frame("restore-idle", IDLE_PID, rsp);
            stamp_restore(IDLE_PID, rsp);
            return rsp;
        }
    };

    // Переключение считается, только когда возобновляется ДРУГАЯ задача: при
    if next.pid != cur {
        crate::task::stat::count_context_switch();
    }

    set_current_pid(next.pid);
    activate_task(next.pid);

    // Единая централизованная перезагрузка CR3 для вытесняющего пути
    unsafe {
        vmm::load_cr3(next.cr3);
    }

    // Вернуть FPU/SSE-состояние входящей задачи до её возобновления.
    crate::task::fpu::restore_if_user(next.pid, next.kernel_rsp);

    check_frame("restore-tick", next.pid, next.kernel_rsp);
    stamp_restore(next.pid, next.kernel_rsp);
    next.kernel_rsp
}

/// Кооперативно уступить CPU следующей готовой задаче (если есть).
pub fn yield_current() {
    // Каждый блокирующий цикл в ядре сходится сюда, поэтому сами уступающие
    crate::arch::x86_64::linux::watchdog_tick();
    // SAFETY: yield_switch сохраняет полный контекст этой задачи в канонической
    // раскладке фрейма, ставит её в очередь через `scheduler_yield_switch` и лишь
    // затем переключает стеки; позже задача возобновляется любым путём
    // восстановления.
    unsafe {
        crate::task::switch::yield_switch();
    }
}

/// Кооперативная точка для длинной работы ядра (распаковка `.deb`, большая
/// блочного I/O (см. инвариант 3 в AGENTS.md). Между транзакциями остаётся лишь
/// композитору. Эта точка делает окно явным: после отпускания локов задача
/// Вызывать только из обычного контекста задачи, не под удержанным локом и не
pub fn cooperative_checkpoint() {
    if !crate::arch::cpu::interrupts_enabled() {
        return;
    }
    // Только текущая задача готова — уступать некому; не трогаем очередь.
    if ready_count() <= 1 {
        return;
    }
    yield_current();
}

/// Половина планировщика в кооперативной уступке. Вызывается из asm
pub extern "C" fn scheduler_yield_switch(current_rsp: u64) -> u64 {
    let cur = current_pid();

    let next = match schedule() {
        Some(tcb) => tcb,
        // Больше нечего: возобновить собственный фрейм вызывающего — ЕСЛИ только
        None => {
            if !is_idle(cur) && take_stop_requested(cur) {
                crate::task::fpu::save_if_user(cur, current_rsp);
                crate::trace!("[SCHED] task {} parked (stopped, empty queue)", cur);
                park_stopped(cur, current_rsp, vmm::current_pml4_phys());
                set_current_pid(IDLE_PID);
                // Остановленная задача отдала CPU idle-задаче: настоящее
                crate::task::stat::count_context_switch();
                let rsp = idle_rsp();
                check_frame("restore-yield-idle", IDLE_PID, rsp);
                stamp_restore(IDLE_PID, rsp);
                return rsp;
            }
            return current_rsp;
        }
    };

    // Сохранить FPU/SSE-состояние уступающей задачи до того, как его перезапишет
    // что состоянием владеет ядро.
    crate::task::fpu::save_if_user(cur, current_rsp);

    // Поставить уступающую задачу в очередь ДО переключения стека (см. doc выше).
    if is_idle(cur) {
        save_idle_rsp(current_rsp);
    } else if take_stop_requested(cur) {
        crate::trace!("[SCHED] task {} parked (stopped)", cur);
        park_stopped(cur, current_rsp, vmm::current_pml4_phys());
    } else {
        requeue(Tcb {
            pid: cur,
            kernel_rsp: current_rsp,
            cr3: vmm::current_pml4_phys(),
        });
    }

    // Считать настоящее переключение задача-задача (счётчик, который сообщает
    if next.pid != cur {
        crate::task::stat::count_context_switch();
    }

    set_current_pid(next.pid);
    activate_task(next.pid);

    // Централизованная перезагрузка CR3 для кооперативного пути
    unsafe {
        vmm::load_cr3(next.cr3);
    }

    // Вернуть FPU/SSE-состояние входящей задачи до её возобновления.
    crate::task::fpu::restore_if_user(next.pid, next.kernel_rsp);

    check_frame("restore-yield", next.pid, next.kernel_rsp);
    stamp_restore(next.pid, next.kernel_rsp);
    next.kernel_rsp
}

/// Завершить вызывающую задачу и навсегда уступить планировщику.
/// Requirement 12.4: `SYS_EXIT` должен завершить *вызывающую задачу*, а
/// планировщик продолжает другие, — он НЕ должен останавливать весь CPU. При
/// Прерывания в цикле ОБЯЗАНЫ оставаться включёнными, иначе таймер не сработает и
pub fn request_exit(pid: u64) {
    crate::arch::cpu::without_interrupts(|| request_exit_locked(pid));
}

fn request_exit_locked(pid: u64) {
    crate::task::compat::remove_compat(pid);
    // Задача, уже лежащая в очереди, не должна вернуться в ring 3 с очищенным
    // TLS. В очередь reap передаём CR3 самой жертвы, как для STOPPED_TASKS.
    let queued = {
        let mut q = READY_QUEUE.lock();
        q.iter()
            .position(|t| t.pid == pid)
            .and_then(|i| q.remove(i))
    };
    if let Some(t) = queued {
        STOP_REQUESTED.lock().remove(&pid);
        pend_reap_with(pid, t.cr3);
        return;
    }
    if let Some((_rsp, cr3)) = take_stopped_frame(pid) {
        STOP_REQUESTED.lock().remove(&pid);
        crate::trace!("[SCHED] parked task {} killed", pid);
        pend_reap_with(pid, cr3);
        return;
    }
    mark_exiting(pid);
}

pub fn exit_current() -> ! {
    let pid = current_pid();
    if is_idle(pid) {
        crate::arch::cpu::halt_loop();
    }

    // Снести Linux-compat-состояние этого процесса. Для нативных задач (нет
    crate::task::compat::finish_compat_exit(pid);

    mark_exiting(pid);

    // Ждать вытеснения и снятия. Держать прерывания включёнными, чтобы тик мог
    loop {
        crate::arch::cpu::enable_interrupts();
        crate::arch::cpu::halt();
    }
}

/// Ядерный поток, чья функция входа вернулась, припарковался в
pub fn kernel_thread_finished() {
    let pid = current_pid();
    if !is_idle(pid) {
        mark_exiting(pid);
    }
}

/// Освободить дерево фреймов за `cr3`, когда ТЕКУЩАЯ задача — его эксклюзивный
/// владелец: это не PML4 ядра, он не разделён ни с одной живой задачей (потоки
/// пространство освобождалось под ним — page-table use-after-free, ждущий
pub fn drop_exclusive_user_space(cr3: u64) -> bool {
    if cr3 == 0 || cr3 == vmm::kernel_pml4_phys() {
        return false;
    }
    let me = current_pid();
    if let Some((pid, registry)) = cr3_referenced_by(cr3, me) {
        // Редко по построению (execve из CLONE_VM-группы потоков или припаркованный
        // SIGSTOP сосед): сказать, ПОЧЕМУ старый образ НЕ освобождён, а не оставлять
        crate::warn!(
            "[SCHED] user space 0x{:x} still referenced by {} task {} - not freeing (execve keeps it alive)",
            cr3,
            registry.name(),
            pid
        );
        return false;
    }
    vmm::drop_user_space(cr3);
    true
}

/// Первая живая задача (кроме `exclude_pid`), всё ещё работающая на `cr3`, и
/// реестр планировщика, где она найдена. Берёт три лока реестров ПО ОДНОМУ, в
fn cr3_referenced_by(cr3: u64, exclude_pid: u64) -> Option<(u64, as_refs::Registry)> {
    use as_refs::{AsRef, Registry};
    {
        let q = READY_QUEUE.lock();
        if let Some(pid) = as_refs::referencing_pid(
            cr3,
            exclude_pid,
            q.iter().map(|t| AsRef {
                pid: t.pid,
                cr3: t.cr3,
            }),
        ) {
            return Some((pid, Registry::Ready));
        }
    }
    {
        let s = STOPPED_TASKS.lock();
        if let Some(pid) = as_refs::referencing_pid(
            cr3,
            exclude_pid,
            s.iter().map(|(pid, (_rsp, cr3))| AsRef {
                pid: *pid,
                cr3: *cr3,
            }),
        ) {
            return Some((pid, Registry::Stopped));
        }
    }
    let r = PENDING_REAPS.lock();
    as_refs::referencing_pid(
        cr3,
        exclude_pid,
        r.iter().map(|(pid, reap)| AsRef {
            pid: *pid,
            cr3: reap.cr3,
        }),
    )
    .map(|pid| (pid, Registry::PendingReap))
}
