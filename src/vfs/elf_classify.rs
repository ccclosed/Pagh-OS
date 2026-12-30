//! Чистая классификация ELF и выбор load-bias для static-PIE.
#![allow(dead_code)]

/// x86_64 page size (4 KiB).
const PAGE_SIZE: u64 = 4096;

/// Длина ELF64-заголовка (`Ehdr`) в байтах.
pub const HEADER_LEN: usize = EHDR_SIZE;

/// Общий предел файла и суммы `PT_LOAD p_memsz` для eager-загрузчика.
/// 320 МиБ вмещают Linux/musl OpenCode 2.6.6 (~258 МиБ), но по-прежнему
/// ограничивают управляемую ELF-файлом аллокацию. OOM остаётся отказом загрузки.
pub const MAX_IMAGE_BYTES: u64 = 320 * 1024 * 1024;

/// Исключающая верхняя граница нижней половины канонического
pub const USER_ADDR_MAX: u64 = 0x0000_8000_0000_0000;

/// База по умолчанию, выровненная по странице, для load-bias static-PIE
pub const PIE_BASE: u64 = 0x1_0000;

// ── идентификация ELF64 ─────────────────────────────────────────────────────
const EI_CLASS: usize = 4;
const EI_DATA: usize = 5;
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;

// ── e_type / e_machine ──────────────────────────────────────────────────────
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const EM_X86_64: u16 = 0x3E;

// ── p_type ──────────────────────────────────────────────────────────────────
const PT_LOAD: u32 = 1;
const PT_INTERP: u32 = 3;

// ── размеры структур ELF64 ──────────────────────────────────────────────────
const EHDR_SIZE: usize = 64;
const PHDR_SIZE: usize = 56;

// ── смещения полей заголовка ELF64 ──────────────────────────────────────────
const E_TYPE_OFF: usize = 16;
const E_MACHINE_OFF: usize = 18;
const E_PHOFF_OFF: usize = 32;
const E_PHENTSIZE_OFF: usize = 54;
const E_PHNUM_OFF: usize = 56;

// ── смещения полей program header ELF64 (относительно phdr) ─────────────────
const P_TYPE_OFF: usize = 0;
const P_OFFSET_OFF: usize = 8;
const P_VADDR_OFF: usize = 16;
const P_FILESZ_OFF: usize = 32;
const P_MEMSZ_OFF: usize = 40;

/// Вид ELF-образа, который принимает загрузчик.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum ElfKind {
    /// Классический статический исполняемый файл (`ET_EXEC`); грузится по
    Exec,
    /// Позиционно-независимый исполняемый файл или динамический интерпретатор
    Dyn,
}

/// Результат классификации буфера-кандидата ELF.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum ElfVerdict {
    /// Буфер непригоден; `&'static str` внутри называет причину (служить
    Reject(&'static str),
    /// Буфер — загружаемый статический бинарь.
    Load {
        /// Это `ET_EXEC` или static-PIE `ET_DYN`.
        kind: ElfKind,
        /// `true` для `ET_DYN` (load bias выбирается через [`choose_bias`]),
        bias_required: bool,
    },
}

// ── little-endian читатели полей (с проверкой границ, тотальные) ────────────

#[inline]
fn rd_u16(data: &[u8], off: usize) -> Option<u16> {
    let b = data.get(off..off.checked_add(2)?)?;
    Some(u16::from_le_bytes([b[0], b[1]]))
}

#[inline]
fn rd_u32(data: &[u8], off: usize) -> Option<u32> {
    let b = data.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

#[inline]
fn rd_u64(data: &[u8], off: usize) -> Option<u64> {
    let b = data.get(off..off.checked_add(8)?)?;
    Some(u64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

/// Округляет `x` вверх до границы страницы; `None` при переполнении.
#[inline]
fn page_up(x: u64) -> Option<u64> {
    x.checked_add(PAGE_SIZE - 1).map(|v| v & !(PAGE_SIZE - 1))
}

/// Чистая классификация буфера-кандидата ELF (без маппинга и аллокаций).
/// ничего не мапится (R5.3, R5.6, R11.3). Вся арифметика overflow-safe.
pub fn classify_elf(data: &[u8]) -> ElfVerdict {
    if data.len() as u64 > MAX_IMAGE_BYTES {
        return ElfVerdict::Reject("ELF: image file too large for the loader");
    }
    // ── наличие и идентичность заголовка (R5.6) ──
    if data.len() < EHDR_SIZE {
        return ElfVerdict::Reject("ELF: data too small for header");
    }
    if data[0] != 0x7F || &data[1..4] != b"ELF" {
        return ElfVerdict::Reject("ELF: invalid magic");
    }
    if data[EI_CLASS] != ELFCLASS64 {
        return ElfVerdict::Reject("ELF: not 64-bit");
    }
    if data[EI_DATA] != ELFDATA2LSB {
        return ElfVerdict::Reject("ELF: not little-endian");
    }

    let e_machine = match rd_u16(data, E_MACHINE_OFF) {
        Some(v) => v,
        None => return ElfVerdict::Reject("ELF: truncated header"),
    };
    if e_machine != EM_X86_64 {
        return ElfVerdict::Reject("ELF: not x86_64");
    }

    let e_type = match rd_u16(data, E_TYPE_OFF) {
        Some(v) => v,
        None => return ElfVerdict::Reject("ELF: truncated header"),
    };
    let kind = match e_type {
        ET_EXEC => ElfKind::Exec,
        ET_DYN => ElfKind::Dyn,
        _ => return ElfVerdict::Reject("ELF: not ET_EXEC or ET_DYN"),
    };

    // ── границы таблицы program headers ──
    let phnum = match rd_u16(data, E_PHNUM_OFF) {
        Some(v) => v as usize,
        None => return ElfVerdict::Reject("ELF: truncated header"),
    };
    if phnum == 0 {
        // Сегментов нет. Инварианты сегментов нарушить нечем; образ
        return ElfVerdict::Load {
            kind,
            bias_required: kind == ElfKind::Dyn,
        };
    }

    let phentsize = match rd_u16(data, E_PHENTSIZE_OFF) {
        Some(v) => v as usize,
        None => return ElfVerdict::Reject("ELF: truncated header"),
    };
    if phentsize < PHDR_SIZE {
        return ElfVerdict::Reject("ELF: invalid program header size");
    }
    let phoff = match rd_u64(data, E_PHOFF_OFF) {
        Some(v) => v as usize,
        None => return ElfVerdict::Reject("ELF: truncated header"),
    };

    let table_bytes = match phnum.checked_mul(phentsize) {
        Some(v) => v,
        None => return ElfVerdict::Reject("ELF: program header table size overflow"),
    };
    let table_end = match phoff.checked_add(table_bytes) {
        Some(v) => v,
        None => return ElfVerdict::Reject("ELF: program header table offset overflow"),
    };
    if table_end > data.len() {
        return ElfVerdict::Reject("ELF: program header table beyond data");
    }

    // Сумма проверяется до создания PML4, а не после маппинга первых сегментов.
    let mut total_memsz = 0u64;
    // ── проверка каждого сегмента ──
    for i in 0..phnum {
        // В границах: i < phnum и phnum*phentsize не переполнилось.
        let ph = phoff + i * phentsize;

        let p_type = match rd_u32(data, ph + P_TYPE_OFF) {
            Some(v) => v,
            None => return ElfVerdict::Reject("ELF: truncated program header"),
        };

        // PT_INTERP проверяет и резолвит эффектный загрузчик процесса; в этом

        if p_type != PT_LOAD {
            continue;
        }

        let p_offset = match rd_u64(data, ph + P_OFFSET_OFF) {
            Some(v) => v,
            None => return ElfVerdict::Reject("ELF: truncated program header"),
        };
        let p_vaddr = match rd_u64(data, ph + P_VADDR_OFF) {
            Some(v) => v,
            None => return ElfVerdict::Reject("ELF: truncated program header"),
        };
        let p_filesz = match rd_u64(data, ph + P_FILESZ_OFF) {
            Some(v) => v,
            None => return ElfVerdict::Reject("ELF: truncated program header"),
        };
        let p_memsz = match rd_u64(data, ph + P_MEMSZ_OFF) {
            Some(v) => v,
            None => return ElfVerdict::Reject("ELF: truncated program header"),
        };

        // filesz не больше memsz (отрицательный bss-хвост невозможен). (R5.9)
        if p_filesz > p_memsz {
            return ElfVerdict::Reject("ELF: p_filesz exceeds p_memsz");
        }
        total_memsz = match total_memsz.checked_add(p_memsz) {
            Some(v) if v <= MAX_IMAGE_BYTES => v,
            _ => return ElfVerdict::Reject("ELF: image too large for the loader"),
        };

        // Диапазон данных файла обязан лежать в переданном буфере. (R5.9)
        let file_end = match p_offset.checked_add(p_filesz) {
            Some(v) => v,
            None => return ElfVerdict::Reject("ELF: segment file range overflow"),
        };
        if file_end > data.len() as u64 {
            return ElfVerdict::Reject("ELF: file data beyond input");
        }

        // Виртуальный диапазон обязан быть каноническим нижней половиной и не
        // переполняться. Для ET_DYN это нижняя граница при нулевом bias;
        let vaddr_end = match p_vaddr.checked_add(p_memsz) {
            Some(v) => v,
            None => return ElfVerdict::Reject("ELF: vaddr range overflow"),
        };
        let page_end = match page_up(vaddr_end) {
            Some(v) => v,
            None => return ElfVerdict::Reject("ELF: vaddr page-round overflow"),
        };
        if page_end >= USER_ADDR_MAX {
            return ElfVerdict::Reject("ELF: segment outside user address space");
        }
    }

    ElfVerdict::Load {
        kind,
        bias_required: kind == ElfKind::Dyn,
    }
}

/// Дешёвый префиксный тест: начинается ли буфер с ELF64-заголовка Linux
/// `lxrun`», а не гарантия загрузки: окончательный вердикт по-прежнему даёт
pub fn looks_like_linux_elf(data: &[u8]) -> bool {
    if data.len() < EHDR_SIZE {
        return false;
    }
    if data[0] != 0x7F || &data[1..4] != b"ELF" {
        return false;
    }
    if data[EI_CLASS] != ELFCLASS64 || data[EI_DATA] != ELFDATA2LSB {
        return false;
    }
    if rd_u16(data, E_MACHINE_OFF) != Some(EM_X86_64) {
        return false;
    }
    matches!(rd_u16(data, E_TYPE_OFF), Some(ET_EXEC) | Some(ET_DYN))
}

/// Выбирает выровненный по странице load-bias для static-PIE (`ET_DYN`) образа.
/// [`PIE_BASE`] не помещается. Вся арифметика overflow-safe.
pub fn choose_bias(max_vaddr_end: u64) -> Option<u64> {
    let bias = PIE_BASE; // уже выровнен по 4096
    let end = page_up(max_vaddr_end)?;
    let top = bias.checked_add(end)?;
    if top < USER_ADDR_MAX {
        Some(bias)
    } else {
        None
    }
}
