use crate::arch::x86_64::apic::TICK_HZ;
use crate::memory::layout::kernel_stack_for_pid;
use crate::memory::{pmm, vmm};
use crate::task::{process, scheduler};

/// Потолок ожидания reap'а. Отказ обрабатывается мгновенно, а тик снимает не
const REAP_TIMEOUT_TICKS: u64 = TICK_HZ;

pub fn ring3_page_fault_kills_task_not_kernel() {
    // `create_user_process` ставит пользовательский CR3 на время отображения
    let spawned = crate::arch::cpu::without_interrupts(|| {
        let frames_before = pmm::free_frames();
        let ready_before = scheduler::ready_count();
        let ticks_before = scheduler::ticks();
        let pid = process::spawn_faulting_test_user_process()?;
        let (_guard, stack_base, _top) = kernel_stack_for_pid(pid);
        let stack_mapped = vmm::virt_to_phys(stack_base).is_some();
        let ready_after = scheduler::ready_count();
        // Регрессия проверяет именно НАТИВНУЮ задачу: появись у неё
        let native = !crate::task::compat::compat_exists(pid);
        Ok::<_, &'static str>((
            pid,
            stack_base,
            stack_mapped,
            native,
            ready_after,
            ready_before,
            frames_before,
            ticks_before,
        ))
    });
    let (
        pid,
        stack_base,
        stack_mapped,
        native,
        ready_after,
        ready_before,
        frames_before,
        ticks_before,
    ) = match spawned {
        Ok(v) => v,
        Err(e) => {
            assert_kernel!(false, e);
            return;
        }
    };

    assert_kernel!(
        stack_mapped,
        "ring3-fault: spawned task has a mapped kernel stack"
    );
    assert_kernel!(
        native,
        "ring3-fault: spawned task has NO CompatState (native ring-3 path)"
    );
    assert_eq_kernel!(
        ready_after,
        ready_before + 1,
        "ring3-fault: spawned task is queued exactly once"
    );

    // Дать задаче поработать: тик перепланирует её, `mov [0x13370000], 0x41`
    let mut waited = 0u64;
    while vmm::virt_to_phys(stack_base).is_some() && waited < REAP_TIMEOUT_TICKS {
        scheduler::sleep_ticks(1);
        waited = waited.saturating_add(1);
    }

    assert_kernel!(
        vmm::virt_to_phys(stack_base).is_none(),
        "ring3-fault: faulting task was killed and reaped (kernel stack unmapped)"
    );
    // Между тиками фоновые потоки могут заснуть или стать готовыми.
    // Ищем именно снятый pid, в том числе среди отложенных фреймов.
    assert_kernel!(
        !scheduler::queued(pid),
        "ring3-fault: killed task left the scheduler ready queue"
    );
    assert_kernel!(
        scheduler::ticks() > ticks_before,
        "ring3-fault: kernel kept running after the ring-3 fault"
    );
    // Кадры самой задачи (64 страницы стека ядра + её пользовательское
    // пространство) обязаны вернуться. Но первый слот стека, попавший в новую
    // PML4 по ссылке в каждое пользовательское пространство, поэтому такие
    // Почему граница вообще возникает: PID монотонны, поэтому новый слот
    const KERNEL_STACK_TABLE_FRAMES_MAX: usize = 4;
    let frames_after = pmm::free_frames();
    let metadata = frames_before.saturating_sub(frames_after);
    assert_kernel!(
            metadata <= KERNEL_STACK_TABLE_FRAMES_MAX,
            "ring3-fault: routine returned every PMM frame (only kernel-stack page-table metadata may persist)"
        );
    crate::kprintln!(
            "ring3-fault: pid {} killed by #PF, kernel survived ({} ticks); free frames {} -> {} ({} kernel-stack table frame(s))",
            pid,
            waited,
            frames_before,
            frames_after,
            metadata
        );
}
