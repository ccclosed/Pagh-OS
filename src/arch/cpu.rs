// arch/cpu.rs — безопасные обёртки над привилегированными инструкциями x86_64.
// (`write_msr`) оставить `unsafe` с документированным инвариантом.

/// Позиция бита разрешения прерываний (IF) в RFLAGS.
const RFLAGS_IF: u64 = 1 << 9;

/// Установлен, пока задача припаркована в [`halt`] в ожидании прерывания.
static IN_HALT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Был ли CPU остановлен в [`halt`], когда его прервал тик таймера?
#[inline]
pub fn in_halt() -> bool {
    IN_HALT.load(core::sync::atomic::Ordering::Relaxed)
}

// Биты CR0, относящиеся к FPU/SSE.
const CR0_EM: u64 = 1 << 2; // Эмуляция: должен быть СБРОШЕН, чтобы работал SSE.
const CR0_MP: u64 = 1 << 1; // Monitor coprocessor: ставится вместе со сбросом EM.

// Биты CR4, относящиеся к SSE.
const CR4_OSFXSR: u64 = 1 << 9; // ОС поддерживает FXSAVE/FXRSTOR и SSE.
const CR4_OSXMMEXCPT: u64 = 1 << 10; // ОС поддерживает немаскируемые SSE-исключения (#XM).

// Supervisor-mode execution prevention: ring 0 не может исполнять страницы
const CR4_SMEP: u64 = 1 << 20;

/// Включить SSE, чтобы инструкции вида XMM/`movaps` исполнялись, а не падали
/// `movaps` — рекурсия до переполнения стека и triple fault. Однократное
/// Обязан выполняться самым первым шагом загрузки, до любого кода, трогающего
pub fn enable_sse() {
    // SAFETY: чтение и запись CR0/CR4 со стандартным набором битов включения
    // SSE — архитектурно определённый способ включить SSE. Мы только сбрасываем
    // EM и ставим MP/OSFXSR/OSXMMEXCPT (плюс SMEP при поддержке CPUID), не
    // трогая остальные управляющие биты (paging, PAE и т. п., установленные
    unsafe {
        let mut cr0: u64;
        core::arch::asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack));
        cr0 &= !CR0_EM;
        cr0 |= CR0_MP;
        core::arch::asm!("mov cr0, {}", in(reg) cr0, options(nomem, nostack));

        let mut cr4: u64;
        core::arch::asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack));
        cr4 |= CR4_OSFXSR | CR4_OSXMMEXCPT;
        if cpu_has_smep() {
            cr4 |= CR4_SMEP;
        }
        core::arch::asm!("mov cr4, {}", in(reg) cr4, options(nomem, nostack));
    }
}

/// Поддерживает ли CPU SMEP? С защитой по максимальному базовому листу CPUID:
fn cpu_has_smep() -> bool {
    // CPUID — непривилегированный архитектурный запрос; лист 0 определён на
    let max_basic = core::arch::x86_64::__cpuid(0).eax;
    if max_basic < 7 {
        return false;
    }
    core::arch::x86_64::__cpuid_count(7, 0).ebx & (1 << 7) != 0
}

/// Остановить CPU навсегда в цикле ожидания низкого энергопотребления.
/// для пути загрузки и panic-обработчика.
pub fn halt_loop() -> ! {
    loop {
        // SAFETY: `hlt` лишь переводит CPU в состояние остановки до следующего
        // прерывания, не влияет на память и не может нарушить модель памяти
        // Rust. Из цикла мы не выходим, поэтому поток управления корректен.
        unsafe {
            core::arch::asm!("hlt", options(nomem, nostack));
        }
    }
}

/// Остановить CPU один раз до следующего прерывания (`hlt`).
/// после пробуждения. Прерывания должен разрешить вызывающий (иначе `hlt` не
pub fn halt() {
    IN_HALT.store(true, core::sync::atomic::Ordering::SeqCst);
    // SAFETY: `hlt` лишь переводит CPU в состояние остановки до следующего
    // прерывания. Память не трогает и модель памяти Rust нарушить не может.
    unsafe {
        core::arch::asm!("hlt", options(nomem, nostack));
    }
    IN_HALT.store(false, core::sync::atomic::Ordering::SeqCst);
}

/// Разрешить маскируемые прерывания на текущем CPU (`sti`).
pub fn enable_interrupts() {
    // SAFETY: `sti` ставит RFLAGS.IF, разрешая доставку прерываний. Память не
    // трогает и инвариантов Rust не нарушает.
    unsafe {
        core::arch::asm!("sti", options(nomem, nostack));
    }
}

/// Выключить маскируемые прерывания на текущем CPU (`cli`).
pub fn disable_interrupts() {
    // SAFETY: `cli` сбрасывает RFLAGS.IF, маскируя доставку прерываний. Память
    // не трогает и инвариантов Rust не нарушает.
    unsafe {
        core::arch::asm!("cli", options(nomem, nostack));
    }
}

/// `true`, если маскируемые прерывания сейчас разрешены (RFLAGS.IF установлен).
pub fn interrupts_enabled() -> bool {
    let flags: u64;
    // SAFETY: `pushfq` кладёт RFLAGS в стек, и мы сразу снимаем его в регистр.
    // Наблюдаемых побочных эффектов нет, все флаги сохраняются, стек
    // сбалансирован парой push/pop.
    unsafe {
        core::arch::asm!(
            "pushfq",
            "pop {}",
            out(reg) flags,
            options(preserves_flags),
        );
    }
    (flags & RFLAGS_IF) != 0
}

/// Выполнить `f` с выключенными прерываниями, восстановив прежнее состояние.
/// Примечание: в ядре `panic = "abort"`, поэтому раскрутки нет и восстанавливать
pub fn without_interrupts<R>(f: impl FnOnce() -> R) -> R {
    let were_enabled = interrupts_enabled();
    disable_interrupts();

    let result = f();

    if were_enabled {
        enable_interrupts();
    }

    result
}

/// Прочитать model-specific register через `rdmsr`.
pub fn read_msr(msr: u32) -> u64 {
    let (high, low): (u32, u32);
    // SAFETY: `rdmsr` читает MSR из ECX в EDX:EAX. Память не трогает и модель
    // памяти Rust нарушить не может.
    unsafe {
        core::arch::asm!(
            "rdmsr",
            in("ecx") msr,
            out("eax") low,
            out("edx") high,
            options(nomem, nostack, preserves_flags),
        );
    }
    ((high as u64) << 32) | (low as u64)
}

/// Записать model-specific register через `wrmsr`.
/// Остаётся `unsafe`: запись MSR переконфигурирует CPU (включение
/// # Safety
/// Вызывающий должен гарантировать, что запись `value` в `msr` оставляет
pub unsafe fn write_msr(msr: u32, value: u64) {
    let low = value as u32;
    let high = (value >> 32) as u32;
    // SAFETY: вызывающий по `# Safety`-контракту функции гарантирует, что
    // запись оставляет CPU в корректном состоянии. `wrmsr` пишет EDX:EAX в MSR
    // из ECX и не трогает видимую Rust память.
    unsafe {
        core::arch::asm!(
            "wrmsr",
            in("ecx") msr,
            in("eax") low,
            in("edx") high,
            options(nomem, nostack, preserves_flags),
        );
    }
}
