// task/switch.rs — переключение контекста, трамплин ядерного потока, стаб IRQ таймера.

use core::arch::asm;

/// Кооперативное переключение контекста для *уже выполняющегося* потока (путь
/// # Инвариант единого сохранённого фрейма (Requirement 5.1)
/// никогда не попадала в очередь (её сохранённый RSP жил лишь в локальной
/// прерывания всегда кладёт все пять. Поэтому синтетические ring0-фреймы обязаны
pub unsafe fn yield_switch(defer: bool) {
    // Селекторы ядра для синтезированного iretq-фрейма. Те же значения, что CPU
    let kernel_cs = crate::arch::x86_64::gdt::Selectors::kernel_code().0 as u64;
    let kernel_ss = crate::arch::x86_64::gdt::Selectors::kernel_data().0 as u64;

    asm!(
        // Long-mode iretq ВСЕГДА снимает SS:RSP (даже ring0 -> ring0), поэтому
        // синтезированный фрейм обязан их включать. rax здесь и ниже безопасно
        "push r11",              // [+160] SS  (kernel data selector, pinned in("r11"))
        "lea rax, [rsp + 8]",    // RSP вызывающего на входе (над push'ем SS)
        "push rax",              // [+152] RSP (iretq restores the caller stack)
        // Захват IRET-RFLAGS: фиксирует состояние IF вызывающего (ядерные
        // состоянием прерываний. Этот pushfq ОБЯЗАН оставаться ДО `cli` ниже.
        "pushfq",                // [+144] RFLAGS (for iretq)
        // Инвариант слота popfq: IF=0 (зеркалит irq32_stub): сбросить IF
        "cli",
        "push r10",              // [+136] CS  (kernel code selector, pinned in("r10"))
        // rax здесь свободен как царапина: clobber_abi("C") ниже уже объявляет
        "lea rax, [rip + 2f]",
        "push rax",              // [+128] RIP  = resume label below
        // ── 15 GPR, rax первым … r15 последним (зеркало pop'ов восстановления) ──
        "push rax", "push rbx", "push rcx", "push rdx",
        "push rsi", "push rdi", "push rbp",
        "push r8", "push r9", "push r10", "push r11",
        "push r12", "push r13", "push r14", "push r15",
        "pushfq",                // [+0] RFLAGS (for popfq, IF=0) = lowest = saved RSP
        // ── Requeue до восстановления: передать сохранённый фрейм планировщику ──
        "mov rdi, rsp",
        "and rsp, -16",          // SysV 16-byte alignment for the call
        "call {switch_fn}",
        "mov rsp, rax",
        // ── Восстановление: идентично хвосту irq32_stub ─────────────────
        "popfq",
        "pop r15", "pop r14", "pop r13", "pop r12",
        "pop r11", "pop r10", "pop r9", "pop r8",
        "pop rbp", "pop rdi", "pop rsi", "pop rdx",
        "pop rcx", "pop rbx", "pop rax",
        "iretq",
        // Точка возобновления: задача, сохранённая этим (или любым) путём,
        "2:",
        // Исправление #GP на foreground-ожидании: эти значения ОБЯЗАНЫ быть
        in("r10") kernel_cs,
        in("r11") kernel_ss,
        // Второй аргумент SysV scheduler_yield_switch. RSI не меняется до
        // call, его слот в 21-словном фрейме по-прежнему на [+88].
        in("rsi") u64::from(defer),
        switch_fn = sym crate::task::scheduler::scheduler_yield_switch,
        clobber_abi("C"),
    );
}

// ─── Трамплин ядерного потока ────────────────────────────────────────────

extern "C" {
    pub fn kernel_thread_trampoline() -> !;
}

core::arch::global_asm!(
    ".global kernel_thread_trampoline",
    "kernel_thread_trampoline:",
    // Точка входа приходит в RDI через восстановление GPR в irq32_stub
    "    sti",
    "    call rdi", // rdi = entry; pushes return addr within the stack
    "    jmp scheduler_exit_thread",
);

/// Завершившийся ядерный поток паркуется здесь после возврата из точки входа
#[no_mangle]
pub extern "C" fn scheduler_exit_thread() -> ! {
    crate::task::scheduler::kernel_thread_finished();
    // Парковка С ВКЛЮЧЁННЫМИ ПРЕРЫВАНИЯМИ. Прежняя последовательность
    loop {
        crate::arch::cpu::enable_interrupts();
        crate::arch::cpu::halt();
    }
}

// ─── Стаб IRQ таймера (вытесняющее переключение контекста) ───────────────

extern "C" {
    pub fn irq32_stub();
    // Не вызывается из Rust — вызывается из global_asm-блока `irq32_stub`
    #[allow(dead_code)]
    fn scheduler_tick_irq(current_rsp: u64) -> u64;
}

core::arch::global_asm!(
    ".global irq32_stub",
    "irq32_stub:",
    // ── Вытесняющее переключение контекста (канонический путь) ───────────
    "    push rax",
    "    push rbx",
    "    push rcx",
    "    push rdx",
    "    push rsi",
    "    push rdi",
    "    push rbp",
    "    push r8",
    "    push r9",
    "    push r10",
    "    push r11",
    "    push r12",
    "    push r13",
    "    push r14",
    "    push r15",
    "    pushfq",
    // rdi = текущий RSP (arg1 для scheduler_tick_irq)
    "    mov rdi, rsp",
    "    sub rsp, 8", // align to 16 (pushfq made it 8-off)
    "    call scheduler_tick_irq",
    // rax = новый RSP для восстановления
    "    mov rsp, rax",
    "    popfq",
    // Восстановить 15 GPR в обратном порядке push (r15 первым … rax последним).
    "    pop r15",
    "    pop r14",
    "    pop r13",
    "    pop r12",
    "    pop r11",
    "    pop r10",
    "    pop r9",
    "    pop r8",
    "    pop rbp",
    "    pop rdi",
    "    pop rsi",
    "    pop rdx",
    "    pop rcx",
    "    pop rbx",
    "    pop rax",
    "    iretq",
);
