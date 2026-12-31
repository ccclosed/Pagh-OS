use crate::arch::cpu::{disable_interrupts, enable_interrupts, interrupts_enabled};
use crate::task::scheduler::{self, Tcb};
use alloc::vec::Vec;

/// The live LAPIC timer tick requeues the preempted current task into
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

pub fn pid_inc() {
    let a = scheduler::next_pid();
    assert_kernel!(scheduler::next_pid() > a, "pid++");
}
pub fn spawn_sched() {
    let (entry_if, saved) = quiesce();
    let p = scheduler::next_pid();
    scheduler::spawn(Tcb::new(p, 0x8000, 0));
    assert_eq_kernel!(scheduler::schedule().unwrap().pid, p, "spawn+sched");
    assert_kernel!(scheduler::schedule().is_none(), "spawn left no extra tasks");
    let sleeping_pid = scheduler::next_pid();
    let mut sleeper = Tcb::new(sleeping_pid, 0, 0);
    sleeper.deferred = true;
    scheduler::requeue(sleeper);
    let runnable = scheduler::next_pid();
    scheduler::requeue(Tcb::new(runnable, 0, 0));
    assert_eq_kernel!(
        scheduler::schedule().map(|t| t.pid),
        Some(runnable),
        "yield skips sleeping task"
    );
    assert_kernel!(scheduler::schedule().is_none(), "only deferred task: idle");
    assert_kernel!(
        scheduler::queued(sleeping_pid),
        "sleep preserves queued frame"
    );
    scheduler::remove_ready_pids(&[sleeping_pid, runnable]);
    resume(entry_if, saved);
}
pub fn empty_queue() {
    let (entry_if, saved) = quiesce();
    assert_kernel!(scheduler::schedule().is_none(), "empty queue");
    resume(entry_if, saved);
}
pub fn tick_works() {
    let t0 = scheduler::ticks();
    scheduler::tick();
    assert_kernel!(scheduler::ticks() > t0, "tick");
}

/// `kernel_thread_spawn` под временным пользовательским CR3 не должен
/// унаследовать его в `Tcb.cr3`: поток обязан стартовать на PML4 ядра.
pub fn kernel_thread_spawn_uses_kernel_pml4() {
    use crate::arch::x86_64::apic::TICK_HZ;
    use crate::memory::layout::kernel_stack_for_pid;
    use crate::memory::vmm;

    fn noop() {}

    let (entry_if, saved) = quiesce();
    let tmp_pml4 = match vmm::new_user_pml4() {
        Ok(p) => p,
        Err(_) => {
            resume(entry_if, saved);
            assert_kernel!(false, "scheduler: temporary user PML4 allocation failed");
            return;
        }
    };
    let kernel_pml4 = vmm::kernel_pml4_phys();
    let pid = crate::arch::cpu::without_interrupts(|| {
        let previous = vmm::current_pml4_phys();
        // SAFETY: tmp_pml4 is a fresh user PML4 with the kernel half cloned,
        // and previous is restored before interrupts are unmasked again.
        unsafe {
            vmm::load_cr3(tmp_pml4);
        }
        let pid = scheduler::kernel_thread_spawn(noop);
        // SAFETY: restore the PML4 that was active before the temporary switch.
        unsafe {
            vmm::load_cr3(previous);
        }
        pid
    });

    let mut queued = false;
    match scheduler::schedule() {
        Some(mut tcb) => {
            assert_eq_kernel!(tcb.pid, pid, "scheduler: spawned kernel thread is queued");
            assert_eq_kernel!(
                tcb.cr3,
                kernel_pml4,
                "scheduler: spawned kernel thread starts on the kernel PML4"
            );
            // cleanup даже при выявленной регрессии не передаёт тестовый PML4
            // реаперу, тест остаётся владельцем tmp_pml4.
            tcb.cr3 = kernel_pml4;
            scheduler::requeue(tcb);
            queued = true;
        }
        None => assert_kernel!(false, "scheduler: spawned kernel thread is queued"),
    }
    if queued {
        // Reap the never-scheduled thread through the normal exit path so
        // its kernel stack and FXSAVE area are released by the tick reaper.
        scheduler::request_exit(pid);
    }
    let (_guard, stack_base, _top) = kernel_stack_for_pid(pid);
    vmm::drop_user_space(tmp_pml4);
    resume(entry_if, saved);

    if queued {
        let was_enabled = interrupts_enabled();
        let mut waited = 0u64;
        while vmm::virt_to_phys(stack_base).is_some() && waited < TICK_HZ {
            scheduler::sleep_ticks(1);
            waited = waited.saturating_add(1);
        }
        if !was_enabled {
            disable_interrupts();
        }
        assert_kernel!(
            vmm::virt_to_phys(stack_base).is_none(),
            "scheduler: temporary kernel thread was reaped"
        );
    }
}
