use crate::arch::cpu::{disable_interrupts, enable_interrupts, interrupts_enabled};
use crate::task::scheduler::{self, Tcb};
use alloc::vec::Vec;

/// Same quiesce/resume discipline as `scheduler_tests`: mask ticks and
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

pub fn empty_initially() {
    let (entry_if, saved) = quiesce();
    assert_kernel!(scheduler::schedule().is_none(), "empty init");
    resume(entry_if, saved);
}
pub fn spawn_sched() {
    let (entry_if, saved) = quiesce();
    let p = scheduler::next_pid();
    scheduler::spawn(Tcb::new(p, 0xDEAD, 0));
    assert_eq_kernel!(
        scheduler::schedule().unwrap().kernel_rsp,
        0xDEAD,
        "kernel_rsp match"
    );
    assert_kernel!(scheduler::schedule().is_none(), "spawn left no extra tasks");
    resume(entry_if, saved);
}
pub fn tick_inc() {
    let t0 = scheduler::ticks();
    scheduler::tick();
    assert_kernel!(scheduler::ticks() > t0, "tick++");
}
