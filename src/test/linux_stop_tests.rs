use crate::arch::x86_64::linux::process_sys::{sys_wait4, WCONTINUED, WNOHANG, WUNTRACED};
use crate::arch::x86_64::linux::regs::SavedRegs;
use crate::arch::x86_64::linux::signal;
use crate::arch::x86_64::linux::signal_frame::{sigbit, SIGCONT, SIGKILL, SIGSTOP, SIGTSTP};
use crate::memory::{pmm, vmm};
use crate::task::compat::{self, CompatState};
use crate::task::fd::FdTable;
use crate::task::scheduler;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use x86_64::structures::paging::PageTableFlags;

/// User-accessible scratch page for the `wait4` status word: the syscall
const STATUS_VA: u64 = 0x0000_4000_0000_0000;

/// Incremented by the CPU-bound test task; frozen while it is parked.
static SPIN_COUNT: AtomicU64 = AtomicU64::new(0);
/// Set by the resumer when it observes the target parked.
static RESUMER_SAW_PARKED: AtomicBool = AtomicBool::new(false);
/// The pid the resumer must `SIGCONT` (set before it is spawned).
static RESUMER_TARGET: AtomicU64 = AtomicU64::new(0);

/// CPU-bound kernel thread: the "no syscalls at all" case that only a
fn spin_entry() {
    loop {
        SPIN_COUNT.fetch_add(1, Ordering::Relaxed);
    }
}

/// Wait for the actual stop state, then resume. A fixed delay races with
/// preemption during the delivery path's logging on a busy/TCG guest.
/// On timeout still send SIGCONT so a failing test cannot strand the caller.
fn resumer_entry() {
    let target = RESUMER_TARGET.load(Ordering::Relaxed);
    let deadline = scheduler::ticks().saturating_add(crate::arch::x86_64::apic::ms_to_ticks(2000));
    loop {
        if scheduler::is_stopped(target) {
            RESUMER_SAW_PARKED.store(true, Ordering::Relaxed);
            break;
        }
        if scheduler::ticks() >= deadline {
            break;
        }
        scheduler::sleep_ticks(1);
    }
    let _ = signal::send_signal(target, SIGCONT);
}

/// A synthetic compat state for `pid` so the REAL signal paths (`send_signal`,
fn install_fake(pid: u64, ppid: u64, waitable: bool) {
    let mut st = CompatState::new(
        FdTable::with_standard_streams(),
        Arc::new(crate::sync::spinlock::Spinlock::new(
            crate::arch::x86_64::linux::mem::VmRegionSet::new(0, 0),
        )),
        pid,
    );
    st.tgid = pid;
    st.ppid = ppid;
    st.waitable = waitable;
    compat::install_compat(pid, st);
}

/// Map (if not already there) the user-accessible status page. Returns the
fn map_status_page() -> Option<u64> {
    if vmm::virt_to_phys(STATUS_VA).is_some() {
        return None;
    }
    let frame = pmm::alloc_frame()?;
    // SAFETY: the frame was just allocated and is reachable through the HHDM.
    unsafe {
        core::ptr::write_bytes(vmm::phys_to_virt(frame) as *mut u8, 0, 4096);
    }
    let flags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::USER_ACCESSIBLE
        | PageTableFlags::NO_EXECUTE;
    if vmm::map(frame, STATUS_VA, flags).is_err() {
        pmm::free_frame(frame);
        return None;
    }
    Some(frame)
}

fn unmap_status_page(frame: Option<u64>) {
    if let Some(frame) = frame {
        let _ = vmm::unmap(STATUS_VA);
        pmm::free_frame(frame);
    }
}

/// Run `wait4(pid, &status, options, 0)` against the scratch page and return
fn wait_status(pid: u64, options: u64) -> Option<u32> {
    let frame = map_status_page();
    if frame.is_none() && vmm::virt_to_phys(STATUS_VA).is_none() {
        assert_kernel!(false, "stop-test: scratch status page allocation failed");
        return None;
    }
    let r = sys_wait4(pid, STATUS_VA, options, 0);
    // SAFETY: the page is mapped, writable, user-accessible and zeroed; the
    // syscall wrote at most 4 bytes into it.
    let out = unsafe { core::ptr::read_unaligned(STATUS_VA as *const u32) };
    unmap_status_page(frame);
    match r {
        Ok(child) if child == pid => Some(out),
        Ok(0) => Some(0),
        _ => None,
    }
}

/// Park `pid` exactly the way the delivery path does, from an OUTSIDE context:
fn park(pid: u64) {
    scheduler::mark_stop_requested(pid);
    let _ = scheduler::stop_ready_pids(&[pid]);
    assert_kernel!(scheduler::is_stopped(pid), "stop-test: task is parked");
}

pub fn stop_continue_and_kill() {
    super::with_scratch_user_space(stop_continue_and_kill_inner);
}

fn stop_continue_and_kill_inner() {
    let me = scheduler::current_pid();

    // ── A. Scheduler-level stop/continue on a CPU-bound task ────────────
    // pool is empty, and a panic takes the whole machine with it (and with it the
    let free_before = crate::memory::pmm::free_frames();
    crate::kprintln!(
        "[stop-test] free PMM frames before spawning (need {}): {}",
        2 * crate::memory::layout::KERNEL_STACK_PAGES,
        free_before
    );
    if free_before < (2 * crate::memory::layout::KERNEL_STACK_PAGES + 8) as usize {
        assert_kernel!(
                false,
                "stop-test: PMM starved - the two kernel threads this routine needs cannot be spawned; the suite leaks frames, the SIGSTOP/SIGCONT feature itself is not implicated (see the free-frames line above)"
            );
        return;
    }
    SPIN_COUNT.store(0, Ordering::Relaxed);
    let pid = scheduler::kernel_thread_spawn(spin_entry);
    install_fake(pid, me, true);

    scheduler::sleep_ticks(20);
    let running = SPIN_COUNT.load(Ordering::Relaxed);
    assert_kernel!(running > 0, "stop-test: the CPU-bound task rotated");
    assert_kernel!(
        !scheduler::is_stopped(pid),
        "stop-test: it is not stopped yet"
    );

    park(pid);
    let frozen = SPIN_COUNT.load(Ordering::Relaxed);
    scheduler::sleep_ticks(30);
    assert_kernel!(
        SPIN_COUNT.load(Ordering::Relaxed) == frozen,
        "stop-test: a parked task does not rotate"
    );
    assert_kernel!(
        scheduler::current_pid() != pid,
        "stop-test: a parked task is never made current"
    );

    // A stop signal generated for an already-stopped group is consumed, not
    assert_eq_kernel!(
        signal::send_signal(pid, SIGSTOP),
        Ok(()),
        "stop-test: SIGSTOP to a stopped group is accepted"
    );
    assert_eq_kernel!(
        compat::pending_of(pid) & sigbit(SIGSTOP),
        0,
        "stop-test: SIGSTOP to a stopped group leaves no pending bit"
    );

    // SIGCONT resumes at generation time (unconditional).
    assert_eq_kernel!(
        signal::send_signal(pid, SIGCONT),
        Ok(()),
        "stop-test: SIGCONT is accepted"
    );
    assert_kernel!(
        !scheduler::is_stopped(pid),
        "stop-test: SIGCONT unparked the task"
    );
    scheduler::sleep_ticks(30);
    assert_kernel!(
        SPIN_COUNT.load(Ordering::Relaxed) > frozen,
        "stop-test: the resumed task rotates again"
    );

    // SIGCONT also discards pending stop-class signals of the group.
    assert_eq_kernel!(
        signal::send_signal(pid, SIGTSTP),
        Ok(()),
        "stop-test: SIGTSTP is queued for a running task"
    );
    assert_kernel!(
        compat::pending_of(pid) & sigbit(SIGTSTP) != 0,
        "stop-test: SIGTSTP is pending"
    );
    assert_eq_kernel!(
        signal::send_signal(pid, SIGCONT),
        Ok(()),
        "stop-test: SIGCONT is accepted for a running task"
    );
    assert_eq_kernel!(
        compat::pending_of(pid) & sigbit(SIGTSTP),
        0,
        "stop-test: SIGCONT discarded the pending stop signal"
    );

    // Killing a PARKED task: out of STOPPED_TASKS, reaped with its own cr3,
    park(pid);
    assert_eq_kernel!(
        signal::send_signal(pid, SIGKILL),
        Ok(()),
        "stop-test: SIGKILL is accepted"
    );
    assert_kernel!(
        !scheduler::is_stopped(pid),
        "stop-test: the killed parked task left STOPPED_TASKS"
    );
    assert_kernel!(
        !compat::compat_exists(pid),
        "stop-test: the killed task's compat state was torn down"
    );
    assert_eq_kernel!(
        wait_status(pid, 0),
        Some(137u32 << 8),
        "stop-test: wait4 reports 128+SIGKILL for the killed stopped task"
    );

    // ── B. The DELIVERY path itself: a delivered SIGSTOP parks THIS task ──
    // The synthetic state must not be waitable, so this stop does not leave a
    install_fake(me, 1, false);
    RESUMER_TARGET.store(me, Ordering::Relaxed);
    RESUMER_SAW_PARKED.store(false, Ordering::Relaxed);
    let _resumer = scheduler::kernel_thread_spawn(resumer_entry);
    assert_eq_kernel!(
        signal::send_signal(me, SIGSTOP),
        Ok(()),
        "stop-test: SIGSTOP queued for the running selftest task"
    );
    let mut regs = SavedRegs::default();
    regs.r11 = 0x202; // a well-formed syscall-entry frame (RFLAGS bit 1)
                      // Parks us here (inside `signal::stop_current_group`) until the
    signal::deliver_one_pending_syscall(&mut regs, 0);
    assert_kernel!(
        RESUMER_SAW_PARKED.load(Ordering::Relaxed),
        "stop-test: the resumer observed this task parked by the delivery path"
    );
    assert_kernel!(
        !scheduler::is_stopped(me),
        "stop-test: the resumer's SIGCONT brought this task back"
    );
    assert_eq_kernel!(
        compat::pending_of(me) & sigbit(SIGSTOP),
        0,
        "stop-test: the delivered SIGSTOP was consumed exactly once"
    );
    compat::remove_compat(me);

    // ── C. wait4 stop/continue reports ───────────────────────────────────
    const FAKE_CHILD: u64 = 0x7F00_0011;
    install_fake(FAKE_CHILD, me, true);
    compat::note_child_stopped(FAKE_CHILD, SIGSTOP);
    assert_eq_kernel!(
        wait_status(FAKE_CHILD, WUNTRACED),
        Some((SIGSTOP as u32) << 8 | 0x7f),
        "stop-test: WUNTRACED reports (stopsig << 8) | 0x7f"
    );
    assert_eq_kernel!(
        wait_status(FAKE_CHILD, WUNTRACED | WNOHANG),
        Some(0),
        "stop-test: the stop report is consumed exactly once"
    );
    compat::note_child_continued(FAKE_CHILD);
    assert_eq_kernel!(
        wait_status(FAKE_CHILD, WCONTINUED),
        Some(0xffff),
        "stop-test: WCONTINUED reports 0xffff"
    );
    assert_eq_kernel!(
        wait_status(FAKE_CHILD, WCONTINUED | WNOHANG),
        Some(0),
        "stop-test: the continue report is consumed exactly once"
    );
    assert_eq_kernel!(
        wait_status(FAKE_CHILD, WNOHANG),
        Some(0),
        "stop-test: without WUNTRACED/WCONTINUED nothing is reported"
    );
    compat::remove_compat(FAKE_CHILD);
}
