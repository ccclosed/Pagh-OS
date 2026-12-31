use crate::arch::x86_64::linux::errno::Errno;
use crate::arch::x86_64::linux::io_sys::{sys_ioctl, sys_read, sys_write};
use crate::arch::x86_64::linux::signal;
use crate::arch::x86_64::linux::signal_frame::{sigbit, SIGTSTP, SIGTTIN, SIGTTOU};
use crate::arch::x86_64::linux::tty::{TIOCGPGRP, TIOCSPGRP};
use crate::drivers::tty as ktty;
use crate::memory::{pmm, vmm};
use crate::task::compat::{self, CompatState};
use crate::task::fd::FdTable;
use crate::task::scheduler;
use alloc::sync::Arc;
use x86_64::structures::paging::PageTableFlags;

/// User-accessible scratch page for the ioctl `int` argument and the zero
const SCRATCH_VA: u64 = 0x0000_4001_0000_0000;

/// Pids that `scheduler::next_pid` never produces (it counts up from 1) and
const JOB_A: u64 = 0x7E00_0001;
const JOB_B: u64 = 0x7E00_0002;
const JOB_C: u64 = 0x7E00_0003;
/// The process group JOB_A/JOB_B share (JOB_A is its leader).
const GROUP: u64 = JOB_A;
/// A second, unrelated process group (JOB_C is its leader).
const OTHER_GROUP: u64 = JOB_C;
/// A group that was never installed.
const ABSENT: u64 = 0x7E00_00FF;

/// A minimal synthetic compat state (no VM bookkeeping; the signal and fd
fn synth(tid: u64, tgid: u64, pgid: u64) -> CompatState {
    let mut st = CompatState::new(
        FdTable::with_standard_streams(),
        Arc::new(crate::sync::spinlock::Spinlock::new(
            crate::arch::x86_64::linux::mem::VmRegionSet::new(0, 0),
        )),
        tid,
    );
    st.tgid = tgid;
    st.pgid = pgid;
    st
}

/// Map the scratch page if it is not mapped yet; returns the frame to free.
fn map_scratch() -> Option<u64> {
    if vmm::virt_to_phys(SCRATCH_VA).is_some() {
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
    if vmm::map(frame, SCRATCH_VA, flags).is_err() {
        pmm::free_frame(frame);
        return None;
    }
    Some(frame)
}

fn unmap_scratch(frame: Option<u64>) {
    if let Some(frame) = frame {
        let _ = vmm::unmap(SCRATCH_VA);
        pmm::free_frame(frame);
    }
}

/// Write a 32-bit pgid into the scratch page.
fn put_pgid(pgid: u32) {
    // SAFETY: SCRATCH_VA is mapped writable by `map_scratch`.
    unsafe {
        core::ptr::write_unaligned(SCRATCH_VA as *mut u32, pgid);
    }
}

/// Read the 32-bit pgid back out of the scratch page.
fn get_pgid() -> u32 {
    // SAFETY: SCRATCH_VA is mapped readable by `map_scratch`.
    unsafe { core::ptr::read_unaligned(SCRATCH_VA as *const u32) }
}

/// Stop-class signals that the background terminal checks queue on the
const TEST_STOP_BLOCK: u64 = sigbit(SIGTTIN) | sigbit(SIGTTOU) | sigbit(SIGTSTP);

/// Clear the calling task's pending bits through the registry (blocked bits
fn clear_own_pending(me: u64) {
    if let Some(mut st) = compat::remove_compat(me) {
        st.sig_pending = 0;
        compat::install_compat(me, st);
    }
}

pub fn foreground_group_and_access_control() {
    super::with_scratch_user_space(foreground_group_and_access_control_inner);
}

fn foreground_group_and_access_control_inner() {
    // ── Save the live terminal state ────────────────────────────────────
    let saved_fg = ktty::foreground_pgid();
    let saved_tostop = ktty::tostop();
    let me = scheduler::current_pid();
    let shell = ktty::shell_pgid();

    // The terminal starts owned by the shell, and the shell's own group is
    assert_eq_kernel!(
        ktty::foreground_pgid(),
        shell,
        "the terminal starts owned by the shell's own process group"
    );

    // ── Synthetic registry: the caller + two process groups ─────────────
    let mut mine = synth(me, me, GROUP);
    mine.tty_job = true;
    mine.sig_blocked |= TEST_STOP_BLOCK;
    compat::install_compat(me, mine);
    compat::install_compat(JOB_A, synth(JOB_A, JOB_A, GROUP));
    // A SECOND thread group inside the same process group: this is the case
    compat::install_compat(JOB_B, synth(JOB_B, JOB_B, GROUP));
    compat::install_compat(JOB_C, synth(JOB_C, JOB_C, OTHER_GROUP));

    let frame = map_scratch();
    assert_kernel!(frame.is_some(), "scratch user page mapped");

    // ── A. The two ioctls through the real syscall surface ──────────────
    ktty::set_foreground_pgid(OTHER_GROUP);
    put_pgid(0);
    assert_eq_kernel!(
        sys_ioctl(0, TIOCGPGRP, SCRATCH_VA),
        Ok(0),
        "TIOCGPGRP answers on the terminal"
    );
    assert_eq_kernel!(
        get_pgid() as u64,
        OTHER_GROUP,
        "TIOCGPGRP reports the terminal's foreground group, not the caller"
    );

    // A live group in another thread group is accepted.
    put_pgid(GROUP as u32);
    assert_eq_kernel!(
        sys_ioctl(0, TIOCSPGRP, SCRATCH_VA),
        Ok(0),
        "TIOCSPGRP accepts a live target group"
    );
    assert_eq_kernel!(
        ktty::foreground_pgid(),
        GROUP,
        "TIOCSPGRP moved the foreground group"
    );

    // The shell's own group is accepted even though it has no compat member.
    put_pgid(shell as u32);
    assert_eq_kernel!(
        sys_ioctl(0, TIOCSPGRP, SCRATCH_VA),
        Ok(0),
        "TIOCSPGRP accepts the shell's own group"
    );
    assert_eq_kernel!(ktty::foreground_pgid(), shell, "fg == shell group");

    // A negative C `int` is EINVAL; group 0 and a dead group are EPERM; the
    put_pgid(0xFFFF_FFFF);
    assert_eq_kernel!(
        sys_ioctl(0, TIOCSPGRP, SCRATCH_VA),
        Err(Errno::EINVAL),
        "TIOCSPGRP with a negative pgid is EINVAL"
    );
    put_pgid(0);
    assert_eq_kernel!(
        sys_ioctl(0, TIOCSPGRP, SCRATCH_VA),
        Err(Errno::EPERM),
        "TIOCSPGRP to group 0 is EPERM"
    );
    put_pgid(ABSENT as u32);
    assert_eq_kernel!(
        sys_ioctl(0, TIOCSPGRP, SCRATCH_VA),
        Err(Errno::EPERM),
        "TIOCSPGRP to a group with no live member is EPERM (the session check pagh cannot make)"
    );
    assert_eq_kernel!(
        ktty::foreground_pgid(),
        shell,
        "a refused TIOCSPGRP left the foreground group alone"
    );

    // ── B. Background read: SIGTTIN + EINTR ─────────────────────────────
    ktty::set_foreground_pgid(OTHER_GROUP);
    ktty::set_tostop(true);
    clear_own_pending(me);
    assert_eq_kernel!(
        sys_read(0, SCRATCH_VA, 0),
        Err(Errno::EINTR),
        "a background job's terminal read fails with EINTR"
    );
    assert_kernel!(
        compat::pending_of(me) & sigbit(SIGTTIN) != 0,
        "the background read queued SIGTTIN on the caller's process group"
    );
    clear_own_pending(me);

    // ── C. Background write: SIGTTOU + EINTR iff TOSTOP ─────────────────
    assert_eq_kernel!(
        sys_write(1, SCRATCH_VA, 0),
        Err(Errno::EINTR),
        "a background job's terminal write fails with EINTR under TOSTOP"
    );
    assert_kernel!(
        compat::pending_of(me) & sigbit(SIGTTOU) != 0,
        "the background write queued SIGTTOU"
    );
    clear_own_pending(me);
    ktty::set_tostop(false);
    assert_eq_kernel!(
        sys_write(1, SCRATCH_VA, 0),
        Ok(0),
        "with TOSTOP clear a background write goes through (Linux semantics)"
    );
    assert_kernel!(
        compat::pending_of(me) & sigbit(SIGTTOU) == 0,
        "no SIGTTOU was queued with TOSTOP clear"
    );

    // ── D. The foreground group is never stopped ────────────────────────
    ktty::set_tostop(true);
    ktty::set_foreground_pgid(GROUP);
    clear_own_pending(me);
    assert_eq_kernel!(
        sys_read(0, SCRATCH_VA, 0),
        Ok(0),
        "the foreground job's read is allowed (count 0 = no keystroke consumed)"
    );
    assert_eq_kernel!(
        sys_write(1, SCRATCH_VA, 0),
        Ok(0),
        "the foreground job's write is allowed"
    );
    assert_eq_kernel!(
        compat::pending_of(me),
        0,
        "the foreground job accumulated no terminal signal"
    );

    // ── E. A kernel-spawned non-job is exempt ───────────────────────────
    // verification binary or the selftest harness looks like. It must keep
    let mut plain = synth(me, me, GROUP);
    plain.sig_blocked |= TEST_STOP_BLOCK;
    compat::install_compat(me, plain);
    ktty::set_foreground_pgid(OTHER_GROUP);
    clear_own_pending(me);
    assert_eq_kernel!(
        sys_read(0, SCRATCH_VA, 0),
        Ok(0),
        "a non-job (kernel-spawned) process is not stopped by the terminal"
    );
    assert_eq_kernel!(
        sys_write(1, SCRATCH_VA, 0),
        Ok(0),
        "a non-job's terminal write is not stopped either"
    );

    // ── F. A group signal reaches EVERY thread group of the pgid ────────
    assert_kernel!(
        signal::send_signal_to_pgid_all(GROUP, SIGTSTP).is_ok(),
        "SIGTSTP to the group is delivered"
    );
    assert_kernel!(
        compat::pending_of(JOB_A) & sigbit(SIGTSTP) != 0,
        "the group leader received SIGTSTP"
    );
    assert_kernel!(
            compat::pending_of(JOB_B) & sigbit(SIGTSTP) != 0,
            "the SECOND thread group in the same process group received SIGTSTP (the old path stopped only one pid)"
        );
    assert_kernel!(
        compat::pending_of(JOB_C) & sigbit(SIGTSTP) == 0,
        "a process in another group was not signalled"
    );
    assert_eq_kernel!(
        signal::send_signal_to_pgid_all(ABSENT, SIGTSTP),
        Err(Errno::ESRCH),
        "a group with no live member is ESRCH"
    );

    // ── Cleanup: the registry sees exactly what it saw before ───────────
    unmap_scratch(frame);
    compat::remove_compat(me);
    compat::remove_compat(JOB_A);
    compat::remove_compat(JOB_B);
    compat::remove_compat(JOB_C);
    ktty::set_tostop(saved_tostop);
    ktty::set_foreground_pgid(saved_fg);
    assert_kernel!(
        !compat::compat_exists(JOB_A)
            && !compat::compat_exists(JOB_B)
            && !compat::compat_exists(JOB_C)
            && !compat::compat_exists(me),
        "synthetic compat states were removed"
    );
}

/// Per-session tty: у boot-консоли (0) и окна (1) РАЗНЫЕ foreground-группы,
pub fn per_session_terminals_and_winsize() {
    super::with_scratch_user_space(per_session_terminals_and_winsize_inner);
}

fn per_session_terminals_and_winsize_inner() {
    use crate::arch::x86_64::linux::signal_frame::SIGWINCH;
    use crate::arch::x86_64::linux::tty::{decode_winsize, encode_winsize, Winsize};

    let me = scheduler::current_pid();
    // ── Save ────────────────────────────────────────────────────────────
    let fg0 = ktty::foreground_pgid_for(0);
    let fg1 = ktty::foreground_pgid_for(1);
    let tostop0 = ktty::tostop_for(0);
    let tostop1 = ktty::tostop_for(1);
    let ws0 = ktty::winsize_for(0);
    let ws1 = ktty::winsize_for(1);
    let fgpid0 = crate::drivers::ps2_kbd::fg_pid(0);
    let fgpid1 = crate::drivers::ps2_kbd::fg_pid(1);

    // ── Synthetic groups in two SESSIONS ────────────────────────────────
    let win_group = JOB_A;
    let boot_group = JOB_C;
    let mut a = synth(JOB_A, JOB_A, win_group);
    a.sig_blocked |= sigbit(SIGWINCH);
    let mut b = synth(JOB_B, JOB_B, win_group);
    b.sig_blocked |= sigbit(SIGWINCH);
    let mut c = synth(JOB_C, JOB_C, boot_group);
    c.sig_blocked |= sigbit(SIGWINCH);
    compat::install_compat(JOB_A, a);
    compat::install_compat(JOB_B, b);
    compat::install_compat(JOB_C, c);
    // The ioctls need a compat caller (fd resolution goes through it).
    let frame = map_scratch();
    assert_kernel!(frame.is_some(), "winsize scratch page mapped");
    compat::install_compat(me, synth(me, me, boot_group));

    // ── A. Foreground groups are per session ────────────────────────────
    ktty::set_foreground_pgid_for(0, boot_group);
    ktty::set_foreground_pgid_for(1, win_group);
    assert_eq_kernel!(
        ktty::foreground_pgid_for(0),
        boot_group,
        "session 0 kept its own foreground group"
    );
    assert_eq_kernel!(
        ktty::foreground_pgid_for(1),
        win_group,
        "session 1 owns a DIFFERENT foreground group (not one global tty)"
    );
    ktty::set_foreground_pgid_for(0, fg0);
    assert_eq_kernel!(
        ktty::foreground_pgid_for(1),
        win_group,
        "moving boot's foreground group left the window's alone"
    );

    // ── B. TOSTOP is per session ────────────────────────────────────────
    ktty::set_tostop_for(1, true);
    assert_kernel!(
        ktty::tostop_for(1),
        "session 1 can enable TOSTOP for its own background writes"
    );
    assert_kernel!(
        !ktty::tostop_for(0),
        "enabling TOSTOP in the window did not leak to the boot terminal"
    );
    ktty::set_tostop_for(1, tostop1);

    // ── C. Winsize per session + SIGWINCH to that session's fg ─────────
    let new_ws = Winsize {
        rows: ws1.rows.wrapping_add(3),
        cols: ws1.cols.wrapping_add(5),
        xpixel: 1000,
        ypixel: 700,
    };
    assert_kernel!(
        ktty::set_winsize_for(1, new_ws),
        "a changed window winsize reports a change (SIGWINCH is armed)"
    );
    assert_eq_kernel!(
        ktty::winsize_for(1),
        new_ws,
        "session 1 stores the new winsize"
    );
    assert_eq_kernel!(
        ktty::winsize_for(0),
        ws0,
        "boot winsize did not move with the window's"
    );
    assert_kernel!(
        compat::pending_of(JOB_A) & sigbit(SIGWINCH) != 0,
        "SIGWINCH was queued to session 1's foreground group"
    );
    assert_kernel!(
        compat::pending_of(JOB_C) & sigbit(SIGWINCH) == 0,
        "a process in session 0's foreground group received no SIGWINCH"
    );
    // Idempotent TIOCSWINSZ: same size, no second SIGWINCH.
    if let Some(mut st) = compat::remove_compat(JOB_A) {
        st.sig_pending = 0;
        compat::install_compat(JOB_A, st);
    }
    assert_kernel!(
        !ktty::set_winsize_for(1, new_ws),
        "setting the SAME winsize again is not a resize (no SIGWINCH)"
    );
    assert_kernel!(
        compat::pending_of(JOB_A) & sigbit(SIGWINCH) == 0,
        "an unchanged TIOCSWINSZ queued no SIGWINCH"
    );

    // ── D. TIOCGWINSZ on fd 0 reflects the CALLER's session ────────────
    let boot_ws = Winsize {
        rows: ws0.rows.max(30).wrapping_add(1),
        cols: ws0.cols.max(90).wrapping_add(1),
        xpixel: 0,
        ypixel: 0,
    };
    ktty::set_winsize_for(0, boot_ws);
    assert_eq_kernel!(
        sys_ioctl(0, crate::arch::x86_64::linux::tty::TIOCGWINSZ, SCRATCH_VA),
        Ok(0),
        "TIOCGWINSZ answers on the boot terminal"
    );
    // SAFETY: SCRATCH_VA mapped USER_ACCESSIBLE writable; kernel reads it.
    let raw = unsafe {
        core::slice::from_raw_parts(
            SCRATCH_VA as *const u8,
            crate::arch::x86_64::linux::tty::WINSIZE_SIZE,
        )
    };
    assert_eq_kernel!(
        decode_winsize(raw),
        Some(boot_ws),
        "TIOCGWINSZ reported the boot terminal's own winsize"
    );
    assert_eq_kernel!(
        encode_winsize(&new_ws)[0..2],
        new_ws.rows.to_le_bytes(),
        "winsize wire layout is Linux struct winsize"
    );

    // ── E. fg-pid, Ctrl-latches and stdin queues are per session ───────
    crate::drivers::ps2_kbd::set_fg_pid(1, JOB_A);
    assert_eq_kernel!(
        crate::drivers::ps2_kbd::fg_pid(1),
        JOB_A,
        "session 1 has its own foreground pid"
    );
    assert_eq_kernel!(
        crate::drivers::ps2_kbd::fg_pid(0),
        fgpid0,
        "the boot terminal's foreground pid did not change"
    );
    crate::drivers::ps2_kbd::set_fg_pid(1, fgpid1);
    crate::drivers::ps2_kbd::set_ctrl_c(1, true);
    crate::drivers::ps2_kbd::set_ctrl_z(1, true);
    assert_kernel!(
        crate::drivers::ps2_kbd::take_ctrl_c(1) && crate::drivers::ps2_kbd::take_ctrl_z(1),
        "session 1's ^C/^Z latches are readable for session 1"
    );
    assert_kernel!(
        !crate::drivers::ps2_kbd::take_ctrl_c(0) && !crate::drivers::ps2_kbd::take_ctrl_z(0),
        "session 1's ^C/^Z did not arm the boot latches"
    );
    crate::arch::x86_64::linux::io_sys::push_stdin_bytes_for(1, b"win");
    assert_eq_kernel!(
        crate::arch::x86_64::linux::io_sys::stdin_pending_len_for(1),
        3,
        "the window's stdin queue received its bytes"
    );
    assert_eq_kernel!(
        crate::arch::x86_64::linux::io_sys::stdin_pending_len_for(0),
        0,
        "boot stdin queue stayed empty"
    );
    assert_eq_kernel!(
        crate::arch::x86_64::linux::io_sys::take_stdin_pending_for(1, 16),
        b"win".to_vec(),
        "draining the window queue returns exactly its bytes"
    );

    // ── Cleanup ─────────────────────────────────────────────────────────
    ktty::set_winsize_for(0, ws0);
    ktty::set_winsize_for(1, ws1);
    ktty::set_tostop_for(0, tostop0);
    ktty::set_tostop_for(1, tostop1);
    ktty::set_foreground_pgid_for(0, fg0);
    ktty::set_foreground_pgid_for(1, fg1);
    crate::drivers::ps2_kbd::set_fg_pid(1, fgpid1);
    crate::drivers::ps2_kbd::set_ctrl_c(1, false);
    crate::drivers::ps2_kbd::set_ctrl_z(1, false);
    unmap_scratch(frame);
    compat::remove_compat(me);
    compat::remove_compat(JOB_A);
    compat::remove_compat(JOB_B);
    compat::remove_compat(JOB_C);
    assert_kernel!(
        !compat::compat_exists(JOB_A)
            && !compat::compat_exists(JOB_B)
            && !compat::compat_exists(JOB_C)
            && !compat::compat_exists(me),
        "per-session winsize: synthetic compat states were removed"
    );
}
