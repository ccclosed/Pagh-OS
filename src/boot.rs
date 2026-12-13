// boot.rs — оркестратор загрузки ядра
// Этот модуль владеет упорядоченной последовательностью инициализации ядра,
// MMIO LAPIC/IOAPIC пока остаётся здесь (переедет к владельцам APIC/памяти).

use core::sync::atomic::Ordering;

use crate::{arch, drivers, memory, net, shell, task, vfs};
use crate::{debug, error, info, warn};
use crate::{BASE_REVISION, HHDM_REQUEST, KERNEL_ADDR_REQUEST, MEMMAP_REQUEST, MODULES_REQUEST};
use crate::{HHDM_OFFSET, KERNEL_BASE, KERNEL_SIZE};

/// Централизованный обработчик фатальной ошибки загрузки (Requirement 1.4).
fn fatal(step: &str) -> ! {
    error!("boot: {} failed", step);
    crate::drivers::earlyfb::errorln(format_args!("BOOT FAILED at step: {}", step));
    arch::cpu::halt_loop();
}

/// Объявить, что шаг загрузки вот-вот начнётся, на аварийной консоли.
fn step_begin(visible: bool, name: &str) {
    if visible {
        crate::drivers::earlyfb::println(format_args!("  >  {}", name));
    }
}

/// Отметить завершённый шаг загрузки на аварийной консоли (если она есть).
fn step(visible: bool, name: &str) {
    if visible {
        crate::drivers::earlyfb::println(format_args!("  ok  {}", name));
    }
}

/// Выполнить упорядоченную инициализацию ядра и уйти в idle-цикл.
pub fn start() -> ! {
    // Шаг 0: включить SSE прежде всего остального. Ядро и обработчики
    arch::cpu::enable_sse();

    // Аварийная консоль поднимается до всего, что может упасть, и не требует
    crate::logfile::enable_buffering();

    let visible = crate::drivers::earlyfb::init();
    if visible {
        crate::drivers::earlyfb::clear();
        crate::drivers::earlyfb::println(format_args!(
            "pagh {} booting (emergency console)",
            env!("CARGO_PKG_VERSION")
        ));
    }

    step_begin(visible, "init_serial");
    init_serial();
    step(visible, "serial");
    // PAT программируется сразу после serial: это ещё до PMM/VMM и до любого
    step_begin(visible, "init_pat");
    init_pat();
    step(visible, "pat");
    step_begin(visible, "check_base_revision");
    check_base_revision();
    step(visible, "base revision");
    step_begin(visible, "read_limine_responses");
    read_limine_responses();
    step(visible, "limine responses");
    step_begin(visible, "init_descriptor_tables");
    init_descriptor_tables();
    step(visible, "gdt + idt");
    step_begin(visible, "init_syscalls");
    init_syscalls();
    step(visible, "syscalls");
    step_begin(visible, "init_pmm");
    init_pmm();
    step(visible, "pmm");
    step_begin(visible, "init_vmm");
    init_vmm();
    step(visible, "vmm");
    step_begin(visible, "init_heap");
    init_heap();
    step(visible, "heap");
    step_begin(visible, "premap_kernel_stacks");
    memory::vmm::premap_kernel_stack_tables();
    step(visible, "stacks");
    step_begin(visible, "init_apic");
    init_apic();
    step(visible, "apic");
    step_begin(visible, "init_drivers");
    init_drivers();
    step(visible, "drivers");
    step_begin(visible, "init_virtio");
    init_virtio();
    step(visible, "virtio");
    step_begin(visible, "init_scheduler");
    init_scheduler();
    step(visible, "scheduler");
    step_begin(visible, "init_usb");
    init_usb();
    step(visible, "usb");
    step_begin(visible, "init_vfs");
    init_vfs();
    step(visible, "vfs");
    step_begin(visible, "init_ramdisk");
    init_ramdisk();
    step(visible, "ramdisk");
    step_begin(visible, "init_fs");
    init_fs();
    step(visible, "fs");
    step_begin(visible, "init_net");
    init_net();
    step(visible, "net");

    // Загрузка окончена: стереть аварийный трассировочный вывод, чтобы shell
    if visible {
        crate::drivers::earlyfb::clear();
    }

    // Передача в run-фазу (спавнит shell, включает прерывания, уходит в idle).
    kernel_main();
}

/// Маркер boot identity для E2E-драйвера (`tools/e2e.py`).
/// ИНВАРИАНТ: `[BOOTID]` — часть serial-поверхности регрессий (см. `AGENTS.md`
pub const BOOT_ID: &str = "PAGH-BOOTID-0000000000000000";

/// Шаг 1: поднять COM1 (основной приёмник логов).
fn init_serial() {
    drivers::serial::init();
    info!("serial");
    // Печатается первой, сразу после подъёма UART, чтобы тег уцелел, даже если
    info!("[BOOTID] {}", BOOT_ID);
}

/// Шаг 1.5: включить write-combining в `IA32_PAT` (MSR 0x277).
fn init_pat() {
    arch::x86_64::pat::init();
}

/// Шаг 2: проверить, что Limine дал поддерживаемую базовую ревизию.
fn check_base_revision() {
    if !BASE_REVISION.is_supported() {
        fatal("base revision");
    }
    info!("base revision");
}

/// Шаг 3: прочитать обязательные ответы Limine (смещение HHDM + адрес ядра)
fn read_limine_responses() {
    match HHDM_REQUEST.response() {
        Some(hhdm) => HHDM_OFFSET.store(hhdm.offset, Ordering::Relaxed),
        None => fatal("hhdm"),
    }

    match KERNEL_ADDR_REQUEST.response() {
        Some(kaddr) => {
            KERNEL_BASE.store(kaddr.virtual_base, Ordering::Relaxed);
            // KERNEL_SIZE — размер образа ядра, точно вычисленный из символов
            KERNEL_SIZE.store(memory::layout::kernel_size(), Ordering::Relaxed);
        }
        None => fatal("kernel address"),
    }

    info!("limine responses");
}

/// Шаг 4: загрузить GDT (с TSS/IST) и установить IDT.
fn init_descriptor_tables() {
    arch::x86_64::gdt::init();
    arch::x86_64::idt::init();
    info!("gdt + idt");
}

/// Шаг 4.5: включить быстрый интерфейс системных вызовов SYSCALL/SYSRET.
/// Должен идти после `init_descriptor_tables`, потому что `syscall::init` читает
fn init_syscalls() {
    arch::x86_64::syscall::init();
    info!("syscalls");
}

/// Шаг 5: инициализировать аллокатор физических кадров по memmap Limine.
fn init_pmm() {
    match MEMMAP_REQUEST.response() {
        Some(memmap) => memory::pmm::init(memmap),
        None => fatal("memmap"),
    }
    info!("pmm");
}

/// Шаг 6: инициализировать менеджер виртуальной памяти поверх HHDM.
fn init_vmm() {
    let hhdm_offset = HHDM_OFFSET.load(Ordering::Relaxed);
    memory::vmm::init(hhdm_offset);
    info!("vmm");
}

/// Шаг 7: инициализировать кучу ядра / глобальный аллокатор.
fn init_heap() {
    memory::heap::init();
    info!("heap");
}

/// Шаг 8: инициализировать APIC и направить IRQ клавиатуры.
/// APIC сам владеет маппингом MMIO LAPIC/IOAPIC (Requirement 7.4): `apic::init()`
fn init_apic() {
    arch::x86_64::apic::init();

    // Направить IRQ1 (клавиатура) -> вектор 33 и зарегистрировать обработчик.
    arch::x86_64::apic::route_irq(1, 33);
    arch::x86_64::apic::register_irq(33, drivers::ps2_kbd::irq_handler);

    // Направить IRQ12 (PS/2 мышь) -> вектор 44 и зарегистрировать обработчик.
    arch::x86_64::apic::route_irq(12, 44);
    arch::x86_64::apic::register_irq(44, drivers::ps2_mouse::irq_handler);

    info!("apic");
}

/// Шаг 9: инициализировать device manager (PS/2 клавиатура + framebuffer).
fn init_drivers() {
    drivers::init();
    info!("drivers");
}

/// Шаг 9.5: найти и подключить virtio-устройства (перечисление PCI + драйверы).
fn init_virtio() {
    let devs = drivers::pci::enumerate();
    drivers::virtio::blk::init_blk(&devs);
    info!("virtio");
}

/// Шаг 10: инициализировать вытесняющий планировщик.
/// Мёртвый/до-эпоховый RTC даёт `0`; файл печатает его дословно, а контракт
fn init_scheduler() {
    task::scheduler::init();
    task::stat::set_boot_unix(arch::x86_64::linux::rtc::now_unix());
    info!("scheduler");
}

/// Шаг 11: инициализировать виртуальную файловую систему.
fn init_vfs() {
    debug!("About to call vfs::init()...");
    vfs::init();
    debug!("vfs::init() returned");
    info!("vfs");
}

/// Шаг 11.35: поднять хост-контроллер USB, если он есть в машине.
fn init_usb() {
    let devices = crate::drivers::pci::enumerate();
    if crate::drivers::xhci::init(&devices) {
        info!("xhci");
    } else {
        debug!("usb: no xHCI controller");
    }
}

/// Шаг 11.4: зарегистрировать загруженный с загрузчика образ диска как RAM-диск.
fn init_ramdisk() {
    let Some(response) = MODULES_REQUEST.response() else {
        return;
    };
    for module in response.modules() {
        let path = module.path();
        if !path.ends_with(".img") {
            continue;
        }
        let data = module.data();
        if data.is_empty() {
            warn!("ramdisk: module {} is empty; skipped", path);
            continue;
        }
        // SAFETY: a Limine module is a kernel-owned buffer in the HHDM that the
        // PMM keeps reserved for the kernel's lifetime, and no other block device
        // aliases it. `drivers::memdisk` only does bounds-checked byte copies.
        let sectors = unsafe {
            crate::drivers::memdisk::register("ram0", data.as_ptr() as usize, data.len())
        };
        if sectors == 0 {
            warn!(
                "ramdisk: module {} is smaller than one sector; skipped",
                path
            );
            continue;
        }
        info!(
            "ramdisk: {} ({} KiB, {} sectors) registered as ram0",
            path,
            data.len() / 1024,
            sectors
        );
        return;
    }
}

/// Шаг 11.5: поднять ext2 на реальном диске virtio-blk/NVMe и смонтировать
/// имени (issue #33; на реальном железе SSD самой машины — как раз такое
fn init_fs() {
    use crate::fs::ext2::Ext2Fs;
    use crate::fs::format_policy::{format_allowed, Refusal};

    // Подключить NVMe до обхода разделов: на реальной машине это тот диск,
    // что несёт таблицу разделов, и раздел с ext2 должен быть виден до выбора
    {
        let devices = crate::drivers::pci::enumerate();
        if let Ok(true) = crate::drivers::nvme::attach(&devices) {
            crate::drivers::nvme::register_block_device();
            info!("fs: NVMe controller attached");
        }
    }

    // Разделы для каждого зарегистрированного целого устройства: на реальной
    // машине диск несёт таблицу разделов, и pagh должен уметь использовать ОДИН
    for (name, _sectors) in drivers::list_blocks() {
        if let Some(dev) = drivers::get_block(&name) {
            // Только целые устройства: сами разделы никогда не разбираются повторно.
            let is_partition = match name.rfind('p') {
                Some(pos) => {
                    !name[pos + 1..].is_empty()
                        && name[pos + 1..].chars().all(|c| c.is_ascii_digit())
                }
                None => false,
            };
            if !is_partition {
                drivers::partition::register_partitions(&dev);
            }
        }
    }

    // Оператор смотрит список до того, как ядро что-то решит. Это ЕДИНСТВЕННОЕ
    let partitions = drivers::partition::candidates();
    let menu = crate::boot_menu::run(&partitions);
    // Какое действие записать в маркер, решается ДО `match menu` ниже: `Choice`
    let menu_action = match &menu {
        crate::boot_menu::Choice::Format(_) => crate::fs::mount_choice::Action::Format,
        _ => crate::fs::mount_choice::Action::Mount,
    };

    // SAFETY-CRITICAL, и поэтому ниже ничего не форматирует само по себе: без
    // выбора в меню boot-путь только МОНТИРУЕТ том, который уже несёт
    // собственный журнальный маркер pagh. Структурно валидная ext2/ext4 чужая
    // файловая система — это чья-то Linux-система: её монтирование перепишет
    for (dev, content) in &partitions {
        if matches!(content, drivers::partition::PartitionContent::ForeignExt2) {
            warn!(
                "fs: {} holds a foreign (non-pagh) filesystem; leaving it untouched",
                dev.name()
            );
        }
    }

    // Приоритет носителей: выбор оператора, иначе том, который pagh сам
    let mut blk = match &menu {
        crate::boot_menu::Choice::Mount(dev) => {
            info!("fs: operator chose to mount {}", dev.name());
            Some(alloc::sync::Arc::clone(dev))
        }
        crate::boot_menu::Choice::Format(dev) => {
            warn!("fs: operator chose to format {}", dev.name());
            Some(alloc::sync::Arc::clone(dev))
        }
        crate::boot_menu::Choice::Skip => partitions
            .iter()
            .find(|(_, content)| {
                matches!(content, drivers::partition::PartitionContent::PaghVolume)
            })
            .map(|(dev, _)| {
                info!("fs: using partition {} (pagh volume)", dev.name());
                alloc::sync::Arc::clone(dev)
            })
            .or_else(|| {
                drivers::get_block("ram0").inspect(|_| {
                    info!("fs: using the RAM disk from the boot medium");
                })
            })
            .or_else(|| drivers::get_block("virtio-blk0"))
            .or_else(|| {
                let devices = crate::drivers::pci::enumerate();
                if let Ok(true) = crate::drivers::nvme::attach(&devices) {
                    crate::drivers::nvme::register_block_device();
                    info!("fs: using NVMe block device");
                }
                drivers::get_block("nvme0")
            }),
    };
    let blk = match blk.take() {
        Some(b) => b,
        None => {
            warn!("fs: no block device at all; /mnt not mounted");
            warn!("fs: attach a disk, or boot an image that carries one (`module_path: boot():/disk.img`)");
            info!("fs (no disk)");
            return;
        }
    };

    // Форматировать только то, что человек явно попросил отформатировать в
    let root = match menu {
        crate::boot_menu::Choice::Format(_) => {
            warn!(
                "fs: formatting {} on the operator's explicit instruction (menu)",
                blk.name()
            );
            if let Err(e) = Ext2Fs::format(blk.clone()) {
                error!("fs: format failed: {:?}; /mnt not mounted", e);
                return;
            }
            match Ext2Fs::mount(blk.clone()) {
                Ok(root) => root,
                Err(e) => {
                    error!("fs: post-format mount failed: {:?}", e);
                    return;
                }
            }
        }
        // Явное «смонтировать это» НИКОГДА молча не превращается в
        crate::boot_menu::Choice::Mount(_) => match Ext2Fs::mount(blk.clone()) {
            Ok(root) => root,
            Err(e) => {
                error!(
                    "fs: mounting {} failed: {:?}; nothing was written - reboot and press F in the disk menu to format it",
                    blk.name(),
                    e
                );
                info!("fs (mount failed, nothing formatted)");
                return;
            }
        },
        crate::boot_menu::Choice::Skip => match Ext2Fs::mount(blk.clone()) {
            Ok(root) => root,
            Err(first_error) => {
                let has_superblock = Ext2Fs::has_valid_superblock(&*blk);
                // Проверка выполняется только здесь: неудачное монтирование —
                let probe = crate::fs::device::probe_boot_area(&*blk);
                // Единственный способ разрешить форматирование непустого
                let allow_destructive = probe.is_marked();
                if allow_destructive {
                    warn!(
                        "fs: {} carries the PAGH-FORMAT opt-in marker; formatting over existing data",
                        blk.name()
                    );
                }
                match format_allowed(probe.layout(), has_superblock, allow_destructive) {
                    Ok(()) => {
                        info!(
                            "fs: formatting {} ({}), ext2 + WAL...",
                            blk.name(),
                            probe.layout().name()
                        );
                        if let Err(e) = Ext2Fs::format(blk.clone()) {
                            error!("fs: format failed: {:?}; /mnt not mounted", e);
                            return;
                        }
                        match Ext2Fs::mount(blk.clone()) {
                            Ok(root) => root,
                            Err(e) => {
                                error!("fs: post-format mount failed: {:?}", e);
                                return;
                            }
                        }
                    }
                    Err(refusal) => {
                        match refusal {
                            // Формулировка сохранена байт-в-байт: это историческая
                            Refusal::ExistingFilesystem => error!(
                                "fs: existing ext2 mount failed: {:?}; refusing destructive reformat",
                                first_error
                            ),
                            other => error!(
                                "fs: refusing to format {} ({}): {:?}",
                                blk.name(),
                                other.reason(),
                                first_error
                            ),
                        }
                        // Пути вперёд внутри гостя нет (в shell нет `mkfs`),
                        error!(
                            "fs: {} left untouched; reboot and use the disk menu (F + the typed \
                             device name), or run `disk setup` at the shell to format it \
                             deliberately, or zero the start of the device (`wipefs -a` / `dd` \
                             from another system) / write the {} marker",
                            blk.name(),
                            crate::fs::format_policy::OPT_IN_MARKER_NAME
                        );
                        return;
                    }
                }
            }
        },
    };

    match vfs::mount_at_named("/mnt", root, "ext2") {
        Ok(()) => {
            info!("ext2 mounted at /mnt");
            fs_boot_demo();
            crate::provision::seed();
            // МАРКЕР ВЫБОРА МОНТИРОВАНИЯ ПИШЕТСЯ ПОСЛЕДНИМ, как и
            if crate::boot_menu::record_choice(&*blk, menu_action) {
                crate::provision::record_mount_choice(blk.name(), menu_action.name());
            }
        }
        Err(e) => error!("fs: mount_at(/mnt) failed: {:?}", e),
    }
    info!("fs");
}

/// Насколько глубоко [`probe_boot_area`] смотрит в устройство: 1 MiB.
const PROBE_LIMIT: u64 = 1024 * 1024;

/// Шаг 11.6: поднять сеть. Перечисляет PCI, подключает NIC e1000, строит
fn init_net() {
    match net::init() {
        Ok(()) => {
            net::udp_echo_enable(7);
            net::tcp_echo_listen(7);
            info!("net");
        }
        Err(e) => {
            warn!("net: no interface available ({:?}); networking disabled", e);
            info!("net (no nic)");
        }
    }
}

/// Одноразовый boot self-demo: прогнать журналируемую запись и чтение с
fn fs_boot_demo() {
    use crate::vfs::{self, VfsError};

    const CONTENT: &[u8] = b"pagh-ext2-journaled-write-OK";

    let dir = match vfs::lookup_path("/mnt") {
        Ok(d) => d,
        Err(e) => {
            warn!("fs demo: /mnt lookup failed: {:?}", e);
            return;
        }
    };

    // Создать или открыть demo-файл (терпеть его существование с прошлой
    let file = match dir.create_file("bootdemo.txt") {
        Ok(f) => f,
        Err(VfsError::AlreadyExists) => match dir.lookup("bootdemo.txt") {
            Ok(f) => {
                // Диск переживает загрузки; более короткая demo-строка не должна
                let _ = f.truncate(0);
                f
            }
            Err(e) => {
                warn!("fs demo: open existing failed: {:?}", e);
                return;
            }
        },
        Err(e) => {
            warn!("fs demo: create_file failed: {:?}", e);
            return;
        }
    };

    match file.write(0, CONTENT) {
        Ok(n) if n == CONTENT.len() => {}
        Ok(n) => {
            warn!("fs demo: short write ({} of {} bytes)", n, CONTENT.len());
            return;
        }
        Err(e) => {
            warn!("fs demo: write failed: {:?}", e);
            return;
        }
    }
    dir.sync();

    // Перечитать через свежий lookup, чтобы не зависеть от кэшированного состояния узла.
    let rfile = match vfs::lookup_path("/mnt/bootdemo.txt") {
        Ok(f) => f,
        Err(e) => {
            warn!("fs demo: read-back lookup failed: {:?}", e);
            return;
        }
    };
    let mut buf = [0u8; 64];
    match rfile.read(0, &mut buf) {
        Ok(n) if n == CONTENT.len() && &buf[..n] == CONTENT => {
            info!(
                "fs demo: /mnt/bootdemo.txt write+read round-trip PASS ({} bytes)",
                n
            );
        }
        Ok(n) => {
            error!("fs demo: read-back MISMATCH ({} bytes): FAIL", n);
        }
        Err(e) => warn!("fs demo: read-back failed: {:?}", e),
    }
}

/// Run-фаза: запустить поток shell, включить прерывания и стать idle-циклом.
fn kernel_main() -> ! {
    // Проба энтропии (issue #16). `AT_RANDOM` не может fail closed — glibc
    crate::security::entropy::report_capabilities();

    debug!("Spawning shell thread...");
    task::scheduler::kernel_thread_spawn_named(shell_thread, "shell");
    debug!("Shell thread spawned (PID should be 1)");

    // Диспетчер физического ввода. Производители (PS/2 IRQ1/IRQ12 и USB HID из
    task::scheduler::kernel_thread_spawn_named(crate::drivers::inputd::inputd_thread, "inputd");

    // Спавнить поток опроса сети (R13.4). Он должен стартовать, когда
    task::scheduler::kernel_thread_spawn_named(net::net_thread, "netd");

    // Поток опроса USB: перечисляет новые устройства и собирает HID-отчёты.
    task::scheduler::kernel_thread_spawn_named(crate::drivers::xhci::usb_thread, "usb");

    // Поток mass storage: probe новых USB-накопителей и снятие исчезнувших.
    task::scheduler::kernel_thread_spawn_named(
        crate::drivers::usb_storage::usb_storage_thread,
        "usb-storage",
    );

    // Зеркало логов: сливает in-memory ring в /mnt/pagh-log.txt. Отдельный поток
    // прерываний и паники, где обращение к файловой системе приведёт к дедлоку.
    task::scheduler::kernel_thread_spawn_named(crate::logfile::flush_thread, "logd");
    debug!("Net thread spawned");

    // Спавнить встроенный ring-3 тестовый пользовательский процесс
    #[cfg(not(any(
        feature = "lx_selftest",
        feature = "lx_livetest",
        feature = "lx_bigindex",
        feature = "lx_tlsbig"
    )))]
    match task::process::spawn_test_user_process() {
        Ok(pid) => info!("user test process spawned (pid {})", pid),
        Err(e) => error!("user test process failed: {}", e),
    }

    // Boot-time self-test Linux-совместимости (cargo feature `lx_selftest`).
    #[cfg(feature = "lx_selftest")]
    crate::selftest_lx::run();

    // Пост-сетевые проверки в одном потоке, чтобы идти *последовательно* и не
    // конкурировать за сетевой насос. Локальный end-to-end `apt`-тест
    #[cfg(feature = "lx_selftest")]
    task::scheduler::kernel_thread_spawn_named(
        crate::selftest_lx::run_post_net_checks,
        "lx-selftest",
    );

    // In-guest apt performance benchmark (cargo feature `lx_apt_bench`).
    #[cfg(feature = "lx_apt_bench")]
    task::scheduler::kernel_thread_spawn_named(crate::selftest_lx::run_apt_bench, "lx-apt-bench");

    // Живая проверка полного обновления (cargo feature `lx_livetest`).
    // (конфиг HTTPS по умолчанию, НЕ локальный mini-repo). На практике
    // взаимоисключающи: если включены обе фичи, побеждает локальный selftest,
    #[cfg(all(feature = "lx_livetest", not(feature = "lx_selftest")))]
    task::scheduler::kernel_thread_spawn_named(
        crate::selftest_lx::run_live_update_check,
        "lx-live",
    );

    // ДИАГНОСТИКА (Part B): воспроизведение краша на стадии разбора apt-update
    // на ЛОКАЛЬНОМ большом индексе (cargo feature `lx_bigindex`). Спавнится
    #[cfg(feature = "lx_bigindex")]
    task::scheduler::kernel_thread_spawn_named(
        crate::selftest_lx::run_bigindex_check,
        "lx-bigindex",
    );

    // Регрессия большого HTTPS-потока (cargo feature `lx_tlsbig`, issue #19).
    #[cfg(all(
        feature = "lx_tlsbig",
        not(any(feature = "lx_selftest", feature = "lx_livetest"))
    ))]
    task::scheduler::kernel_thread_spawn_named(crate::selftest_lx::run_tls_big_check, "lx-tlsbig");

    // Первая загрузка базового userland (glibc + python3) теперь opt-in.

    arch::cpu::enable_interrupts();
    info!("interrupts enabled");

    // Главный поток становится idle-циклом.
    arch::cpu::halt_loop()
}

/// Поток ядра shell: дать планировщику стабилизироваться, затем запустить shell.
fn shell_thread() {
    // Дать планировщику время стабилизироваться.
    for _ in 0..1_000_000 {
        core::hint::spin_loop();
    }

    // Первая загрузка больше не останавливается на вопросе о загрузке python3:
    shell::shell_main();
}
