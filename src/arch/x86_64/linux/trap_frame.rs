//! Чистое зеркало фрейма, который `task::switch::irq32_stub` оставляет на стеке
//! ## Зачем модуль (и почему приведение к `SavedRegs` запрещено)
//! ## Контракт с `src/test.rs`
#![allow(dead_code)]

use super::regs::SavedRegs;
use super::signal_frame::{SigFrameRegs, SIGINFO_OFFSET, UC_OFFSET};

/// Полный 21-словный фрейм, который строит `irq32_stub` (168 байт).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IrqFrame {
    /// `+0`: слово RFLAGS, снимаемое путём восстановления через `popfq`. Оно
    pub popfq_rflags: u64,
    /// `+8 .. +127`: 15 GPR в порядке `SavedRegs` (`r15` младший, `rax` по
    pub gpr: SavedRegs,
    /// `+128`: прерванный RIP.
    pub rip: u64,
    /// `+136`: прерванный CS.
    pub cs: u64,
    /// `+144`: прерванный RFLAGS.
    pub rflags: u64,
    /// `+152`: прерванный RSP.
    pub rsp: u64,
    /// `+160`: прерванный SS.
    pub ss: u64,
}

impl IrqFrame {
    /// Была ли задача прервана в ring 3? Только тогда фрейм несёт пользовательский
    #[inline]
    pub fn is_user_frame(&self) -> bool {
        self.cs & 3 == 3 && self.cs != 0
    }

    /// Пользовательский контекст, который описывает этот фрейм, в форме, которую
    pub fn user_context(&self) -> SigFrameRegs {
        SigFrameRegs {
            r8: self.gpr.r8,
            r9: self.gpr.r9,
            r10: self.gpr.r10,
            r11: self.gpr.r11,
            r12: self.gpr.r12,
            r13: self.gpr.r13,
            r14: self.gpr.r14,
            r15: self.gpr.r15,
            di: self.gpr.rdi,
            si: self.gpr.rsi,
            bp: self.gpr.rbp,
            bx: self.gpr.rbx,
            dx: self.gpr.rdx,
            ax: self.gpr.rax,
            cx: self.gpr.rcx,
            sp: self.rsp,
            ip: self.rip,
            flags: self.rflags,
        }
    }

    /// Войти в `handler` на ближайшем `iretq`: точный набор мутаций на месте.
    pub fn enter_handler(&mut self, plan: &IrqDelivery) {
        self.rip = plan.rip;
        self.rflags = plan.rflags;
        self.rsp = plan.rsp;
        self.gpr.rdi = plan.rdi;
        self.gpr.rsi = plan.rsi;
        self.gpr.rdx = plan.rdx;
    }
}

/// Куда входить в обработчик и с какими регистрами-аргументами.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IrqDelivery {
    /// `sa_handler` — цель `iretq`.
    pub rip: u64,
    /// Чистый пользовательский RFLAGS (`IF` установлен, зарезервированный бит 1
    pub rflags: u64,
    /// База `rt_sigframe` (≡ 8 mod 16, `pretcode` в её первом слове).
    pub rsp: u64,
    /// `signo`.
    pub rdi: u64,
    /// `&siginfo`.
    pub rsi: u64,
    /// `&ucontext`.
    pub rdx: u64,
    /// Сигнал, который несёт эта доставка — явно, чтобы план входа в обработчик
    pub sig: u64,
}

/// Построить план доставки для `sig`, обрабатываемого `handler`, чей
pub fn plan_irq_delivery(frame_addr: u64, sig: u64, handler: u64, user_rflags: u64) -> IrqDelivery {
    IrqDelivery {
        rip: handler,
        rflags: user_rflags,
        rsp: frame_addr,
        rdi: sig,
        rsi: frame_addr + SIGINFO_OFFSET,
        rdx: frame_addr + UC_OFFSET,
        sig,
    }
}

// ─── политика обработки page fault (заслон read-only COW) ───────────────────

/// Что обработчик page fault обязан сделать с отказом, который путь
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageFaultAction {
    /// Завершить только виновную задачу (compat-процесс или нативную ring-3
    KillProcess,
    /// Напечатать фрейм отказа и остановиться: настоящий отказ ядра должен
    Halt,
}

/// Обязан ли обработчик #PF отказать в обслуживании, чтобы не войти повторно в
/// отказ обязан остаться отказом (SIGSEGV/kill процесса), а не блокировать CPU
/// на уже удержанном локе.
/// сообщает: учёт владельца — `compat_guard::CompatEntry`, а не счётчик на весь
pub fn pf_registry_must_refuse(user_mode: bool, current_inside_compat: bool) -> bool {
    !user_mode && current_inside_compat
}

/// Решить судьбу page fault, который отказался обслужить
pub fn page_fault_action(
    user_mode: bool,
    fault_addr: u64,
    user_addr_max: u64,
    current_is_compat: bool,
) -> PageFaultAction {
    // Ring 3 — всегда пользовательская задача, и её можно завершить штатным
    if user_mode {
        return PageFaultAction::KillProcess;
    }
    // Первая страница в этом ядре никогда не отображается (`mmap(0,...)`
    // а не гонка за пользовательским буфером: он должен остаться фатальным, а не
    const MIN_USER_FAULT_ADDR: u64 = 4096;
    let on_user_address = (MIN_USER_FAULT_ADDR..user_addr_max).contains(&fault_addr);
    if on_user_address && current_is_compat {
        PageFaultAction::KillProcess
    } else {
        PageFaultAction::Halt
    }
}

// ─── политика обработки синхронных исключений CPU ───────────────────────────

/// Что обработчик синхронного исключения CPU (#DE/#DB/#UD/#OF/#BR/#NM/#AC/#MF/#XM)
/// обязан сделать, когда исключение не ожидается самим ядром.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrapAction {
    /// Завершить только виновную задачу (compat-процесс или нативную ring-3
    KillProcess,
    /// Напечатать, что залогировал обработчик, и остановиться: исключение в
    /// ring 0 — настоящий баг ядра (или отказ железа) и должен оставаться
    Halt,
}

/// Решить судьбу синхронного исключения CPU.
/// ring 0 на ядерном RIP — ровно случай, который обязан остаться фатальным.
pub fn exception_action(
    user_mode: bool,
    fault_rip: u64,
    user_addr_max: u64,
    current_is_compat: bool,
) -> TrapAction {
    if user_mode {
        return TrapAction::KillProcess;
    }
    let on_user_rip = fault_rip < user_addr_max;
    if current_is_compat && on_user_rip {
        TrapAction::KillProcess
    } else {
        TrapAction::Halt
    }
}

// ─── проверки раскладки (контракт `src/test.rs` в типовой форме) ─────────────

const _: () = {
    use core::mem::{offset_of, size_of};
    // Весь фрейм: 1 слово popfq + 15 GPR + RIP/CS/RFLAGS/RSP/SS.
    assert!(size_of::<IrqFrame>() == 21 * 8);
    assert!(offset_of!(IrqFrame, popfq_rflags) == 0);
    assert!(offset_of!(IrqFrame, gpr) == 8);
    assert!(offset_of!(IrqFrame, rip) == 128);
    assert!(offset_of!(IrqFrame, cs) == 136);
    assert!(offset_of!(IrqFrame, rflags) == 144);
    assert!(offset_of!(IrqFrame, rsp) == 152);
    assert!(offset_of!(IrqFrame, ss) == 160);
    // Смещения полей `SavedRegs` внутри блока GPR. `rax` по абсолютному +120 —
    assert!(size_of::<SavedRegs>() == 15 * 8);
    assert!(offset_of!(SavedRegs, r15) == 0);
    assert!(offset_of!(SavedRegs, rax) == 112);
    assert!(offset_of!(SavedRegs, rdi) == 72);
};
