//! Устройства, точки монтирования, память и список процессов.

use super::{format, getopt, shell_println, GetoptItem, OptSpec, ShellCtx, String};

/// `pci`: перечислить и показать PCI-устройства.
pub(in crate::shell) fn cmd_pci(_ctx: &mut ShellCtx, _args: &[&str]) {
    let devices = crate::drivers::pci::enumerate();
    if devices.is_empty() {
        shell_println("pci: no devices found");
    } else {
        for dev in devices.iter() {
            let a = dev.address;
            let tag = if dev.is_virtio() { " [virtio]" } else { "" };
            shell_println(&alloc::format!(
                "{:02x}:{:02x}.{} {:04x}:{:04x} {:02x}:{:02x}{}",
                a.bus,
                a.device,
                a.function,
                dev.vendor_id,
                dev.device_id,
                dev.class,
                dev.subclass,
                tag
            ));
        }
    }
}

/// `usb`: состояние контроллера и устройств ввода.
pub(in crate::shell) fn cmd_usb(_ctx: &mut ShellCtx, _args: &[&str]) {
    let summary = crate::drivers::xhci::summary();
    let (kb_reports, mouse_reports, unmapped) = crate::drivers::usb_hid::stats();
    if summary.controllers == 0 {
        shell_println("usb: no xHCI controller on the PCI bus");
        shell_println("usb: the kernel drives xHCI only; a PS/2 keyboard needs no driver");
        return;
    }
    if summary.ports == 0 {
        shell_println(&alloc::format!(
            "usb: {} controller(s) found, none could be started (see the boot log)",
            summary.controllers
        ));
        return;
    }
    shell_println(&alloc::format!(
        "usb: {} controller(s), active one {} ports, {} HID device(s), {} report(s)",
        summary.controllers,
        summary.ports,
        summary.devices,
        summary.reports
    ));
    shell_println(&alloc::format!(
        "usb: key reports {}, mouse reports {}, unmapped usages {}",
        kb_reports,
        mouse_reports,
        unmapped
    ));
    // Восстановление endpoint: ненулевой счётчик сбросов — доказательство, что
    shell_println(&alloc::format!(
        "usb: HID endpoint reset(s) {}, bad report(s) {}",
        summary.hid_recoveries,
        summary.hid_bad_reports
    ));
    shell_println("  PORT  PORTSC      CONNECT  ENABLED  POWER  SPEED  LINK");
    for (port, sc) in crate::drivers::xhci::port_status() {
        let (ccs, ped, pp, speed, pls) = crate::drivers::xhci::decode_portsc(sc);
        let speed_text = match speed {
            1 => "full",
            2 => "low",
            3 => "high",
            4 => "super",
            _ => "-",
        };
        shell_println(&alloc::format!(
            "  {:>4}  {:#010x}  {:>7}  {:>7}  {:>5}  {:>5}  {}",
            port,
            sc,
            ccs,
            ped,
            pp,
            speed_text,
            match pls {
                0 => "U0",
                3 => "U3",
                5 => "RxDetect",
                _ => "poll",
            }
        ));
    }
    shell_println("usb: a keyboard shows as `ccs=true` on its port, then `HID device on port N`");
}

/// `disk`: блочные устройства и осознанный путь к отформатированному `/mnt`.
pub(in crate::shell) fn cmd_disk(_ctx: &mut ShellCtx, args: &[&str]) {
    crate::shell::disk::cmd(args);
}

/// `mount …`: честная заглушка — shell не монтирует, и это не «нет mount(2)».
///
/// `mount(2)` (nr 165) и `umount2(2)` (nr 166) в ядре есть, но это root-only
/// контракт для USB pagh-томов (`usbNpM` → `/usbNpM`), и вызывает их
/// root-композитор после `ADD` из `/dev/uevent`, а не shell: произвольную ФС
/// ядро не монтирует (только pagh-ext2 с WAL), а у shell нет отдельной
/// пользовательской идентичности. Блочные устройства обслуживает `disk`
/// (`list`/`setup`/`mount <n>`/`format <n>`), поэтому заглушка не изображает
/// операцию, а называет рабочую альтернативу и не трогает VFS.

pub(in crate::shell) fn cmd_mount(_ctx: &mut ShellCtx, _args: &[&str]) {
    shell_println(
        "mount: the shell command is not implemented; mount(2) (nr 165) exists for USB pagh volumes",
    );
    shell_println(
        "mount: the root compositor mounts usbNpM at /usbNpM after an ADD from /dev/uevent",
    );
    shell_println("mount: use `disk list` / `disk mount <n>` for block devices");
}

/// `umount …`: та же заглушка, что [`cmd_mount`] — `umount2(2)` (nr 166) зовёт
/// root-композитор, не shell; `MNT_FORCE` допустим только для dead-устройства.
pub(in crate::shell) fn cmd_umount(_ctx: &mut ShellCtx, _args: &[&str]) {
    shell_println(
        "umount: the shell command is not implemented; umount2(2) (nr 166) is called by the root compositor",
    );
    shell_println("umount: use `disk` to inspect the mounted ext2 volume");
}

/// Опции `df`: `-h` — двоичные единицы (KiB/MiB/…), `-H` — SI (KB/MB/…).
const DF_OPTIONS: &[OptSpec] = &[getopt::short('h'), getopt::short('H')];

/// Единицы `df`: блоки 1K (по умолчанию), двоичные `-h`, десятичные `-H`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DfUnits {
    Blocks,
    Human1024,
    Human1000,
}

pub(in crate::shell) fn cmd_df(_ctx: &mut ShellCtx, args: &[&str]) {
    let mut units = DfUnits::Blocks;
    let parsed = match getopt::parse(args, DF_OPTIONS) {
        Ok(parsed) => parsed,
        Err(e) => {
            shell_println(&alloc::format!("df: {}", e));
            shell_println("df: usage: df [-h] [-H]");
            return;
        }
    };
    for item in parsed {
        match item {
            GetoptItem::Opt { spec, .. } => match spec.short {
                // Как coreutils: последний из -h/-H задаёт единицы.
                Some('h') => units = DfUnits::Human1024,
                Some('H') => units = DfUnits::Human1000,
                _ => {}
            },
            GetoptItem::Operand(extra) => {
                shell_println(&alloc::format!("df: unexpected operand: {}", extra));
                shell_println("df: usage: df [-h] [-H]");
                return;
            }
        }
    }
    let human = units != DfUnits::Blocks;
    if human {
        shell_println("Filesystem       Size   Used  Avail Use% Mounted on");
    } else {
        shell_println("Filesystem     1K-blocks  Used Available Use% Mounted on");
    }
    let size_cell = |bytes: u64| -> alloc::string::String {
        match units {
            DfUnits::Blocks => alloc::format!("{}", bytes),
            DfUnits::Human1024 => human_size(bytes.saturating_mul(1024)),
            DfUnits::Human1000 => si_size(bytes.saturating_mul(1024)),
        }
    };
    // Байты для строк без fs_stat (ramfs/rootfs `Used`): те же единицы, что у
    let human_cell = |bytes: u64| -> alloc::string::String {
        match units {
            DfUnits::Human1000 => si_size(bytes),
            _ => human_size(bytes),
        }
    };
    for mount in crate::vfs::mount_snapshot() {
        let fs = mount.fs;
        let point = &mount.point;
        let stats = crate::vfs::lookup_path(point)
            .ok()
            .and_then(|node| node.fs_stat());
        match stats {
            Some(s) if s.block_size > 0 => {
                let block_kb = (s.block_size / 1024).max(1);
                let total = s.blocks_total.saturating_mul(block_kb);
                let free = s.blocks_free.saturating_mul(block_kb);
                let used = total.saturating_sub(free);
                let pct = if total == 0 {
                    0
                } else {
                    used.saturating_mul(100) / total
                };
                if human {
                    shell_println(&format!(
                        "{:<12} {:>11} {:>9} {:>11} {:>3}% {}",
                        fs,
                        size_cell(total),
                        size_cell(used),
                        size_cell(free),
                        pct,
                        point
                    ));
                } else {
                    shell_println(&format!(
                        "{:<12} {:>9} {:>5} {:>9} {:>3}% {}",
                        fs, total, used, free, pct, point
                    ));
                }
            }
            // Ёмкости для отчёта нет (контракт VFS: `fs_stat() == None`). Ramfs
            _ => {
                let used = crate::vfs::lookup_path(point)
                    .ok()
                    .map(|node| tree_bytes(&node, 0))
                    .unwrap_or(0);
                if matches!(fs, "ramfs" | "rootfs") && used > 0 {
                    if human {
                        shell_println(&format!(
                            "{:<12} {:>11} {:>9} {:>11} {:>3}% {}",
                            fs,
                            "-",
                            human_cell(used),
                            "-",
                            "-",
                            point
                        ));
                    } else {
                        shell_println(&format!(
                            "{:<12} {:>9} {:>5} {:>9} {:>3}% {}",
                            fs,
                            "-",
                            used.div_ceil(1024),
                            "-",
                            "-",
                            point
                        ));
                    }
                } else if human {
                    shell_println(&format!(
                        "{:<12} {:>11} {:>9} {:>11} {:>3}% {}",
                        fs, "-", "-", "-", "-", point
                    ));
                } else {
                    shell_println(&format!(
                        "{:<12} {:>9} {:>5} {:>9} {:>3}% {}",
                        fs, "-", "-", "-", "-", point
                    ));
                }
            }
        }
    }
}

/// Байты, удерживаемые `node` и всем под ним, в ramfs-дереве.
/// Используется `df` для ФС без учёта ёмкости (см. контракт VFS `fs_stat`): они
fn tree_bytes(node: &alloc::sync::Arc<dyn crate::vfs::VfsNode>, depth: usize) -> u64 {
    const MAX_DEPTH: usize = 8;
    if depth > MAX_DEPTH {
        return 0;
    }
    if !node.is_directory() {
        return node.size();
    }
    let Ok(children) = node.readdir() else {
        return 0;
    };
    children
        .iter()
        .map(|child| tree_bytes(child, depth + 1))
        .fold(0u64, |acc, n| acc.saturating_add(n))
}

/// Размеры `df -h` и `df -H` отличаются основанием и подписями единиц.
fn human_size(bytes: u64) -> String {
    format_size(bytes, 1024, ["KiB", "MiB", "GiB", "TiB", "PiB"])
}

fn si_size(bytes: u64) -> String {
    format_size(bytes, 1000, ["K", "M", "G", "T", "P"])
}

fn format_size(bytes: u64, base: u64, units: [&str; 5]) -> String {
    if bytes < base {
        return format!("{} B", bytes);
    }
    let mut scale = base;
    let mut unit = 0;
    while unit + 1 < units.len() && bytes / scale >= base {
        scale *= base;
        unit += 1;
    }
    // Округление с переносом: 1023.96 MiB отображается как 1024.0 MiB.
    let whole = bytes / scale;
    let tenths = ((bytes % scale) * 10 + scale / 2) / scale;
    format!("{}.{} {}", whole + tenths / 10, tenths % 10, units[unit])
}

/// `free`: использование физической памяти и кучи ядра.
pub(in crate::shell) fn cmd_free(_ctx: &mut ShellCtx, args: &[&str]) {
    let mut human = false;
    for a in args {
        if *a == "-h" {
            human = true;
        } else {
            shell_println(&alloc::format!("free: unknown option: {}", a));
            shell_println("free: usage: free [-h]");
            return;
        }
    }
    const PAGE_SIZE: usize = 4096;
    let total = crate::memory::pmm::total_frames().saturating_mul(PAGE_SIZE) as u64;
    let free = crate::memory::pmm::free_frames().saturating_mul(PAGE_SIZE) as u64;
    let used = total.saturating_sub(free);
    let (heap_size, heap_used, heap_free) = crate::memory::heap::stats();
    let (heap_size, heap_used, heap_free) = (heap_size as u64, heap_used as u64, heap_free as u64);

    // Заголовок форматируется теми же ширинами, что строки, чтобы колонки не
    shell_println(&format!(
        "{:<6} {:>13} {:>12} {:>12} {:>12} {:>12}",
        "", "total", "used", "free", "shared", "buffers"
    ));
    let cell = |v: u64| -> alloc::string::String {
        if human {
            human_size(v)
        } else {
            alloc::format!("{}", v / 1024)
        }
    };
    shell_println(&format!(
        "{:<6} {:>13} {:>12} {:>12} {:>12} {:>12}",
        "Mem:",
        cell(total),
        cell(used),
        cell(free),
        cell(0),
        cell(0)
    ));
    shell_println(&format!(
        "{:<6} {:>13} {:>12} {:>12}",
        "Swap:",
        cell(0),
        cell(0),
        cell(0)
    ));
    shell_println(&format!(
        "{:<6} {:>13} {:>12} {:>12}",
        "Heap:",
        cell(heap_size),
        cell(heap_used),
        cell(heap_free)
    ));
}

/// `ps`: живая таблица compat-процессов, отрисованная из `/proc/<pid>/*`.
const PS_OPTIONS: &[OptSpec] = &[getopt::short('e'), getopt::short('f')];

/// Прочитать effective uid процесса из `/proc/<pid>/status` (`Uid:` — четыре
fn proc_effective_uid(pid: u64) -> Option<u32> {
    let mut buf = [0u8; 512];
    let len = crate::vfs::lookup_path(&format!("/proc/{pid}/status"))
        .ok()
        .and_then(|node| node.read(0, &mut buf).ok())
        .unwrap_or(0);
    let text = core::str::from_utf8(&buf[..len]).ok()?;
    let line = text.lines().find(|line| line.starts_with("Uid:"))?;
    line.split_whitespace().nth(2)?.parse().ok()
}

/// `ps [-e] [-f]`: процессы compat и потоки ядра.
pub(in crate::shell) fn cmd_ps(_ctx: &mut ShellCtx, args: &[&str]) {
    let mut full = false;
    let parsed = match getopt::parse(args, PS_OPTIONS) {
        Ok(parsed) => parsed,
        Err(e) => {
            shell_println(&alloc::format!("ps: {}", e));
            shell_println("ps: usage: ps [-e] [-f]");
            return;
        }
    };
    for item in parsed {
        match item {
            GetoptItem::Opt { spec, .. } => match spec.short {
                // `-e` — «все процессы»: это и есть единственный режим.
                Some('e') => {}
                Some('f') => full = true,
                _ => {}
            },
            GetoptItem::Operand(extra) => {
                shell_println(&alloc::format!("ps: unexpected operand: {}", extra));
                shell_println("ps: usage: ps [-e] [-f]");
                return;
            }
        }
    }
    if full {
        shell_println("  UID   PID  PPID STAT COMMAND");
    } else {
        shell_println("  PID  PPID STAT COMMAND");
    }
    // Потоки ядра (сам shell, диспетчер ввода `inputd`, сетевой насос `netd`,
    let kernel_tasks = crate::task::scheduler::task_names_snapshot();
    let mut pids = crate::task::compat::compat_pid_tgid_snapshot();
    pids.sort_by_key(|(pid, _tgid)| *pid);
    let compat_pids: alloc::collections::BTreeSet<u64> = pids.iter().map(|(p, _)| *p).collect();
    for (pid, _tgid) in pids.iter().copied() {
        let mut stat_buf = [0u8; 512];
        let stat_len = crate::vfs::lookup_path(&format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|node| node.read(0, &mut stat_buf).ok())
            .unwrap_or(0);
        let stat = core::str::from_utf8(&stat_buf[..stat_len]).unwrap_or("");
        let (comm, state, ppid) =
            if let (Some(open), Some(close)) = (stat.find('('), stat.rfind(')')) {
                let comm = &stat[open + 1..close];
                let mut fields = stat[close + 1..].trim_start().split(' ');
                (
                    comm,
                    fields.next().unwrap_or("?"),
                    fields.next().unwrap_or("0"),
                )
            } else {
                ("?", "?", "0")
            };
        let mut cmdline = [0u8; 256];
        let cmd_len = crate::vfs::lookup_path(&format!("/proc/{pid}/cmdline"))
            .ok()
            .and_then(|node| node.read(0, &mut cmdline).ok())
            .unwrap_or(0);
        let tokens = || {
            cmdline[..cmd_len]
                .split(|b| *b == 0)
                .filter(|token| !token.is_empty())
        };
        let argv0 = tokens().next().unwrap_or(&[]);
        let command = if argv0.is_empty() {
            format!("[{comm}]")
        } else if full {
            // `-f`: вся командная строка, а не только имя программы.
            let mut joined = String::new();
            for (i, token) in tokens().enumerate() {
                if i > 0 {
                    joined.push(' ');
                }
                joined.push_str(core::str::from_utf8(token).unwrap_or("?"));
            }
            joined
        } else {
            let text = core::str::from_utf8(argv0).unwrap_or(comm);
            String::from(text.rsplit('/').next().unwrap_or(text))
        };
        if full {
            let uid = proc_effective_uid(pid)
                .map(|uid| alloc::format!("{}", uid))
                .unwrap_or_else(|| String::from("-"));
            shell_println(&format!(
                "{:>5} {:>5} {:>5} {:>4} {}",
                uid, pid, ppid, state, command
            ));
        } else {
            shell_println(&format!("{:>5} {:>5} {:>4} {}", pid, ppid, state, command));
        }
    }
    for (pid, name) in kernel_tasks {
        if compat_pids.contains(&pid) {
            continue; // a thread with compat state was already rendered from /proc
        }
        // `T` — остановленное состояние, точно как в /proc/<pid>/stat; всё
        let state = if crate::task::scheduler::is_stopped(pid) {
            "T"
        } else {
            "R"
        };
        if full {
            // У kernel-потока нет записи в /proc: uid честно неизвестен.
            shell_println(&format!(
                "{:>5} {:>5} {:>5} {:>4} [{}]",
                "-", pid, 0, state, name
            ));
        } else {
            shell_println(&format!("{:>5} {:>5} {:>4} [{}]", pid, 0, state, name));
        }
    }
}
