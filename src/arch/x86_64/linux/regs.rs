//! Сохранённый фрейм регистров общего назначения, общий для двух входных
//! ## Контракт раскладки (НЕ ПЕРЕСТАВЛЯТЬ)
#![allow(dead_code)]

/// Сохранённый фрейм регистров общего назначения, построенный входными стабами
/// `#[repr(C)]` обязателен: смещения — ABI-контракт с рукописным ассемблером.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SavedRegs {
    /// `r15` — положен последним, младший адрес (смещение 0, куда указывает `rsp`/указатель).
    pub r15: u64,
    /// `r14`.
    pub r14: u64,
    /// `r13`.
    pub r13: u64,
    /// `r12`.
    pub r12: u64,
    /// `r11` — на пути `syscall` здесь лежит пользовательский `RFLAGS`, сохранённый CPU.
    pub r11: u64,
    /// `r10` — 4-й аргумент syscall Linux (`a4`).
    pub r10: u64,
    /// `r9` — 6-й аргумент syscall Linux (`a6`).
    pub r9: u64,
    /// `r8` — 5-й аргумент syscall Linux (`a5`).
    pub r8: u64,
    /// `rbp`.
    pub rbp: u64,
    /// `rdi` — 1-й аргумент syscall Linux (`a1`).
    pub rdi: u64,
    /// `rsi` — 2-й аргумент syscall Linux (`a2`).
    pub rsi: u64,
    /// `rdx` — 3-й аргумент syscall Linux (`a3`).
    pub rdx: u64,
    /// `rcx` — на пути `syscall` здесь лежит пользовательский `RIP`, сохранённый CPU.
    pub rcx: u64,
    /// `rbx`.
    pub rbx: u64,
    /// `rax` — номер syscall Linux на входе; сюда пишется возвращаемое значение
    pub rax: u64,
}

// Compile-time гарантия, что раскладка соответствует asm-контракту: фрейм —
const _: () = {
    assert!(core::mem::size_of::<SavedRegs>() == 15 * 8);
    // offset_of был бы идеален, но он не const-stable на всех toolchain'ах;
};
