// arch/x86_64/syscall.rs — интерфейс системных вызовов (SYSCALL/SYSRET).

use x86_64::registers::model_specific::{Efer, EferFlags, LStar, SFMask, Star};
use x86_64::registers::rflags::RFlags;
use x86_64::VirtAddr;

pub const SYS_WRITE: u64 = 1;
pub const SYS_EXIT: u64 = 2;
pub const SYS_YIELD: u64 = 3;

pub fn init() {
    unsafe {
        let mut efer = Efer::read();
        efer |= EferFlags::SYSTEM_CALL_EXTENSIONS;
        Efer::write(efer);

        let user_cs = crate::arch::x86_64::gdt::Selectors::user_code();
        let user_ds = crate::arch::x86_64::gdt::Selectors::user_data();
        let kernel_cs = crate::arch::x86_64::gdt::Selectors::kernel_code();
        let kernel_ds = crate::arch::x86_64::gdt::Selectors::kernel_data();
        // STAR программирует селекторы, которые `syscall`/`sysretq` загружают
        Star::write(user_cs, user_ds, kernel_cs, kernel_ds)
            .expect("STAR: GDT selector layout incompatible with syscall/sysret");
        // Доказательство в логе при загрузке, что STAR действительно содержит
        let (sysret_base, syscall_base) = Star::read_raw();
        crate::info!(
            "[syscall] STAR readback: sysret_base=0x{:x} syscall_base=0x{:x} (uc=0x{:x} ud=0x{:x})",
            sysret_base,
            syscall_base,
            user_cs.0,
            user_ds.0,
        );

        // LStar указывает на naked-стаб `syscall_entry` (global_asm ниже), так
        LStar::write(VirtAddr::new(syscall_entry as *const () as u64));
        // Сбрасывать TF вместе с IF на входе `syscall`. Пользователь может
        SFMask::write(RFlags::from_bits_truncate(
            crate::arch::x86_64::linux::abi::SYSCALL_SFMASK,
        ));
    }
    // ЗАМЕЧАНИЕ: шаг `init_syscalls` оркестратора загрузки печатает одну
}

// ─── зеркало стека ядра для инструкции `syscall` ─────────────────────────────
#[no_mangle]
static mut SYSCALL_KERNEL_RSP: u64 = 0;
#[no_mangle]
static mut SYSCALL_USER_RSP: u64 = 0;

pub fn set_syscall_user_stack(rsp: u64) {
    unsafe {
        core::ptr::write_volatile(core::ptr::addr_of_mut!(SYSCALL_USER_RSP), rsp);
    }
}
pub fn syscall_user_stack() -> u64 {
    unsafe { core::ptr::read_volatile(core::ptr::addr_of!(SYSCALL_USER_RSP)) }
}

/// Отразить текущую вершину стека ядра для перехода ring-3 → ring-0 (TSS `RSP0`)
/// # Safety / инварианты
pub fn set_syscall_kernel_stack(rsp0: u64) {
    // SAFETY: один писатель, bring-up одной задачи; единственный читатель —
    // стаб `syscall_entry`, исполняющийся с замаскированными прерываниями
    // (SFMASK сбрасывает IF).
    unsafe {
        core::ptr::write_volatile(core::ptr::addr_of_mut!(SYSCALL_KERNEL_RSP), rsp0);
    }
}

// ─── трамплин системных вызовов int 0x80 ─────────────────────────────────────
// Контракт раскладки SavedRegs: первым толкается rax = старший адрес =
core::arch::global_asm!(
    ".global int80_stub",
    "int80_stub:",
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
    // rsp теперь указывает на фрейм SavedRegs (r15 по смещению 0). Передаём
    // входной путь как `int 0x80`: инвариант 2 из AGENTS.md запрещает это для
    "    mov rdi, rsp",
    "    mov esi, 3",
    "    call linux_dispatch",
    // Записать возвращаемое значение диспетчера в сохранённый слот rax (смещение 112).
    "    mov [rsp + 112], rax",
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

// ─── быстрый вход по инструкции `syscall` (цель LStar) ──────────────────────
// Семантика `syscall`, которую обязан соблюсти стаб:
core::arch::global_asm!(
    ".global syscall_entry",
    "syscall_entry:",
    // Переключиться с пользовательского стека на стек ядра. rip-relative
    "    mov [rip + SYSCALL_USER_RSP], rsp",
    "    mov rsp, [rip + SYSCALL_KERNEL_RSP]",
    // Per-task слот user-RSP: припарковать указатель пользовательского стека на
    // замаскированным IF; путь выхода НЕ должен читать его обратно (другой поток
    "    push qword ptr [rip + SYSCALL_USER_RSP]",
    // Собрать фрейм SavedRegs в ТОМ ЖЕ порядке, что int80_stub (rcx=user RIP и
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
    "    mov rdi, rsp", // &SavedRegs (единственный аргумент; rsp здесь выровнен на 16)
    "    mov esi, 1",   // REENTRY_ALLOWED: настоящий syscall на планируемой задаче
    "    call linux_dispatch",
    // linux_dispatch включает прерывания для блокирующих обработчиков; снова
    "    cli",
    "    mov [rsp + 112], rax",
    "    pop r15",
    "    pop r14",
    "    pop r13",
    "    pop r12",
    "    pop r11", // user RFLAGS -> r11 (потребляется sysretq)
    "    pop r10",
    "    pop r9",
    "    pop r8",
    "    pop rbp",
    "    pop rdi",
    "    pop rsi",
    "    pop rdx",
    "    pop rcx", // user RIP -> rcx (потребляется sysretq)
    "    pop rbx",
    "    pop rax",
    "    pop rsp", // per-task user RSP (слот кладётся на входе; execve его переписывает)
    "    sysretq",
    // SYSCALL_USER_RSP — определённый в Rust no_mangle static, используемый
);

extern "C" {
    /// Naked-стаб входа `int 0x80` (см. `global_asm!` выше). Устанавливается
    pub fn int80_stub();

    /// Naked-стаб входа по инструкции `syscall` (см. `global_asm!` выше).
    pub fn syscall_entry();
}

/// Legacy-диспетчер нативных syscall'ов pagh (`SYS_WRITE`/`SYS_EXIT`/`SYS_YIELD`).
pub(crate) fn legacy_dispatch(num: u64, a1: u64, a2: u64, a3: u64) -> u64 {
    match num {
        SYS_WRITE => sys_write(a1, a2, a3),
        SYS_EXIT => sys_exit(a1),
        SYS_YIELD => {
            crate::task::scheduler::yield_current();
            0
        }
        _ => {
            crate::error!("[SYSCALL] Unknown: {}", num);
            u64::MAX
        }
    }
}

/// Исключающая верхняя граница канонического диапазона нижней половины.
/// нулевыми, то есть обязан быть строго ниже `0x0000_8000_0000_0000`. И НАЧАЛО,
const USER_CANONICAL_LIMIT: u64 = 0x0000_8000_0000_0000;

fn sys_write(fd: u64, buf_ptr: u64, len: u64) -> u64 {
    // ── Валидация (Requirement 12.3): отвергать null / слишком длинные /
    if fd != 1 {
        return u64::MAX;
    }
    // Ненулевой буфер и ограниченная ненулевая длина. `len <= 4096` ограничивает
    if buf_ptr == 0 || len == 0 || len > 4096 {
        return u64::MAX;
    }
    // Начало должно быть каноническим указателем нижней половины (биты 47..63 нулевые).
    if buf_ptr >= USER_CANONICAL_LIMIT {
        return u64::MAX;
    }
    // КОНЕЦ буфера тоже должен остаться ниже канонической границы: отвергаем при
    // арифметическом переполнении (wrap) или если последний байт попадёт в
    match buf_ptr.checked_add(len) {
        Some(end) if end <= USER_CANONICAL_LIMIT => {}
        _ => return u64::MAX,
    }

    // Проверка присутствия страниц: убедиться, что каждая страница буфера
    // непроверенный пользовательский указатель», design §Safety). Буфер
    let first_page = buf_ptr & !0xFFF;
    let last_page = (buf_ptr + len - 1) & !0xFFF;
    let mut page = first_page;
    loop {
        if crate::memory::vmm::virt_to_phys(page).is_none() {
            // Неотображённая страница в диапазоне буфера: отказать, не разыменовывая.
            return u64::MAX;
        }
        if page == last_page {
            break;
        }
        page += 0x1000;
    }

    // Провести запись через абстракцию serial `Console`, а не через старый
    use crate::drivers::Console;
    let console = crate::drivers::serial::console();

    // SAFETY: `buf_ptr`/`len` полностью проверены выше: не null, len <= 4096,
    // начало И конец в каноническом диапазоне нижней половины, и каждая страница
    // диапазона подтверждена как отображённая через `virt_to_phys`. Поэтому
    // чтение не может упасть на неотображённой странице или зайти в пространство
    let slice = unsafe { core::slice::from_raw_parts(buf_ptr as *const u8, len as usize) };

    match core::str::from_utf8(slice) {
        // Валидный UTF-8: записать всю строку за один раз.
        Ok(s) => console.write_str(s),
        // Невалидный UTF-8: не паниковать. Записать валидный префикс как `&str`,
        Err(e) => {
            let valid_up_to = e.valid_up_to();
            // SAFETY: `from_utf8` гарантирует, что `slice[..valid_up_to]` — валидный UTF-8.
            let prefix = unsafe { core::str::from_utf8_unchecked(&slice[..valid_up_to]) };
            console.write_str(prefix);
            for &byte in &slice[valid_up_to..] {
                let mut tmp = [0u8; 4];
                let s = (byte as char).encode_utf8(&mut tmp);
                console.write_str(s);
            }
        }
    }

    // Сообщить число байт, потреблённых из буфера пользователя.
    len
}

fn sys_exit(code: u64) -> u64 {
    crate::debug!("sys_exit({})", code);
    // Requirement 12.4: завершить ТОЛЬКО вызывающую задачу и дать планировщику
    crate::task::scheduler::exit_current()
}
