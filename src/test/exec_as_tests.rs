use crate::arch::cpu::{disable_interrupts, enable_interrupts, interrupts_enabled};
use crate::memory::vmm;
use crate::task::scheduler::{self, Tcb};
use alloc::vec::Vec;

/// Drain the ready queue (masking ticks) so this routine's synthetic Tcbs
fn quiesce() -> (bool, Vec<Tcb>) {
    let entry_if = interrupts_enabled();
    disable_interrupts();
    let mut saved: Vec<Tcb> = Vec::new();
    while let Some(t) = scheduler::take_queued() {
        saved.push(t);
    }
    (entry_if, saved)
}

fn resume(entry_if: bool, saved: Vec<Tcb>) {
    for t in saved {
        scheduler::requeue(t);
    }
    if entry_if {
        enable_interrupts();
    }
}

/// Spawn a sentinel task that owns `cr3` (it must never be scheduled: the
fn spawn_owner(cr3: u64) -> u64 {
    let pid = scheduler::next_pid();
    scheduler::spawn(Tcb::new(pid, 0x8000, cr3));
    pid
}

/// `execve`/exit teardown must not free an address space a live task still
/// queue — and must still free a genuinely exclusive space.
pub fn blocked_sibling_keeps_address_space() {
    let (entry_if, saved) = quiesce();

    // Three real user PML4 frames: a wrong `true` from the helper frees a
    // frame tree (and the PMM's double-free detector/allocator state would
    let (exclusive, ready_space, pending_space) = match (
        vmm::new_user_pml4(),
        vmm::new_user_pml4(),
        vmm::new_user_pml4(),
    ) {
        (Ok(a), Ok(b), Ok(c)) => (a, b, c),
        _ => {
            resume(entry_if, saved);
            assert_kernel!(false, "exec-as: PML4 allocation failed (PMM starved)");
            return;
        }
    };

    // 1. Baseline: an exclusively owned, really-allocated user PML4 is
    //    freed (the helper must not become "never free": the ELF loader's
    assert_kernel!(
        scheduler::drop_exclusive_user_space(exclusive),
        "exec-as: an exclusive address space is freed"
    );

    // 2. A task in the READY QUEUE that shares the CR3 keeps it alive.
    let ready_pid = spawn_owner(ready_space);
    assert_kernel!(
        !scheduler::drop_exclusive_user_space(ready_space),
        "exec-as: a ready sibling keeps the address space"
    );

    // 3. Park it exactly like a delivered SIGSTOP does. The parked task
    scheduler::mark_stop_requested(ready_pid);
    let _ = scheduler::stop_ready_pids(&[ready_pid]);
    assert_kernel!(
        scheduler::is_stopped(ready_pid),
        "exec-as: the sibling is parked"
    );
    assert_kernel!(
        !scheduler::drop_exclusive_user_space(ready_space),
        "exec-as: a SIGSTOP-parked sibling keeps the address space (F-r3-lead-1)"
    );

    // 4. After SIGCONT-style resume it is back in the ready queue; once the
    assert_kernel!(
        scheduler::resume_stopped(ready_pid),
        "exec-as: the parked sibling resumes"
    );
    assert_kernel!(
        !scheduler::drop_exclusive_user_space(ready_space),
        "exec-as: the resumed sibling still keeps the address space"
    );
    scheduler::remove_ready_pids(&[ready_pid]);
    assert_kernel!(
        scheduler::drop_exclusive_user_space(ready_space),
        "exec-as: the last reference released -> freed"
    );

    // 5. A pending exit reap still owns its CR3: freeing it here would be
    //    a double free when the reaper runs. `request_exit` on a parked
    let pending_pid = spawn_owner(pending_space);
    scheduler::mark_stop_requested(pending_pid);
    let _ = scheduler::stop_ready_pids(&[pending_pid]);
    assert_kernel!(
        scheduler::is_stopped(pending_pid),
        "exec-as: the killed sibling is parked"
    );
    scheduler::request_exit(pending_pid);
    assert_kernel!(
        !scheduler::is_stopped(pending_pid),
        "exec-as: request_exit took the parked frame"
    );
    assert_kernel!(
        !scheduler::drop_exclusive_user_space(pending_space),
        "exec-as: a pending reap keeps the space (the reaper frees it exactly once)"
    );

    // Interrupts are still masked, so the reaper has not run yet: it will
    resume(entry_if, saved);
}
