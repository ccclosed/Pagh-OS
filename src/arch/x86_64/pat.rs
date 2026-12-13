//! Обнаружение PAT и программирование `IA32_PAT` (MSR 0x277).

use crate::arch::cpu;
use crate::memory::pat;

/// Обнаружить PAT, запрограммировать WC-записи и зафиксировать результат для
pub fn init() {
    // SAFETY: CPUID — непривилегированная архитектурная инструкция без
    // побочных эффектов. Лист 1 существует на любом x86_64 (long mode
    // требует CPUID), поэтому обращение корректно и не может дать #UD.
    let leaf1 = unsafe { core::arch::x86_64::__cpuid(1) };
    if !pat::cpuid_supports_pat(leaf1.edx) {
        // Единственный лог fallback'а: дальше mmap/mprotect молча используют
        pat::set_supported(false);
        crate::warn!("fb0: PAT missing, uncached");
        return;
    }

    let current = cpu::read_msr(pat::IA32_PAT);
    let target = pat::pat_msr_value(current);
    if target != current {
        // SAFETY: CPUID только что подтвердил наличие PAT, поэтому MSR 0x277
        // существует; меняются только записи 4/5 (WC), остальные сохранены,
        // CR0.CD не меняется. Запись идёт до первого WC-листа, так что ни
        // одно существующее отображение не меняет смысл задним числом.
        unsafe {
            cpu::write_msr(pat::IA32_PAT, target);
        }
    }
    pat::set_supported(true);
    // Тот же префикс `fb0: PAT`, что у fallback'а строкой выше: serial-гейт
    crate::info!(
        "fb0: PAT write-combining enabled (IA32_PAT 0x{:016x} -> 0x{:016x})",
        current,
        target
    );
}
