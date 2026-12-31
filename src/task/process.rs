// task/process.rs — создание пользовательских процессов.

use crate::arch::x86_64::gdt;
use crate::arch::x86_64::linux::cred::{Access, Creds};
use crate::arch::x86_64::linux::mem::VmRegionSet;
use crate::memory::{pmm, vmm};
use crate::task::compat::{self, CompatState};
use crate::task::fd::FdTable;
use crate::task::scheduler;
use crate::task::scheduler::Tcb;
use crate::task::stack::{arg_gate, AuxInputs};
use crate::task::stack_map::{map_initial_stack, StackMapError};
use crate::vfs::elf::ElfLoader;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use x86_64::structures::paging::PageTableFlags;

use crate::memory::layout::{
    KERNEL_STACK_PAGES, PAGE_SIZE, USER_MMAP_BASE, USER_STACK_PAGES, USER_STACK_TOP,
};

/// Выделить и отобразить свежий стек ядра на PID в ядерной верхней половине и
/// ядерной верхней половины разделяются по ссылке в каждый пользовательский
fn setup_task_kernel_stack(pid: u64) -> Result<u64, &'static str> {
    let (_guard_base, kstack_base, kstack_top) = crate::memory::layout::kernel_stack_for_pid(pid);

    let kflags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;
    for page in 0..KERNEL_STACK_PAGES {
        let vaddr = kstack_base + page * PAGE_SIZE;
        let frame = pmm::alloc_frame().ok_or("process: PMM OOM for kernel stack")?;
        vmm::map(frame, vaddr, kflags).map_err(|_| "process: VMM map failed (kernel stack)")?;
    }

    // Запрограммировать RSP0, чтобы переходы ring-3 → ring-0 попадали на этот
    gdt::set_kernel_stack(kstack_top);
    // Отразить ту же вершину стека для входа по инструкции `syscall`, который (в
    crate::arch::x86_64::syscall::set_syscall_kernel_stack(kstack_top);

    Ok(kstack_top)
}

/// Построить начальный ring-3 фрейм стека ядра по `kstack_top` и вернуть
/// Фрейм ОБЯЗАН побайтно совпадать с порядком, в котором его снимает путь
/// слотов GPR нулевые: свежая Linux/нативная программа начинается без контракта
/// # Safety
unsafe fn build_ring3_frame(kstack_top: u64, entry: u64, user_rsp: u64) -> u64 {
    let user_cs = (gdt::Selectors::user_code().0 | 3) as u64;
    let user_ss = (gdt::Selectors::user_data().0 | 3) as u64;

    let mut rsp = kstack_top;

    // iretq-фрейм (старшие адреса), снимается `iretq`.
    rsp -= 8;
    (rsp as *mut u64).write(user_ss); // SS  (RPL 3)
    rsp -= 8;
    (rsp as *mut u64).write(user_rsp); // RSP (указатель пользовательского стека)
    rsp -= 8;
    (rsp as *mut u64).write(0x202u64); // RFLAGS (IF установлен)
    rsp -= 8;
    (rsp as *mut u64).write(user_cs); // CS  (RPL 3)
    rsp -= 8;
    (rsp as *mut u64).write(entry); // RIP = пользовательская точка входа

    // 15 слотов GPR (rax старший .. r15 младший), все нулевые.
    for _ in 0..15 {
        rsp -= 8;
        (rsp as *mut u64).write(0);
    }

    // Слово RFLAGS, снимаемое `popfq` (младший адрес = итоговый kernel_rsp).
    // Инвариант IF=0: хвост восстановления идёт с ВЫКЛЮЧЕННЫМИ прерываниями до
    rsp -= 8;
    (rsp as *mut u64).write(0x002u64);

    rsp
}

/// Создать ring-3 пользовательский процесс из ELF-образа в памяти и добавить его
///     ссылке в пользовательский PML4) и запрограммировать TSS RSP0 на его
/// ПРЕДУСЛОВИЕ: вызывающий выполняет это с выключенными прерываниями — на время
pub fn create_user_process(elf_data: &[u8]) -> Result<u64, &'static str> {
    // ── 1. Загрузить ELF в свежий пользовательский PML4 ────────────────────
    let elf_proc = ElfLoader::load(elf_data)?;
    let pml4_phys = elf_proc.pml4_phys;
    let entry = elf_proc.entry;

    // ── 2. Отобразить пользовательский стек в пользовательский PML4 ─────────
    let user_stack_bottom = USER_STACK_TOP - USER_STACK_PAGES * PAGE_SIZE;
    // Начальный пользовательский RSP: выровнен на 16, на один слот ниже
    let user_rsp = USER_STACK_TOP - 16;

    let uflags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::USER_ACCESSIBLE
        | PageTableFlags::NO_EXECUTE;

    let kernel_cr3 = vmm::current_pml4_phys();
    // SAFETY: `pml4_phys` — валидный PML4 с клонированной ядерной верхней
    // половиной, поэтому код/стек/куча ядра остаются отображёнными, пока он
    // установлен.
    unsafe {
        vmm::load_cr3(pml4_phys);
    }
    let mut stack_err: Option<&'static str> = None;
    for page in 0..USER_STACK_PAGES {
        let vaddr = user_stack_bottom + page * PAGE_SIZE;
        match pmm::alloc_frame() {
            Some(frame) => {
                if vmm::map(frame, vaddr, uflags).is_err() {
                    stack_err = Some("process: VMM map failed (user stack)");
                    break;
                }
            }
            None => {
                stack_err = Some("process: PMM OOM for user stack");
                break;
            }
        }
    }
    // SAFETY: сначала восстановить ядерный PML4.
    unsafe {
        vmm::load_cr3(kernel_cr3);
    }
    if let Some(e) = stack_err {
        return Err(e);
    }

    // ── 3. Выделить стек ядра задачи + запрограммировать TSS RSP0 ──────────
    let pid = scheduler::next_pid();
    let kstack_top = setup_task_kernel_stack(pid)?;

    // ── 4. Построить начальный фрейм стека ядра ─────────────────────────────
    // SAFETY: пишем в только что выделенный и отображённый стек ядра.
    let kernel_rsp = unsafe { build_ring3_frame(kstack_top, entry, user_rsp) };

    let tcb = Tcb::new(pid, kernel_rsp, pml4_phys);
    let pid = scheduler::spawn(tcb);

    crate::info!("Created user process pid={} entry=0x{:x}", pid, entry);

    Ok(pid)
}

/// База виртуальных адресов, по которой грузится собранный в памяти тестовый
const TEST_ELF_VBASE: u64 = 0x40_0000;

/// Файловое смещение (оно же смещение в vaddr) первого байта кода: сразу за
const TEST_ELF_CODE_OFF: u64 = 64 + 56; // sizeof(Elf64Header) + sizeof(Elf64ProgramHeader)

/// Собрать в памяти статически слинкованный `ET_EXEC` x86_64 ELF: один
fn assemble_test_elf(code: &[u8], data: &[u8]) -> Vec<u8> {
    const EHSIZE: usize = 64; // sizeof(Elf64Header)
    const PHSIZE: usize = 56; // sizeof(Elf64ProgramHeader)
    let code_off = TEST_ELF_CODE_OFF as usize;
    let entry = TEST_ELF_VBASE + code_off as u64;
    let total_len = (code_off + code.len() + data.len()) as u64;

    let mut elf: Vec<u8> = Vec::new();

    // ── Заголовок ELF64 (64 байта) ──────────────────────────────────────────
    elf.extend_from_slice(&[0x7F, b'E', b'L', b'F']); // EI_MAG
    elf.push(2); // EI_CLASS = ELFCLASS64
    elf.push(1); // EI_DATA  = ELFDATA2LSB
    elf.push(1); // EI_VERSION
    elf.push(0); // EI_OSABI = System V
                 // EI_ABIVERSION + 7 байт паддинга
    elf.extend_from_slice(&[0u8; 8]);
    elf.extend_from_slice(&2u16.to_le_bytes()); // e_type    = ET_EXEC
    elf.extend_from_slice(&0x3Eu16.to_le_bytes()); // e_machine = EM_X86_64
    elf.extend_from_slice(&1u32.to_le_bytes()); // e_version
    elf.extend_from_slice(&entry.to_le_bytes()); // e_entry
    elf.extend_from_slice(&(EHSIZE as u64).to_le_bytes()); // e_phoff (phdr right after ehdr)
    elf.extend_from_slice(&0u64.to_le_bytes()); // e_shoff
    elf.extend_from_slice(&0u32.to_le_bytes()); // e_flags
    elf.extend_from_slice(&(EHSIZE as u16).to_le_bytes()); // e_ehsize
    elf.extend_from_slice(&(PHSIZE as u16).to_le_bytes()); // e_phentsize
    elf.extend_from_slice(&1u16.to_le_bytes()); // e_phnum
    elf.extend_from_slice(&0u16.to_le_bytes()); // e_shentsize
    elf.extend_from_slice(&0u16.to_le_bytes()); // e_shnum
    elf.extend_from_slice(&0u16.to_le_bytes()); // e_shstrndx
    debug_assert_eq!(elf.len(), EHSIZE);

    // ── Program header (56 байт): один PT_LOAD на весь образ ────────────────
    elf.extend_from_slice(&1u32.to_le_bytes()); // p_type  = PT_LOAD
    elf.extend_from_slice(&7u32.to_le_bytes()); // p_flags = PF_R|PF_W|PF_X
    elf.extend_from_slice(&0u64.to_le_bytes()); // p_offset (segment starts at file 0)
    elf.extend_from_slice(&TEST_ELF_VBASE.to_le_bytes()); // p_vaddr
    elf.extend_from_slice(&TEST_ELF_VBASE.to_le_bytes()); // p_paddr
    elf.extend_from_slice(&total_len.to_le_bytes()); // p_filesz
    elf.extend_from_slice(&total_len.to_le_bytes()); // p_memsz
    elf.extend_from_slice(&0x1000u64.to_le_bytes()); // p_align
    debug_assert_eq!(elf.len(), EHSIZE + PHSIZE);

    // ── Код + данные ────────────────────────────────────────────────────────
    elf.extend_from_slice(code);
    elf.extend_from_slice(data);
    debug_assert_eq!(elf.len() as u64, total_len);

    elf
}

/// Собрать в памяти минимальный статически слинкованный `ET_EXEC` x86_64 ELF,
fn build_test_elf() -> Vec<u8> {
    let msg: &[u8] = b"Hello from ring3 user process!\n";

    // ── Машинный код, собранный вручную (см. комментарии к байтам) ───────────
    const CODE_LEN: usize = 33;
    let msg_addr = TEST_ELF_VBASE + TEST_ELF_CODE_OFF + CODE_LEN as u64;
    let len = msg.len() as u32;

    let mut code: Vec<u8> = Vec::with_capacity(CODE_LEN);
    code.extend_from_slice(&[0xB8, 0x01, 0x00, 0x00, 0x00]); // mov eax, 1  (SYS_WRITE)
    code.extend_from_slice(&[0xBF, 0x01, 0x00, 0x00, 0x00]); // mov edi, 1  (fd = stdout)
    code.push(0xBE);
    code.extend_from_slice(&(msg_addr as u32).to_le_bytes()); // mov esi, msg_addr
    code.push(0xBA);
    code.extend_from_slice(&len.to_le_bytes()); // mov edx, len
    code.extend_from_slice(&[0xCD, 0x80]); // int 0x80
    code.extend_from_slice(&[0xB8, 0x02, 0x00, 0x00, 0x00]); // mov eax, 2  (SYS_EXIT)
    code.extend_from_slice(&[0x31, 0xFF]); // xor edi, edi (код = 0)
    code.extend_from_slice(&[0xCD, 0x80]); // int 0x80
    code.extend_from_slice(&[0xEB, 0xFE]); // 1: jmp 1b (запасной цикл)
    debug_assert_eq!(code.len(), CODE_LEN);

    assemble_test_elf(&code, msg)
}

/// Собрать ELF нативной ring-3 задачи, которая пишет в НЕотображённую
/// пользовательскую страницу `0x1337_0000` и потому гарантированно получает
fn build_faulting_test_elf() -> Vec<u8> {
    let code: &[u8] = &[
        0xB8, 0x00, 0x00, 0x37, 0x13, // mov eax, 0x13370000
        0xC7, 0x00, 0x41, 0x00, 0x00, 0x00, // mov dword [rax], 0x41
        0xEB, 0xFE, // 1: jmp 1b (не исполняется: запись падает)
    ];
    assemble_test_elf(code, &[])
}

/// Собрать встроенный тестовый ELF и запустить его как ring-3 пользовательский
pub fn spawn_test_user_process() -> Result<u64, &'static str> {
    let elf = build_test_elf();
    create_user_process(&elf)
}

/// Запустить нативную ring-3 задачу, которая сразу падает на записи в
pub fn spawn_faulting_test_user_process() -> Result<u64, &'static str> {
    create_user_process(&build_faulting_test_elf())
}

/// Режимы отказа [`run_linux_binary`] (R7.3, R7.4, R7.5).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RunError {
    /// Превышен лимит аргументов run-запроса либо общий бюджет execve.
    ArgsTooLarge,
    /// Запрошенный путь не существует или не читается с ext2 (R7.4).
    NotFound,
    /// ELF-загрузчик отверг бинарь; несёт описательную причину от загрузчика
    LoadFailed(&'static str),
    /// Начальный стек не удалось построить/отобразить (кодировщик `TooLarge` или
    StackFailed,
    /// Каталог на пути exec непросматриваем вызывающим (POSIX-право `x`).
    AccessDenied,
}

/// Временный буфер ELF — живёт только до окончания загрузки.
enum ImageBytes {
    Heap(Vec<u8>),
    Frames { base: u64, pages: usize, len: usize },
}

impl ImageBytes {
    // Большой ELF занимает больше половины фиксированной кучи; уже после
    // первого запуска её крупнейшая свободная дыра может быть меньше образа.
    // Оставляем кучу под метаданные и пробуем отдельно временный буфер PMM.
    fn new(size: usize) -> Result<Self, RunError> {
        if size >= 32 * 1024 * 1024 {
            let pages = size.div_ceil(PAGE_SIZE as usize);
            if let Some(base) = pmm::alloc_frames_contiguous(pages) {
                // SAFETY: все pages кадров принадлежат новому буферу в HHDM.
                unsafe { core::ptr::write_bytes(vmm::phys_to_virt(base) as *mut u8, 0, size) };
                return Ok(Self::Frames {
                    base,
                    pages,
                    len: size,
                });
            }
        }
        let mut data = Vec::new();
        data.try_reserve_exact(size)
            .map_err(|_| RunError::LoadFailed("ELF: out of memory"))?;
        data.resize(size, 0);
        Ok(Self::Heap(data))
    }
    fn bytes_mut(&mut self) -> &mut [u8] {
        match self {
            Self::Heap(data) => data,
            // SAFETY: единственный владелец непрерывных, инициализированных кадров.
            Self::Frames { base, len, .. } => unsafe {
                core::slice::from_raw_parts_mut(vmm::phys_to_virt(*base) as *mut u8, *len)
            },
        }
    }
}

impl core::ops::Deref for ImageBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Self::Heap(data) => data,
            // SAFETY: HHDM доступен во всех CR3, кадры живут до Drop.
            Self::Frames { base, len, .. } => unsafe {
                core::slice::from_raw_parts(vmm::phys_to_virt(*base) as *const u8, *len)
            },
        }
    }
}

impl Drop for ImageBytes {
    fn drop(&mut self) {
        if let Self::Frames { base, pages, .. } = self {
            pmm::free_frames_contiguous(*base, *pages);
        }
    }
}

fn read_file_all(path: &str) -> Result<ImageBytes, RunError> {
    // Разыменовывать символические ссылки: образ Debian обычно достижим через
    // Обход проверяет креденшелы: `execve(2)` не должен достигать образа через
    let may_search = |node: &Arc<dyn crate::vfs::VfsNode>| {
        compat::current_creds().may(node.mode(), node.owner(), Access::Execute)
    };
    let node = crate::vfs::lookup_path_walk_checked(path, true, &may_search).map_err(|e| {
        if e == crate::vfs::link_walk::WalkError::AccessDenied {
            RunError::AccessDenied
        } else {
            RunError::NotFound
        }
    })?;
    if node.is_directory() {
        return Err(RunError::NotFound);
    }

    // `i_size` контролируется образом. Тот же предел, что у ELF-загрузчика:
    // иначе допустимый большой ELF отвергается ещё до классификации.
    let size = node.size() as usize;
    if size as u64 > ElfLoader::MAX_IMAGE_BYTES {
        return Err(RunError::LoadFailed("ELF: image too large"));
    }
    let mut data = ImageBytes::new(size)?;
    let mut off: usize = 0;
    while off < size {
        match node.read(off as u64, &mut data.bytes_mut()[off..]) {
            Ok(0) => return Err(RunError::LoadFailed("ELF: short read")),
            Ok(n) => off += n,
            Err(_) => return Err(RunError::NotFound),
        }
    }
    Ok(data)
}

/// `st_ino` узла VFS, из которого запуск читает образ (или интерпретатор),
fn path_ino(path: &str) -> u64 {
    crate::vfs::lookup_path_walk(path, true)
        .ok()
        .map(|node| crate::arch::x86_64::linux::io_sys::node_ino(&node))
        .unwrap_or(0)
}

const PT_INTERP: u32 = 3;
const INTERP_BASE: u64 = 0x0000_7000_0000_0000;

fn elf_interpreter_path(data: &[u8]) -> Result<Option<String>, RunError> {
    if data.len() < 64 {
        return Err(RunError::LoadFailed("ELF: short header"));
    }
    let phoff = u64::from_le_bytes(data[32..40].try_into().unwrap()) as usize;
    let phentsize = u16::from_le_bytes(data[54..56].try_into().unwrap()) as usize;
    let phnum = u16::from_le_bytes(data[56..58].try_into().unwrap()) as usize;
    if phentsize < 56 {
        return Err(RunError::LoadFailed("ELF: invalid phentsize"));
    }
    for i in 0..phnum {
        let off = phoff
            .checked_add(
                i.checked_mul(phentsize)
                    .ok_or(RunError::LoadFailed("ELF: phdr overflow"))?,
            )
            .ok_or(RunError::LoadFailed("ELF: phdr overflow"))?;
        let ph = data
            .get(off..off + 56)
            .ok_or(RunError::LoadFailed("ELF: phdr outside file"))?;
        if u32::from_le_bytes(ph[0..4].try_into().unwrap()) != PT_INTERP {
            continue;
        }
        let start = u64::from_le_bytes(ph[8..16].try_into().unwrap()) as usize;
        let len = u64::from_le_bytes(ph[32..40].try_into().unwrap()) as usize;
        let end = start
            .checked_add(len)
            .ok_or(RunError::LoadFailed("ELF: interp overflow"))?;
        let raw = data
            .get(start..end)
            .ok_or(RunError::LoadFailed("ELF: interp outside file"))?;
        let nul = raw.iter().position(|b| *b == 0).unwrap_or(raw.len());
        let path = core::str::from_utf8(&raw[..nul])
            .map_err(|_| RunError::LoadFailed("ELF: invalid interp path"))?;
        return Ok(Some(path.to_string()));
    }
    Ok(None)
}

/// Разрешить ELF-интерпретатор: вернуть **гостевой** путь интерпретатора,
fn read_interpreter(data: &[u8]) -> Result<Option<(String, String, ImageBytes)>, RunError> {
    let Some(path) = elf_interpreter_path(data)? else {
        return Ok(None);
    };
    let disk_path = if path.starts_with('/') {
        format!("/mnt{}", path)
    } else {
        format!("/mnt/{}", path)
    };
    // PT_INTERP называет /lib64/ld-linux-x86-64.so.2, который в Debian-пакетах
    if let Ok(data) = read_file_all(&disk_path) {
        return Ok(Some((path, disk_path, data)));
    }
    let base = path.rsplit('/').next().unwrap_or(path.as_str());
    let usr_cand = if path.starts_with('/') {
        format!("/mnt/usr{}", path)
    } else {
        format!("/mnt/usr/{}", path)
    };
    let candidates = [
        format!("/mnt/usr/lib/x86_64-linux-gnu/{}", base),
        format!("/mnt/usr/lib64/{}", base),
        format!("/mnt/lib64/{}", base),
        usr_cand,
    ];
    for cand in candidates.iter() {
        if let Ok(data) = read_file_all(cand) {
            crate::warn!(
                "[linux] interpreter '{}' missing at '{}'; using fallback '{}'",
                path,
                disk_path,
                cand
            );
            return Ok(Some((path.clone(), cand.clone(), data)));
        }
    }
    // Ничего не совпало: вернуть исходную ошибку для буквального пути.
    read_file_all(&disk_path).map(|data| Some((path, disk_path, data)))
}

struct LoadedLinux {
    elf: crate::vfs::elf::ElfProcess,
    start_entry: u64,
    interp_base: u64,
    /// Отображённые PT_LOAD-сегменты ELF-интерпретатора (пусто для статических
    interp_segments: Vec<crate::vfs::elf::LoadSegment>,
}

fn map_linux_images(data: &[u8], interpreter: Option<&[u8]>) -> Result<LoadedLinux, RunError> {
    let elf = ElfLoader::load_linux(data).map_err(RunError::LoadFailed)?;
    if let Some(interp) = interpreter {
        let mut interp_segments: Vec<crate::vfs::elf::LoadSegment> = Vec::new();
        let start_entry =
            ElfLoader::map_interpreter(elf.pml4_phys, interp, INTERP_BASE, &mut interp_segments)
                .map_err(RunError::LoadFailed)?;
        Ok(LoadedLinux {
            elf,
            start_entry,
            interp_base: INTERP_BASE,
            interp_segments,
        })
    } else {
        let start_entry = elf.entry;
        Ok(LoadedLinux {
            elf,
            start_entry,
            interp_base: 0,
            interp_segments: Vec::new(),
        })
    }
}

/// Прочитать статический Linux-бинарь с ext2, загрузить его, построить
/// код ядра, как и [`create_user_process`], поэтому тик таймера не должен видеть
pub fn run_linux_binary(path: &str, argv: &[&[u8]], envp: &[&[u8]]) -> Result<u64, RunError> {
    run_linux_binary_as(Creds::ROOT, path, argv, envp)
}

/// [`run_linux_binary`] с явной идентичностью запускаемого процесса.
pub fn run_linux_binary_as(
    creds: Creds,
    path: &str,
    argv: &[&[u8]],
    envp: &[&[u8]],
) -> Result<u64, RunError> {
    run_linux_binary_with_fds(creds, path, argv, envp, FdTable::with_standard_streams())
}

/// Те же проверки пути и учётных данных для запуска с перенаправлением
/// потоков. Таблица принадлежит процессу уже при публикации CompatState.
pub(crate) fn run_linux_binary_with_fds(
    mut creds: Creds,
    path: &str,
    argv: &[&[u8]],
    envp: &[&[u8]],
    fds: FdTable,
) -> Result<u64, RunError> {
    // Разрешить путь один раз: узел нужен и для проверок не-root сессии, и для
    let resolved = resolve_exec_path(path);
    let node = if creds.is_root() {
        crate::vfs::lookup_path_walk(&resolved, true).ok()
    } else {
        let may_search = |node: &Arc<dyn crate::vfs::VfsNode>| {
            creds.may(node.mode(), node.owner(), Access::Execute)
        };
        let node = crate::vfs::lookup_path_walk_checked(&resolved, true, &may_search)
            .map_err(|_| RunError::AccessDenied)?;
        if !creds.may(node.mode(), node.owner(), Access::Read)
            || !creds.may(node.mode(), node.owner(), Access::Execute)
        {
            return Err(RunError::AccessDenied);
        }
        Some(node)
    };
    if let Some(node) = node {
        creds = creds.exec_setid(node.mode(), node.owner());
    }
    run_linux_binary_inner(creds, path, argv, envp, fds)
}

fn run_linux_binary_inner(
    creds: Creds,
    path: &str,
    argv: &[&[u8]],
    envp: &[&[u8]],
    fds: FdTable,
) -> Result<u64, RunError> {
    // ── 1. Гейт аргументов (R7.5) ────────────────────────────────────────────
    if !arg_gate(argv) {
        return Err(RunError::ArgsTooLarge);
    }

    // ── 2. Прочитать файл ext2 (R7.4) — прерывания включены (может ждать I/O) ─
    let data = read_file_all(path)?;
    let interpreter = read_interpreter(&data)?;
    // Идентичность файла образа и его интерпретатора для `/proc/<pid>/maps`
    let image_ino = path_ino(path);
    let interp_ino = interpreter
        .as_ref()
        .map(|(_, disk_path, _)| path_ino(disk_path))
        .unwrap_or(0);

    // ── 3–6. Запуск, чувствительный к CR3, с выключенными прерываниями ─────────
    crate::arch::cpu::without_interrupts(|| {
        // 3. Загрузить ELF в свежий пользовательский PML4 (сегменты USER_ACCESSIBLE, R7.6).
        let loaded = map_linux_images(&data, interpreter.as_ref().map(|(_, _, d)| &d[..]))?;
        let elf = loaded.elf;

        // 4. Построить начальный SysV-стек и отобразить его (USER_ACCESSIBLE, R7.6).
        let random16 = crate::arch::x86_64::linux::misc::random_bytes_16();
        let aux = AuxInputs {
            phdr: elf.phdr_vaddr,
            phent: elf.phent as u64,
            phnum: elf.phnum as u64,
            entry: elf.entry,
            pagesz: PAGE_SIZE,
            base: loaded.interp_base,
            // Кодировщик сам владеет размещением случайного блока и игнорирует это поле.
            random_ptr: 0,
        };
        let initial_rsp = map_initial_stack(elf.pml4_phys, argv, envp, &aux, random16).map_err(
            |e: StackMapError| {
                // Любая ошибка стека (кодировщик TooLarge или отказ отображения)
                crate::error!(
                    "[linux] run '{}': initial stack construction failed: {:?}",
                    path,
                    e
                );
                RunError::StackFailed
            },
        )?;

        // 5. Собрать Compat_Process: pid, стек ядра + TSS RSP0, compat-состояние.
        let pid = scheduler::next_pid();
        let kstack_top = setup_task_kernel_stack(pid).map_err(RunError::LoadFailed)?;

        let mut state = CompatState::new(
            fds,
            Arc::new(crate::sync::spinlock::Spinlock::new(VmRegionSet::new(
                elf.initial_brk,
                USER_MMAP_BASE,
            ))),
            pid,
        );
        // Запомнить путь образа для readlink("/proc/self/exe").
        state.exe_path = path.to_string();
        // Идентичность запускающего: ROOT для kernel-лаунчеров и обычной
        state.creds = creds;
        // Опубликовать адресное пространство клиента для гибридного IPC (S3):
        state.pml4 = crate::task::space::published(elf.pml4_phys).ok_or(RunError::LoadFailed(
            "run: PML4 is not a page-aligned frame",
        ))?;
        // Состояние procfs: argv, склеенные NUL для /proc/self/cmdline
        state.cmdline =
            crate::vfs::procfs_format::format_cmdline(argv, crate::vfs::procfs_format::CMDLINE_CAP);
        state.image_segments = elf.segments.clone();
        state.image_ino = image_ino;
        state.interp_segments = loaded.interp_segments.clone();
        state.interp_ino = interp_ino;
        state.interp_path = interpreter
            .as_ref()
            .map(|(p, _, _)| p.clone())
            .unwrap_or_default();
        // Регистрировать ДО постановки в очередь, чтобы первый же syscall
        compat::install_compat(pid, state);

        // 6. Засеять ring-3 iretq-фрейм на точке входа ELF на SysV-стеке и
        // SAFETY: пишем в только что отображённый стек ядра из шага 5.
        let kernel_rsp = unsafe { build_ring3_frame(kstack_top, loaded.start_entry, initial_rsp) };

        let tcb = Tcb::new(pid, kernel_rsp, elf.pml4_phys);
        let pid = scheduler::spawn(tcb);

        crate::info!(
            "[linux] Compat_Process pid={} started: entry=0x{:x} rsp=0x{:x} brk=0x{:x} from '{}'",
            pid,
            elf.entry,
            initial_rsp,
            elf.initial_brk,
            path
        );

        Ok(pid)
    })
}

pub struct ExecImage {
    pub entry: u64,
    pub initial_rsp: u64,
    pub pml4_phys: u64,
}

/// Разрешить путь execve относительно cwd процесса и корня ext2 /mnt.
fn resolve_exec_path(path: &str) -> String {
    let abs = if path.starts_with('/') {
        path.to_string()
    } else {
        let cwd =
            compat::with_current_compat(|cs| cs.cwd.clone()).unwrap_or_else(|| String::from("/"));
        if cwd.ends_with('/') {
            format!("{}{}", cwd, path)
        } else {
            format!("{}/{}", cwd, path)
        }
    };
    if crate::vfs::lookup_path_walk(&abs, true).is_ok() {
        return abs;
    }
    let mnt = format!("/mnt{}", abs);
    if crate::vfs::lookup_path_walk(&mnt, true).is_ok() {
        return mnt;
    }
    abs
}

/// Разрешить `path` точно так же, как это сделал бы [`exec_linux_image`], и
pub fn exec_target_node(path: &str) -> Option<Arc<dyn crate::vfs::VfsNode>> {
    let resolved = resolve_exec_path(path);
    crate::vfs::lookup_path_walk(&resolved, true).ok()
}

/// Подготовить и установить свежее ELF-адресное пространство для текущего pid.
pub fn exec_linux_image(path: &str, argv: &[&[u8]], envp: &[&[u8]]) -> Result<ExecImage, RunError> {
    if !super::stack::exec_gate(path, argv, envp) {
        return Err(RunError::ArgsTooLarge);
    }
    // Разрешить путь так, как его видит Linux-userspace.
    let resolved = resolve_exec_path(path);
    let path = resolved.as_str();
    let data = read_file_all(path)?;
    let interpreter = read_interpreter(&data)?;
    // Идентичность файла нового образа и его интерпретатора для
    let image_ino = path_ino(path);
    let interp_ino = interpreter
        .as_ref()
        .map(|(_, disk_path, _)| path_ino(disk_path))
        .unwrap_or(0);
    crate::arch::cpu::without_interrupts(|| {
        let loaded = map_linux_images(&data, interpreter.as_ref().map(|(_, _, d)| &d[..]))?;
        let elf = loaded.elf;
        let aux = AuxInputs {
            phdr: elf.phdr_vaddr,
            phent: elf.phent as u64,
            phnum: elf.phnum as u64,
            entry: elf.entry,
            pagesz: PAGE_SIZE,
            base: loaded.interp_base,
            random_ptr: 0,
        };
        let rsp = map_initial_stack(
            elf.pml4_phys,
            argv,
            envp,
            &aux,
            crate::arch::x86_64::linux::misc::random_bytes_16(),
        )
        .map_err(|_| RunError::StackFailed)?;
        let pid = scheduler::current_pid();
        let space_published = compat::with_current_compat(|st| {
            // Опубликовать PML4 нового образа (S3). Слот заменяется, а не
            let slot = crate::task::space::execed(st.pml4, elf.pml4_phys);
            st.pml4 = slot.unwrap_or(0);
            st.vm = Arc::new(crate::sync::spinlock::Spinlock::new(VmRegionSet::new(
                elf.initial_brk,
                USER_MMAP_BASE,
            )));
            // Новый образ получает новое адресное пространство: окно IPC
            st.ipc_window = Arc::new(crate::sync::spinlock::Spinlock::new(
                crate::ipc::window::RangeAllocator::new(
                    crate::memory::layout::IPC_WINDOW_BASE,
                    crate::memory::layout::IPC_WINDOW_END,
                )
                .expect("IPC window is non-empty"),
            ));
            st.fs_base = 0;
            st.sig_altstack = Default::default();
            st.tid = pid;
            st.nosys_logged.clear();
            st.exit_code = None;
            // При CLONE_FILES отделить таблицу до close-on-exec. Единственный
            // владелец сохраняет ту же таблицу и блокировки открытых файлов.
            if Arc::strong_count(&st.fds) != 1 {
                let copy = st.fds.lock().clone();
                st.fds = Arc::new(crate::sync::spinlock::Spinlock::new(copy));
            }
            let mut fds = st.fds.lock();
            fds.close_cloexec();
            // Что свежий образ реально видит на stdio — отвечает, подключил ли
            st.exec_stdio = [fds.describe_fd(0), fds.describe_fd(1), fds.describe_fd(2)];
            drop(fds);

            st.exe_path = resolved.clone();
            st.cmdline = crate::vfs::procfs_format::format_cmdline(
                argv,
                crate::vfs::procfs_format::CMDLINE_CAP,
            );
            st.image_segments = elf.segments.clone();
            st.image_ino = image_ino;
            st.interp_segments = loaded.interp_segments.clone();
            st.interp_ino = interp_ino;
            st.interp_path = interpreter
                .as_ref()
                .map(|(p, _, _)| p.clone())
                .unwrap_or_default();
            slot.is_some()
        })
        .ok_or(RunError::LoadFailed("execve without compat state"))?;
        if !space_published {
            crate::error!(
                "[linux] execve pid={} did not publish pml4=0x{:x}: hybrid IPC will refuse this pid",
                pid,
                elf.pml4_phys
            );
        }
        // SAFETY: загрузчик построил валидный PML4 с разделяемыми ядерными отображениями верхней половины.
        let old_cr3 = vmm::current_pml4_phys();
        unsafe {
            vmm::load_cr3(elf.pml4_phys);
        }
        // Заменённое адресное пространство мертво: вернуть его кадры (COW-листья
        // безопасно по памяти (таблицы страниц остаются во владении до выхода
        // последнего пользователя) и является исправлением page-table UAF.
        let freed = scheduler::drop_exclusive_user_space(old_cr3);
        crate::info!(
            "[linux] execve pid={} '{}' new_pml4=0x{:x} entry=0x{:x} old_cr3=0x{:x} freed={}",
            pid,
            path,
            elf.pml4_phys,
            loaded.start_entry,
            old_cr3,
            freed
        );
        Ok(ExecImage {
            entry: loaded.start_entry,
            initial_rsp: rsp,
            pml4_phys: elf.pml4_phys,
        })
    })
}

unsafe fn build_clone_frame(
    top: u64,
    regs: &crate::arch::x86_64::linux::regs::SavedRegs,
    rip: u64,
    user_rsp: u64,
) -> u64 {
    let ucs = (gdt::Selectors::user_code().0 | 3) as u64;
    let uss = (gdt::Selectors::user_data().0 | 3) as u64;
    let mut sp = top;
    sp -= 8;
    (sp as *mut u64).write(uss);
    sp -= 8;
    (sp as *mut u64).write(user_rsp);
    sp -= 8;
    (sp as *mut u64).write(0x202);
    sp -= 8;
    (sp as *mut u64).write(ucs);
    sp -= 8;
    (sp as *mut u64).write(rip);
    let vals = [
        0, regs.rbx, regs.rcx, regs.rdx, regs.rsi, regs.rdi, regs.rbp, regs.r8, regs.r9, regs.r10,
        regs.r11, regs.r12, regs.r13, regs.r14, regs.r15,
    ];
    for value in vals {
        sp -= 8;
        (sp as *mut u64).write(value);
    }
    sp -= 8;
    (sp as *mut u64).write(0x002);
    sp // слот popfq: инвариант IF=0 (хвост восстановления идёт с выключенными IRQ)
}
pub fn spawn_linux_thread(
    regs: &crate::arch::x86_64::linux::regs::SavedRegs,
    user_rsp: u64,
) -> Result<u64, &'static str> {
    let parent = scheduler::current_pid();
    let child = scheduler::next_pid();
    let child_top = setup_task_kernel_stack(child)?;
    let parent_top = crate::memory::layout::kernel_stack_for_pid(parent).2;
    gdt::set_kernel_stack(parent_top);
    crate::arch::x86_64::syscall::set_syscall_kernel_stack(parent_top);
    let krsp = unsafe { build_clone_frame(child_top, regs, regs.rcx, user_rsp) };
    scheduler::spawn(Tcb::new(child, krsp, vmm::current_pml4_phys()));
    Ok(child)
}

/// Продублировать текущий Compat_Process в свежий pid с глубоко скопированным
pub fn fork_linux_process(
    regs: &crate::arch::x86_64::linux::regs::SavedRegs,
    clear_child_tid: u64,
    parent_tid: u64,
    child_tid: u64,
) -> Result<(u64, u64), crate::arch::x86_64::linux::errno::Errno> {
    fork_linux_process_with_files(regs, clear_child_tid, parent_tid, child_tid, false)
}

pub fn fork_linux_process_with_files(
    regs: &crate::arch::x86_64::linux::regs::SavedRegs,
    clear_child_tid: u64,
    parent_tid: u64,
    child_tid: u64,
    share_files: bool,
) -> Result<(u64, u64), crate::arch::x86_64::linux::errno::Errno> {
    fork_linux_process_inner(
        regs,
        clear_child_tid,
        parent_tid,
        child_tid,
        None,
        false,
        share_files,
    )
}

/// `vfork` и `clone(CLONE_VM | CLONE_VFORK)` делят протокол ожидания exec/exit.
pub fn vfork_linux_process(
    regs: &crate::arch::x86_64::linux::regs::SavedRegs,
    child_stack: u64,
    clear_child_tid: u64,
    parent_tid: u64,
    child_tid: u64,
    share_files: bool,
) -> Result<u64, crate::arch::x86_64::linux::errno::Errno> {
    let (child, _child_pml4) = fork_linux_process_inner(
        regs,
        clear_child_tid,
        parent_tid,
        child_tid,
        (child_stack != 0).then_some(child_stack),
        true,
        share_files,
    )?;
    Ok(child)
}

fn fork_linux_process_inner(
    regs: &crate::arch::x86_64::linux::regs::SavedRegs,
    clear_child_tid: u64,
    parent_tid: u64,
    child_tid: u64,
    user_rsp_override: Option<u64>,
    vfork: bool,
    share_files: bool,
) -> Result<(u64, u64), crate::arch::x86_64::linux::errno::Errno> {
    use crate::arch::x86_64::linux::errno::Errno;
    crate::arch::cpu::without_interrupts(|| {
        // Проверить выходы TID ДО появления ребёнка, чтобы плохой указатель дал
        if parent_tid != 0 && crate::arch::x86_64::linux::check_user_ptr(parent_tid, 4).is_err() {
            return Err(Errno::EFAULT);
        }
        if child_tid != 0 && crate::arch::x86_64::linux::check_user_ptr(child_tid, 4).is_err() {
            return Err(Errno::EFAULT);
        }
        let parent = scheduler::current_pid();
        let child = scheduler::next_pid();
        let parent_pml4 = vmm::current_pml4_phys();
        let child_pml4 = vmm::new_user_pml4().map_err(|_| Errno::ENOMEM)?;
        // Разделение copy-on-write: ребёнок отражает листовые кадры родителя
        if vmm::fork_user_space_cow(parent_pml4, child_pml4).is_err() {
            vmm::clone_user_space(parent_pml4, child_pml4).map_err(|_| Errno::ENOMEM)?;
        }
        let child_top = setup_task_kernel_stack(child).map_err(|_| Errno::ENOMEM)?;
        // setup_task_kernel_stack направляет TSS RSP0 / стек syscall на РЕБЁНКА;
        let parent_top = crate::memory::layout::kernel_stack_for_pid(parent).2;
        gdt::set_kernel_stack(parent_top);
        crate::arch::x86_64::syscall::set_syscall_kernel_stack(parent_top);
        // Ребёнок возобновляется на return RIP родителя. Обычный fork берёт
        let user_rsp = match user_rsp_override {
            Some(rsp) => rsp,
            None => unsafe {
                ((regs as *const crate::arch::x86_64::linux::regs::SavedRegs as *const u64).add(15))
                    .read()
            },
        };
        let krsp = unsafe { build_clone_frame(child_top, regs, regs.rcx, user_rsp) };
        // Зарегистрировать CompatState ребёнка ДО постановки в очередь, чтобы его
        if !compat::fork_current_compat_with_files(child, clear_child_tid, child_pml4, share_files)
        {
            return Err(Errno::EINVAL);
        }
        // Ребёнок наследует управляющий терминал родителя: консольная сессия —
        crate::drivers::session::inherit_bind(child);
        if vfork {
            // Зарегистрировать ожидание ДО постановки ребёнка в очередь: иначе
            scheduler::vfork_register(child, parent);
        }
        scheduler::spawn(Tcb::new(child, krsp, child_pml4));
        // SAFETY: оба указателя проверены выше, всё ещё внутри окна с
        // выключенными прерываниями — ни одна задача не могла изменить эти
        // отображения, а CR3 родителя активен, поэтому запись в пространство
        // родителя прямая. Запись на стороне ребёнка идёт через физический кадр
        if parent_tid != 0 {
            unsafe { (parent_tid as *mut u32).write_unaligned(child as u32) }
        }
        if child_tid != 0 {
            if let Some(phys) = vmm::virt_to_phys_in(child_pml4, child_tid) {
                unsafe { (vmm::phys_to_virt(phys) as *mut u32).write_unaligned(child as u32) }
            }
        }
        crate::info!(
            "[linux] {}: parent pid={} pml4=0x{:x} -> child pid={} pml4=0x{:x}",
            if vfork { "vfork" } else { "fork" },
            parent,
            parent_pml4,
            child,
            child_pml4
        );
        Ok((child, child_pml4))
    })
}
