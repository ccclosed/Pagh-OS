//! Механизм доставки сигналов — ядерный клей между чистым ABI фрейма
//! ## Отправка: `kill(2)`, `tgkill` и групповая рассылка
//! ## Кратко о контракте регистров
#![allow(dead_code)]

use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

use super::check_user_ptr_writable;
use super::errno::Errno;
use super::regs::SavedRegs;
use super::signal_frame::{
    decode_rt_sigframe, default_action, encode_rt_sigframe, frame_location, handler_mask,
    is_user_handler, DefaultAction, RestoredFrame, RT_SIGFRAME_SIZE, SIGINFO_OFFSET, SIGKILL,
    SIG_DFL, SIG_IGN, UC_OFFSET, USER_RFLAGS,
};
use super::trap_frame::{plan_irq_delivery, IrqFrame};

use crate::task::compat;
use crate::task::scheduler;

/// Консервативный счётчик поставленных в очередь сигналов по всем процессам.
static PENDING_APPROX: AtomicU64 = AtomicU64::new(0);

// ─── Отправка ────────────────────────────────────────────────────────────────

/// Поставить сигнал `sig` процессу `pid` (примитив на один поток):
pub fn send_signal(pid: u64, sig: u64) -> Result<(), Errno> {
    if sig == 0 {
        return if compat::compat_exists(pid) {
            Ok(())
        } else {
            Err(Errno::ESRCH)
        };
    }
    if sig > super::signal_frame::SIGNAL_COUNT as u64 {
        return Err(Errno::EINVAL);
    }
    if !compat::compat_exists(pid) {
        return Err(Errno::ESRCH);
    }
    if sig == SIGKILL {
        force_terminate_group(pid, SIGKILL);
        return Ok(());
    }
    // ── эффекты stop/continue на времени генерации (см. doc выше) ──────────
    let tgid = compat::tgid_of(pid);
    if sig == super::signal_frame::SIGCONT {
        resume_group(tgid);
    } else if super::signal_frame::is_stop_signal(sig) {
        for member in compat::group_pids(tgid) {
            compat::clear_cont_pending(member);
        }
        if group_is_stopped(tgid) {
            crate::info!(
                "[signal] pid={} sig={} ignored: thread group {} is already stopped",
                pid,
                sig,
                tgid
            );
            return Ok(());
        }
    }
    if !compat::set_pending(pid, sig) {
        return Err(Errno::ESRCH);
    }
    PENDING_APPROX.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// Есть ли среди членов группы потоков `tgid` припаркованные в состоянии
fn group_is_stopped(tgid: u64) -> bool {
    compat::group_pids(tgid)
        .into_iter()
        .any(scheduler::is_stopped)
}

/// Генерация `SIGCONT` для группы потоков `tgid`: отбросить каждый ожидающий бит
/// никогда не держится между ними (AGENTS.md, инвариант 4).
fn resume_group(tgid: u64) {
    for member in compat::group_pids(tgid) {
        compat::clear_stop_pending(member);
        // Снять снимок состояния парковки ДО возобновления: только член,
        let was_parked = scheduler::is_stopped(member);
        if scheduler::resume_stopped(member) && was_parked {
            compat::note_child_continued(member);
            // Часы зависшего syscall перезапускаются: пауза не должна считаться
            super::inflight_refresh(member);
            crate::info!("[signal] pid={} resumed by SIGCONT", member);
        }
    }
}

/// Применить ДОСТАВЛЕННЫЙ stop-сигнал с диспозицией `SIG_DFL`: останавливается вся
fn begin_group_stop(sig: u64) {
    let pid = scheduler::current_pid();
    let tgid = compat::tgid_of(pid);
    let siblings: alloc::vec::Vec<u64> = compat::group_pids(tgid)
        .into_iter()
        .filter(|m| *m != pid)
        .collect();
    let parked = scheduler::stop_ready_pids(&siblings);
    compat::note_child_stopped(pid, sig);
    crate::info!(
        "[signal] pid={} sig={} stopping thread group {} ({} sibling(s) parked now, receiver parks at this return point)",
        pid,
        sig,
        tgid,
        parked
    );
    scheduler::mark_stop_requested(pid);
}

/// Доставка stop-сигнала на возврате из syscall: пометить группу остановленной,
fn stop_current_group(sig: u64) {
    begin_group_stop(sig);
    scheduler::yield_current();
}

/// Внешнее убийство группы потоков, которой принадлежит `pid`, с записью статуса
pub fn terminate_group(pid: u64, sig: u64) {
    force_terminate_group(pid, sig);
}

/// Установлен ли пользовательский обработчик для `sig` в группе потоков `pid` (а
pub fn has_handler_for(pid: u64, sig: u64) -> bool {
    compat::with_pid_compat(pid, |cs| {
        is_user_handler(&cs.sig.lock().handlers[(sig - 1) as usize])
    })
    .unwrap_or(false)
}

/// Внешнее убийство группы потоков, которой принадлежит `pid`, с записью статуса
fn force_terminate_group(pid: u64, sig: u64) {
    crate::arch::cpu::without_interrupts(|| terminate_locked(pid, sig));
}

fn terminate_locked(pid: u64, sig: u64) {
    let tgid = compat::tgid_of(pid);
    for member in compat::group_member_pids(tgid, pid) {
        scheduler::request_exit(member);
    }
    let code = (128u64 + sig) as u8;
    compat::set_exit_code_of(pid, code);
    // Удаляет compat-состояние и вставляет зомби wait4 с записанным выше кодом.
    compat::finish_compat_exit(pid);
    // Теперь no-op-удаление + фактическая пометка exiting.
    scheduler::request_exit(pid);
}

// ─── kill(2) ─────────────────────────────────────────────────────────────────

/// `kill(2)` (62): послать `sig` процессу, группе процессов или каждому процессу,
/// `kill::kill_args`, почему каждая ошибка возвращается там, где возвращается:
/// Локи (AGENTS.md, инвариант 4): [`resolve_kill_targets`] берёт один короткий
pub fn send_signal_to_pgid(pgid: u64, sig: u64) -> Result<(), Errno> {
    let targets = super::kill::pick_group_target(&compat::group_pids(pgid), pgid);
    match targets {
        Some(leader) => send_signal(leader, sig),
        None => Err(Errno::ESRCH),
    }
}

/// Послать `sig` КАЖДОЙ группе потоков в группе процессов `pgid`.
pub fn send_signal_to_pgid_all(pgid: u64, sig: u64) -> Result<(), Errno> {
    let members = compat::group_pids(pgid);
    if members.is_empty() {
        return Err(Errno::ESRCH);
    }
    // Один снимок реестра, затем группировка в памяти: `tgid_of` брал бы лок
    // заново на каждого члена, а инвариант 4 из AGENTS.md не пускает доставку под
    // локом.
    let mut groups: alloc::collections::BTreeMap<u64, alloc::vec::Vec<u64>> =
        alloc::collections::BTreeMap::new();
    for pid in members {
        groups.entry(compat::tgid_of(pid)).or_default().push(pid);
    }
    let mut sent = 0usize;
    for (tgid, pids) in groups {
        if let Some(target) = super::kill::pick_group_target(&pids, tgid) {
            if send_signal(target, sig).is_ok() {
                sent += 1;
            }
        }
    }
    if sent == 0 {
        Err(Errno::ESRCH)
    } else {
        Ok(())
    }
}

pub fn sys_kill(pid_raw: u64, sig_raw: u64) -> Result<u64, Errno> {
    let (target, sig) = super::kill::kill_args(
        super::kill::decode_pid(pid_raw),
        super::kill::decode_sig(sig_raw),
    )?;
    let targets = resolve_kill_targets(target);
    deliver_to_targets(&targets, sig)
}

/// Свести классифицированную цель `kill(2)` к точным pid, на которые ставится
/// снимка здесь; ничего не доставляется, пока их лок удерживается.
pub fn resolve_kill_targets(target: super::kill::KillTarget) -> alloc::vec::Vec<u64> {
    use super::kill::KillTarget;
    match target {
        // Положительный pid: адресуется точно (per-thread семантика — doc модуля
        KillTarget::Pid(pid) => alloc::vec![pid],
        // pid == 0: собственная группа процессов вызывающего.
        KillTarget::OwnGroup => {
            let pgid = compat::current_pgid();
            super::kill::pick_group_target(&compat::group_pids(pgid), pgid)
                .into_iter()
                .collect()
        }
        // pid < -1: группа процессов `-pid`.
        KillTarget::Group(pgid) => super::kill::pick_group_target(&compat::group_pids(pgid), pgid)
            .into_iter()
            .collect(),
        // pid == -1: каждый сигнализируемый процесс, кроме всей группы потоков
        KillTarget::All => {
            let own = compat::current_tgid();
            let mut groups: alloc::collections::BTreeMap<u64, alloc::vec::Vec<u64>> =
                alloc::collections::BTreeMap::new();
            for (pid, tgid) in compat::compat_pid_tgid_snapshot() {
                if tgid == own || pid == super::kill::INIT_PID {
                    continue;
                }
                groups.entry(tgid).or_default().push(pid);
            }
            groups
                .iter()
                .filter_map(|(tgid, members)| super::kill::pick_group_target(members, *tgid))
                .collect()
        }
    }
}

/// Политика прав: отправитель — effective uid ТЕКУЩЕГО процесса, а креденшелы
fn deliver_to_targets(targets: &[u64], sig: u64) -> Result<u64, Errno> {
    if targets.is_empty() {
        return Err(Errno::ESRCH);
    }
    let sender_euid = compat::current_creds().euid;
    let permitted: alloc::vec::Vec<u64> = targets
        .iter()
        .copied()
        .filter(|pid| match compat::creds_of(*pid) {
            Some(target) => super::kill::kill_permits(sender_euid, target.uid, target.euid),
            // Уже нет: пусть `send_signal` ответит ESRCH, а не переврал отказ прав
            None => true,
        })
        .collect();
    if permitted.is_empty() {
        return Err(Errno::EPERM);
    }
    let mut delivered = 0usize;
    let mut last_err = Errno::ESRCH;
    for pid in permitted {
        match send_signal(pid, sig) {
            Ok(()) => delivered += 1,
            Err(e) => last_err = e,
        }
    }
    if delivered == 0 {
        Err(last_err)
    } else {
        Ok(0)
    }
}

// ─── Доставка ────────────────────────────────────────────────────────────────

/// Несёт ли фрейм сохранённых регистров смысл входа `syscall`, которого требует
/// контракт доставки?
/// Это последняя линия защиты инварианта 2: точная половина — наблюдение
/// Дёшево, без лока и не может отвергнуть настоящий фрейм `syscall`.
fn frame_carries_syscall_view(regs: &SavedRegs) -> bool {
    regs.r11 & 0x2 != 0
}

/// Доставить ОДИН ожидающий сигнал текущего процесса, если какой-то доставим
pub fn deliver_one_pending_syscall(regs: &mut SavedRegs, result: u64) {
    if PENDING_APPROX.load(Ordering::Relaxed) == 0 {
        return;
    }
    let Some((sig, action, old_blocked, altstack)) = compat::pick_pending_signal() else {
        return;
    };
    PENDING_APPROX.fetch_sub(1, Ordering::Relaxed);

    if action.handler == SIG_IGN {
        return;
    }
    // Точная половина защиты инварианта 2: этот процесс хотя бы раз вошёл в
    // что требует контракт фрейма выше. Никогда не писать для него `rt_sigframe`;
    if compat::current_int80_entry() {
        if compat::note_int80_refused() {
            crate::warn!(
                "[signal] pid={} sig={} refused: int 0x80 entry path \
                 (AGENTS.md invariant 2) - no rt_sigframe written",
                scheduler::current_pid(),
                sig
            );
        }
        if action.handler == SIG_DFL && default_action(sig) == DefaultAction::Term {
            force_terminate_group(scheduler::current_pid(), sig);
        }
        return;
    }
    if action.handler == SIG_DFL {
        match default_action(sig) {
            DefaultAction::Term => {
                crate::info!(
                    "[signal] pid={} sig={} default-terminate (no handler)",
                    scheduler::current_pid(),
                    sig
                );
                // Расходится: завершает группу потоков с 128 + sig.
                super::misc::sys_exit_group(128 + sig);
            }
            DefaultAction::Stop => {
                // Stop — это ДЕЙСТВИЕ (Linux: «сама остановка ... выполняется как
                stop_current_group(sig);
                return;
            }
            _ => return,
        }
    }

    // Последняя линия защиты инварианта 2 (см. doc модуля): фрейм, который не мог
    if !frame_carries_syscall_view(regs) {
        crate::warn!(
            "[signal] pid={} sig={} refused: saved RFLAGS={:#x} lacks bit 1 - \
             not a syscall-entry frame, no rt_sigframe written",
            scheduler::current_pid(),
            sig,
            regs.r11
        );
        return;
    }

    // Пользовательский обработчик: построить фрейм ниже прерванного RSP.
    let user_rsp = unsafe { ((regs as *mut SavedRegs as *const u64).add(15)).read() };
    let frame = frame_location(user_rsp, &action, &altstack);
    if super::mem_sys::populate_user_out(frame, RT_SIGFRAME_SIZE).is_err()
        || check_user_ptr_writable(frame, RT_SIGFRAME_SIZE).is_err()
    {
        crate::warn!(
            "[signal] pid={} sig={} frame {:#x} unmapped -> SIGSEGV exit",
            scheduler::current_pid(),
            sig,
            frame
        );
        super::misc::sys_exit_group(128 + crate::arch::x86_64::linux::signal_frame::SIGSEGV);
    }

    let saved = crate::arch::x86_64::linux::signal_frame::SigFrameRegs {
        r8: regs.r8,
        r9: regs.r9,
        r10: regs.r10,
        r11: regs.r11,
        r12: regs.r12,
        r13: regs.r13,
        r14: regs.r14,
        r15: regs.r15,
        di: regs.rdi,
        si: regs.rsi,
        bp: regs.rbp,
        bx: regs.rbx,
        dx: regs.rdx,
        ax: result,
        cx: regs.rcx,
        sp: user_rsp,
        ip: regs.rcx,
        flags: regs.r11,
    };
    let mut buf = [0u8; RT_SIGFRAME_SIZE as usize];
    let restore = compat::with_current_compat(|cs| cs.suspend_mask.take())
        .flatten()
        .unwrap_or(old_blocked);
    encode_rt_sigframe(&mut buf, action.restorer, sig, &saved, restore, &altstack);
    // SAFETY: весь диапазон фрейма проверен как отображённый и доступный
    // пользователю через `check_user_ptr` выше, а задача эксклюзивно владеет своим
    // пользовательским стеком, пока выполняется.
    unsafe {
        ptr::copy_nonoverlapping(buf.as_ptr(), frame as *mut u8, buf.len());
        // Новый user RSP для стаба выхода syscall: база фрейма.
        ((regs as *mut SavedRegs as *mut u64).add(15)).write(frame);
    }
    regs.rdi = sig;
    regs.rsi = frame + SIGINFO_OFFSET;
    regs.rdx = frame + UC_OFFSET;
    regs.rcx = action.handler; // цель RIP для sysretq
    regs.r11 = USER_RFLAGS;
    regs.rax = result;
    compat::block_during_handler(handler_mask(sig, &action));
    crate::info!(
        "[signal] pid={} delivered sig={} handler={:#x} frame={:#x} (restorer={:#x})",
        scheduler::current_pid(),
        sig,
        action.handler,
        frame,
        action.restorer
    );
}

// ─── Доставка с тика таймера ─────────────────────────────────────────────────

/// Что путь возврата тика сделал с прерванной задачей.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TickAction {
    /// Делать нечего: нет доставимого сигнала либо прерванный фрейм — ядерный,
    None,
    /// Записан `rt_sigframe` и iret-фрейм переписан на месте; вызывающий обязан
    Delivered,
    /// Действие сигнала по умолчанию остановило задачу: решение о requeue должно
    Park,
    /// Задача завершена (фатальное действие по умолчанию или `rt_sigframe`,
    /// который не удалось разместить): вызывающий обязан снять её — никогда не
    Kill,
}

/// Обработать один ожидающий сигнал ТЕКУЩЕЙ задачи в точке возврата тика
/// ## Почему это отдельный путь от [`deliver_one_pending_syscall`]
pub fn tick_action(cur_rsp: u64) -> TickAction {
    if cur_rsp == 0 || PENDING_APPROX.load(Ordering::Relaxed) == 0 {
        return TickAction::None;
    }
    let pid = scheduler::current_pid();
    if !compat::compat_exists(pid) {
        return TickAction::None;
    }
    // SAFETY: единственный вызывающий — `scheduler_tick_irq`, передающий свой
    // `current_rsp` — фрейм, который `irq32_stub` положил на стек ядра ТЕКУЩЕЙ
    // задачи. Фрейм занимает 168 байт, отображён и не алиасится на время вызова
    // (у каждой задачи свой стек ядра, а тик идёт с замаскированными прерываниями,
    let frame = unsafe { &mut *(cur_rsp as *mut IrqFrame) };

    // (1) Что сделал бы ожидающий сигнал? Подсмотреть БЕЗ потребления.
    let Some((sig, action, _blocked, _alt)) = compat::peek_deliverable_signal() else {
        return TickAction::None;
    };

    if action.handler == SIG_DFL && default_action(sig) == DefaultAction::Term {
        let _ = compat::pick_pending_signal();
        PENDING_APPROX.fetch_sub(1, Ordering::Relaxed);
        crate::info!(
            "[signal] pid={} sig={} tick-delivered default-terminate (no handler)",
            pid,
            sig
        );
        // Записывает 128 + sig для wait4 и помечает задачу exiting; вызывающий
        force_terminate_group(pid, sig);
        return TickAction::Kill;
    }
    if action.handler == SIG_DFL && default_action(sig) == DefaultAction::Stop {
        let _ = compat::pick_pending_signal();
        PENDING_APPROX.fetch_sub(1, Ordering::Relaxed);
        begin_group_stop(sig);
        return TickAction::Park;
    }
    // SIG_DFL без работы в обработчике — Ignore (SIGCHLD, SIGURG, ...) и Cont
    // сигнал не должен строить rt_sigframe на handler=0 — иначе ядро
    // tick-путь обязан вести себя так же.
    if action.handler == SIG_DFL && super::signal_frame::default_action_is_silent(sig) {
        let _ = compat::pick_pending_signal();
        PENDING_APPROX.fetch_sub(1, Ordering::Relaxed);
        return TickAction::None;
    }
    // (3) Ядерный фрейм: пользовательского контекста здесь нет, поэтому НИЧЕГО
    if !frame.is_user_frame() {
        return TickAction::None;
    }
    if action.handler == SIG_IGN {
        let _ = compat::pick_pending_signal();
        PENDING_APPROX.fetch_sub(1, Ordering::Relaxed);
        return TickAction::None;
    }

    // (4) Потребить бит и доставить пользовательскому обработчику.
    let Some((taken, action, old_blocked, altstack)) = compat::pick_pending_signal() else {
        return TickAction::None;
    };
    PENDING_APPROX.fetch_sub(1, Ordering::Relaxed);
    if taken != sig {
        // Невозможно при замаскированных прерываниях (ничто другое не может
        // тронуть pending-набор процесса), но если случится, фрейм обязан строиться
        crate::error!(
            "[signal] pid={} tick delivery: peeked sig={} but picked sig={} - delivering the picked one",
            pid,
            sig,
            taken
        );
    }
    let user_rsp = frame.rsp;
    let frame_addr = frame_location(user_rsp, &action, &altstack);
    if super::mem_sys::populate_user_out(frame_addr, RT_SIGFRAME_SIZE).is_err()
        || check_user_ptr_writable(frame_addr, RT_SIGFRAME_SIZE).is_err()
    {
        crate::warn!(
            "[signal] pid={} sig={} tick delivery: frame {:#x} unmapped -> SIGSEGV exit",
            pid,
            taken,
            frame_addr
        );
        force_terminate_group(pid, super::signal_frame::SIGSEGV);
        return TickAction::Kill;
    }
    let saved = frame.user_context();
    let mut buf = [0u8; RT_SIGFRAME_SIZE as usize];
    encode_rt_sigframe(
        &mut buf,
        action.restorer,
        taken,
        &saved,
        old_blocked,
        &altstack,
    );
    // SAFETY: `check_user_ptr` выше доказал, что весь регион RT_SIGFRAME_SIZE
    // отображён и доступен пользователю, а задача эксклюзивно владеет своим
    // пользовательским стеком, пока она текущая (тик идёт на её стеке ядра).
    unsafe {
        ptr::copy_nonoverlapping(buf.as_ptr(), frame_addr as *mut u8, buf.len());
    }
    frame.enter_handler(&plan_irq_delivery(
        frame_addr,
        taken,
        action.handler,
        USER_RFLAGS,
    ));
    compat::block_during_handler(handler_mask(taken, &action));
    crate::info!(
        "[signal] pid={} tick-delivered sig={} handler={:#x} frame={:#x} (interrupted rip={:#x})",
        pid,
        taken,
        action.handler,
        frame_addr,
        saved.ip
    );
    TickAction::Delivered
}

// ─── rt_sigreturn ────────────────────────────────────────────────────────────

/// `rt_sigreturn` (15): восстановить прерванный контекст из `rt_sigframe`, на
pub fn sys_rt_sigreturn(regs: &mut SavedRegs) -> Result<u64, Errno> {
    let user_rsp = unsafe { ((regs as *mut SavedRegs as *const u64).add(15)).read() };
    check_user_ptr_writable(user_rsp, 304)?;
    let mut uc = [0u8; 304];
    // SAFETY: диапазон проверен выше; фрейм записан нами (или подделан
    // пользователем — Linux тоже доверяет; фрейм с нулевым IP отвергается ниже).
    unsafe {
        ptr::copy_nonoverlapping(user_rsp as *const u8, uc.as_mut_ptr(), uc.len());
    }
    let Some(RestoredFrame { regs: fr, mask }) = decode_rt_sigframe(&uc) else {
        crate::warn!("[signal] rt_sigreturn: null-IP frame at {:#x}", user_rsp);
        return Err(Errno::EINVAL);
    };
    regs.r8 = fr.r8;
    regs.r9 = fr.r9;
    regs.r10 = fr.r10;
    regs.r12 = fr.r12;
    regs.r13 = fr.r13;
    regs.r14 = fr.r14;
    regs.r15 = fr.r15;
    regs.rdi = fr.di;
    regs.rsi = fr.si;
    regs.rbp = fr.bp;
    regs.rbx = fr.bx;
    regs.rdx = fr.dx;
    regs.rcx = fr.ip; // RIP для sysretq
                      // `decode_rt_sigframe` уже проверил ip/sp и вымаскировал флаги до
    regs.r11 = fr.flags; // RFLAGS для sysretq
                         // SAFETY: per-task слот user-RSP — собственное хранилище этой задачи на
                         // стеке ядра (тот же слот, который переписывают execve/clone).
    unsafe {
        ((regs as *mut SavedRegs as *mut u64).add(15)).write(fr.sp);
    }
    compat::with_current_compat(|cs| cs.sig_blocked = mask);
    Ok(fr.ax)
}

// ─── Интроспекция циклов ожидания ────────────────────────────────────────────

/// Атомарная замена маски с ожиданием обработчика. Временная маска нужна
/// до выбора сигнала; прежняя возвращается в ucontext обработчика.
pub fn sys_rt_sigsuspend(set: u64, size: u64) -> Result<u64, Errno> {
    if size != 8 {
        return Err(Errno::EINVAL);
    }
    super::check_user_ptr(set, 8)?;
    // SAFETY: проверены восемь байтов sigset_t; выравнивание не требуется.
    let mask =
        unsafe { ptr::read_unaligned(set as *const u64) } & !super::signal_frame::UNBLOCKABLE_MASK;
    compat::with_current_compat(|cs| {
        cs.suspend_mask = Some(cs.sig_blocked);
        cs.sig_blocked = mask;
    })
    .ok_or(Errno::EINVAL)?;
    loop {
        if let Some((sig, action, _, _)) = compat::peek_deliverable_signal() {
            if is_user_handler(&action)
                || (action.handler == SIG_DFL && default_action(sig) == DefaultAction::Term)
            {
                return Err(Errno::EINTR);
            }
            if compat::pick_pending_signal().is_some() {
                PENDING_APPROX.fetch_sub(1, Ordering::Relaxed);
                if action.handler == SIG_DFL && default_action(sig) == DefaultAction::Stop {
                    stop_current_group(sig);
                }
            }
        } else {
            scheduler::yield_current();
        }
    }
}

/// Есть ли у ТЕКУЩЕГО процесса сигнал, который был бы доставлен на следующем
pub fn has_deliverable_current() -> bool {
    if PENDING_APPROX.load(Ordering::Relaxed) == 0 {
        return false;
    }
    compat::with_current_compat(|cs| cs.sig_pending & !cs.sig_blocked != 0).unwrap_or(false)
}

/// Установлен ли у ТЕКУЩЕГО процесса ПОЛЬЗОВАТЕЛЬСКИЙ обработчик для `sig`?
pub fn current_has_handler(sig: u64) -> Option<bool> {
    compat::current_action(sig).map(|a| is_user_handler(&a))
}

/// Снимок диспозиции для `sig` в ТЕКУЩЕМ процессе (используется чтением oldact в
pub fn current_action_clone(
    sig: u64,
) -> Option<crate::arch::x86_64::linux::signal_frame::SignalAction> {
    compat::current_action(sig)
}
