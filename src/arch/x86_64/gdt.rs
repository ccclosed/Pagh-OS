// arch/x86_64/gdt.rs — Global Descriptor Table, TSS, стеки IST.

use core::cell::SyncUnsafeCell;
use core::sync::atomic::{AtomicU16, Ordering};
use x86_64::structures::gdt::{Descriptor, GlobalDescriptorTable, SegmentSelector};
use x86_64::structures::tss::TaskStateSegment;
use x86_64::VirtAddr;

// ─── выделение стеков IST (Interrupt Stack Table) ─────────────────────────

/// Стек IST для Double Fault (16 КиБ, выравнивание 16 байт).
#[repr(C, align(16))]
struct IstStack([u8; 16384]);

// Стеки IST, TSS и GDT живут в `SyncUnsafeCell`, а не в `static mut`, чтобы
// нужную static; корректность держится на инварианте «инициализация один раз,
static IST1_DOUBLE_FAULT: SyncUnsafeCell<IstStack> = SyncUnsafeCell::new(IstStack([0; 16384]));
static IST2_PAGE_FAULT: SyncUnsafeCell<IstStack> = SyncUnsafeCell::new(IstStack([0; 16384]));

// ─── TSS ────────────────────────────────────────────────────────────────

static TSS: SyncUnsafeCell<TaskStateSegment> = SyncUnsafeCell::new(TaskStateSegment::new());

// ─── GDT ────────────────────────────────────────────────────────────────

static GDT: SyncUnsafeCell<GlobalDescriptorTable> =
    SyncUnsafeCell::new(GlobalDescriptorTable::new());

/// Публичные селекторы сегментов, выставляются после `init()`.
pub struct Selectors;

// Значения селекторов хранятся сырыми `u16` в `AtomicU16`: `SegmentSelector` —
// пересборка обёртки при чтении точно, lock-free и без ссылок заменяют прежние
static KERNEL_CODE_SEL: AtomicU16 = AtomicU16::new(0);
static KERNEL_DATA_SEL: AtomicU16 = AtomicU16::new(0);
static USER_CODE_SEL: AtomicU16 = AtomicU16::new(0);
static USER_DATA_SEL: AtomicU16 = AtomicU16::new(0);
static TSS_SEL: AtomicU16 = AtomicU16::new(0);

impl Selectors {
    pub fn kernel_code() -> SegmentSelector {
        // Ставится один раз в init, дальше только чтение; обёртка собирается из сырого значения.
        SegmentSelector(KERNEL_CODE_SEL.load(Ordering::Relaxed))
    }
    pub fn kernel_data() -> SegmentSelector {
        // Ставится один раз в init, дальше только чтение; обёртка собирается из сырого значения.
        SegmentSelector(KERNEL_DATA_SEL.load(Ordering::Relaxed))
    }
    pub fn user_code() -> SegmentSelector {
        // Ставится один раз в init, дальше только чтение; обёртка собирается из сырого значения.
        SegmentSelector(USER_CODE_SEL.load(Ordering::Relaxed))
    }
    pub fn user_data() -> SegmentSelector {
        // Ставится один раз в init, дальше только чтение; обёртка собирается из сырого значения.
        SegmentSelector(USER_DATA_SEL.load(Ordering::Relaxed))
    }
}

// ─── индексы IST (должны совпадать с записями IDT) ──────────────────────

pub const IST_DOUBLE_FAULT: u16 = 1;
pub const IST_PAGE_FAULT: u16 = 2;

// ─── TSS RSP0 (стек перехода ring-3 → ring-0) ───────────────────────────

/// Запрограммировать привилегированный указатель стека `TSS.privilege_stack_table[0]` (RSP0).
/// `rsp0` должен быть (исключающей) вершиной отображённого стека ядра,
pub fn set_kernel_stack(rsp0: u64) {
    // SAFETY: инвариант «инициализация один раз, однопоточно, до прерываний» —
    // TSS принадлежит `SyncUnsafeCell` этого модуля и меняется только здесь и в
    // `init`, без конкурентного доступа. RSP0 пишется через сырой указатель
    // ячейки одной выровненной 64-битной записью; CPU перечитает его при
    unsafe {
        (*TSS.get()).privilege_stack_table[0] = VirtAddr::new(rsp0);
    }
}

// ─── init() ─────────────────────────────────────────────────────────────

/// Политика доступа к портам: в TSS нет I/O-битмапа (`iomap_base` указывает за
/// означает, что даже будущий путь, поднявший IOPL, должен менять этот TSS,
/// SAFETY: должен вызываться один раз при ранней загрузке, до включения
/// прерываний.
pub fn init() {
    // Вершины стеков IST. `.get()` даёт `*mut IstStack` на ячейку; приведение
    // Ссылка на static не создаётся.
    let df_stack_top = IST1_DOUBLE_FAULT.get() as u64 + 16384;
    let pf_stack_top = IST2_PAGE_FAULT.get() as u64 + 16384;

    // SAFETY: инвариант «инициализация один раз, однопоточно, до прерываний» —
    // эксклюзивный доступ к TSS через сырой указатель ячейки; никакой другой код
    // не наблюдает и не меняет TSS во время ранней загрузки.
    unsafe {
        let tss = TSS.get();
        (*tss).interrupt_stack_table[IST_DOUBLE_FAULT as usize] = VirtAddr::new(df_stack_top);
        (*tss).interrupt_stack_table[IST_PAGE_FAULT as usize] = VirtAddr::new(pf_stack_top);
    }

    // Построить дескрипторы GDT.
    // SAFETY: инвариант «инициализация один раз, однопоточно, до прерываний» —
    // эксклюзивный доступ к GDT через сырой указатель ячейки. `&'static TSS`,
    // передаваемый в `Descriptor::tss_segment`, берётся из ячейки TSS, которая
    unsafe {
        let gdt = &mut *GDT.get();
        KERNEL_CODE_SEL.store(
            gdt.append(Descriptor::kernel_code_segment()).0,
            Ordering::Relaxed,
        );
        KERNEL_DATA_SEL.store(
            gdt.append(Descriptor::kernel_data_segment()).0,
            Ordering::Relaxed,
        );
        // ПОРЯДОК ВАЖЕН: `sysretq` загружает CS.sel = STAR[63:48]+16 и
        // пользователя обязан лежать ровно на 8 байт НИЖЕ дескриптора CODE
        USER_DATA_SEL.store(
            gdt.append(Descriptor::user_data_segment()).0,
            Ordering::Relaxed,
        );
        USER_CODE_SEL.store(
            gdt.append(Descriptor::user_code_segment()).0,
            Ordering::Relaxed,
        );
        let tss_ref: &'static TaskStateSegment = &*TSS.get();
        TSS_SEL.store(
            gdt.append(Descriptor::tss_segment(tss_ref)).0,
            Ordering::Relaxed,
        );
    }

    // Загрузить GDT и TSS.
    // SAFETY: инвариант «инициализация один раз, однопоточно, до прерываний».
    // GDT содержит валидные дескрипторы, построенные выше, TSS инициализирован;
    // доступ идёт через сырой указатель ячейки GDT. `&'static`, требуемый
    unsafe {
        let gdt: &'static GlobalDescriptorTable = &*GDT.get();
        gdt.load();
        // Перезагрузить сегмент кода дальним переходом
        core::arch::asm!(
            "push {sel}",
            "lea {tmp}, [2f + rip]",
            "push {tmp}",
            "retfq",
            "2:",
            sel = in(reg) KERNEL_CODE_SEL.load(Ordering::Relaxed) as u64,
            tmp = lateout(reg) _,
            options(preserves_flags),
        );
        // Перезагрузить сегменты данных — ВКЛЮЧАЯ SS.
        core::arch::asm!(
            "mov ds, {sel:x}",
            "mov es, {sel:x}",
            "mov fs, {sel:x}",
            "mov gs, {sel:x}",
            "mov ss, {sel:x}",
            sel = in(reg) KERNEL_DATA_SEL.load(Ordering::Relaxed),
            options(nomem, nostack),
        );
        // Загрузить TSS
        x86_64::instructions::tables::load_tss(SegmentSelector(TSS_SEL.load(Ordering::Relaxed)));
    }

    crate::debug!(
        "GDT loaded: kernel CS={:#x}, DS={:#x}, user CS={:#x}, DS={:#x}, TSS={:#x}",
        KERNEL_CODE_SEL.load(Ordering::Relaxed),
        KERNEL_DATA_SEL.load(Ordering::Relaxed),
        USER_CODE_SEL.load(Ordering::Relaxed),
        USER_DATA_SEL.load(Ordering::Relaxed),
        TSS_SEL.load(Ordering::Relaxed),
    );
}
