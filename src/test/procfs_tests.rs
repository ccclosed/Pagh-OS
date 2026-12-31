use crate::arch::x86_64::linux::mem::{MmapBacking, MmapRegion, VmRegionSet};
use crate::sync::spinlock::Spinlock;
use crate::task::compat::{self, CompatState};
use crate::task::fd::{FdTable, OpenObject, O_CLOEXEC, O_RDONLY};
use crate::task::scheduler;
use crate::vfs::{self, VfsError, VfsNode};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

/// Read a whole node through the VFS API (the same shape `sys_read` uses).
fn read_all(node: &Arc<dyn VfsNode>) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 512];
    let mut off = 0u64;
    loop {
        match node.read(off, &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                off += n as u64;
                if out.len() > 64 * 1024 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    out
}

fn read_path(path: &str) -> Vec<u8> {
    match vfs::lookup_path(path) {
        Ok(node) => read_all(&node),
        Err(_) => Vec::new(),
    }
}

fn names(node: &Arc<dyn VfsNode>) -> Vec<String> {
    node.readdir()
        .map(|children| {
            children
                .iter()
                .map(|c| String::from(c.name()))
                .collect::<Vec<String>>()
        })
        .unwrap_or_default()
}

/// The `MemTotal:`-style value of a meminfo line, in kB.
fn meminfo_value(text: &str, key: &str) -> Option<u64> {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            let rest = rest.trim_start_matches(' ');
            return rest.strip_suffix(" kB").and_then(|n| n.parse().ok());
        }
    }
    None
}

/// The 10 numeric columns of a `/proc/stat` `cpu`/`cpu0` line.
fn stat_columns(line: &str) -> Vec<u64> {
    line.split_whitespace()
        .skip(1)
        .map(|f| f.parse::<u64>().unwrap_or(u64::MAX))
        .collect()
}

pub fn tree_and_contents() {
    // ── /proc: a directory with exactly the implemented children ─────────
    let proc_dir = match vfs::lookup_path("/proc") {
        Ok(n) => n,
        Err(e) => {
            assert_kernel!(false, "procfs: lookup_path(/proc) failed");
            let _ = e;
            return;
        }
    };
    assert_kernel!(proc_dir.is_directory(), "procfs: /proc is a directory");
    assert_eq_kernel!(
        names(&proc_dir),
        alloc::vec![
            String::from("self"),
            String::from("sys"),
            String::from("cpuinfo"),
            String::from("meminfo"),
            String::from("uptime"),
            String::from("stat"),
            String::from("version"),
            String::from("filesystems"),
            String::from("loadavg"),
            String::from("mounts"),
            String::from("partitions"),
            String::from("net"),
        ],
        "procfs: /proc readdir order"
    );
    // The `MountNode` wrapper does not forward `fs_ino`, so `/proc` itself
    // status quo (docs/procfs.md §2.3). What must hold is that the files below
    let mut seen_inos: Vec<u64> = Vec::new();
    for name in [
        "cpuinfo",
        "meminfo",
        "uptime",
        "stat",
        "version",
        "filesystems",
        "loadavg",
        "mounts",
        "net",
    ] {
        let node = match proc_dir.lookup(name) {
            Ok(n) => n,
            Err(_) => {
                assert_kernel!(false, "procfs: child lookup failed");
                return;
            }
        };
        assert_kernel!(node.fs_ino() != 0, "procfs: child has a real inode");
        assert_kernel!(
            !seen_inos.contains(&node.fs_ino()),
            "procfs: child inodes are distinct"
        );
        seen_inos.push(node.fs_ino());
    }
    assert_eq_kernel!(
        seen_inos[1],
        crate::vfs::procfs_format::proc_file("meminfo")
            .map(|e| e.ino)
            .unwrap_or(0),
        "procfs: /proc/meminfo reports its table inode"
    );

    // ── /proc/net/dev: шапки дословно + живая строка eth0 ───────────────
    // Контракт docs/procfs.md §15: две Linux-шапки и по строке на
    let net_node = match vfs::lookup_path("/proc/net") {
        Ok(n) => n,
        Err(_) => {
            assert_kernel!(false, "procfs: lookup_path(/proc/net) failed");
            return;
        }
    };
    assert_kernel!(net_node.is_directory(), "procfs: /proc/net is a directory");
    assert_eq_kernel!(
        names(&net_node),
        alloc::vec![String::from("dev")],
        "procfs: /proc/net children"
    );
    assert_kernel!(
        net_node.lookup("nope").is_err(),
        "procfs: unknown /proc/net child is ENOENT"
    );
    let net_dev = read_path("/proc/net/dev");
    let net_dev_text = core::str::from_utf8(&net_dev).unwrap_or("");
    assert_kernel!(
        net_dev_text.starts_with(
            "Inter-|   Receive                                                |  Transmit\n"
        ),
        "procfs: /proc/net/dev first header is the Linux text"
    );
    let mut net_lines = net_dev_text.lines();
    let _header1 = net_lines.next();
    assert_eq_kernel!(
            net_lines.next(),
            Some(
                " face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed"
            ),
            "procfs: /proc/net/dev second header is the Linux text"
        );
    match crate::net::iface_stats() {
        Some(stats) => {
            let row = net_lines.next().unwrap_or("");
            // Имя печатается шириной 6, как `%6s` в Linux; префикс строим
            let prefix = alloc::format!("{:>6}:", stats.name);
            let rest = row.strip_prefix(prefix.as_str()).unwrap_or("");
            assert_kernel!(
                !rest.is_empty(),
                "procfs: /proc/net/dev has an eth0 row when the channel exists"
            );
            let fields: Vec<u64> = rest
                .split_whitespace()
                .filter_map(|f| f.parse::<u64>().ok())
                .collect();
            assert_eq_kernel!(
                fields.len(),
                16,
                "procfs: /proc/net/dev row has 16 numeric fields"
            );
            assert_kernel!(
                net_lines.next().is_none(),
                "procfs: exactly one interface row (single channel)"
            );
            // Имя интерфейса — то же, что отдаёт net, а не литерал procfs.
            assert_eq_kernel!(
                stats.name,
                crate::net::iface_name().unwrap_or(""),
                "procfs: /proc/net/dev and iface_name agree"
            );
            crate::kprintln!("NETDATA iface={} row={}", stats.name, row);
        }
        None => {
            assert_kernel!(
                net_lines.next().is_none(),
                "procfs: /proc/net/dev has no rows without a channel"
            );
            crate::skip_kernel!(
                "netdata",
                "/proc/net/dev: no network channel in this boot (headers only)"
            );
        }
    }

    // ── /proc/cpuinfo ────────────────────────────────────────────────────
    let cpuinfo = read_path("/proc/cpuinfo");
    assert_kernel!(!cpuinfo.is_empty(), "procfs: /proc/cpuinfo is not empty");
    let cpuinfo_text = core::str::from_utf8(&cpuinfo).unwrap_or("");
    assert_kernel!(
        cpuinfo_text.starts_with("processor\t: 0\n"),
        "procfs: cpuinfo starts with the processor line libuv parses"
    );
    assert_kernel!(
        cpuinfo_text.contains("vendor_id\t: ") && cpuinfo_text.contains("model name\t: "),
        "procfs: cpuinfo carries vendor_id and model name"
    );
    assert_kernel!(
        cpuinfo_text.ends_with("\n\n"),
        "procfs: cpuinfo ends with a blank line"
    );

    // ── /proc/meminfo ────────────────────────────────────────────────────
    let meminfo = read_path("/proc/meminfo");
    let meminfo_text = core::str::from_utf8(&meminfo).unwrap_or("");
    let total_kb = meminfo_value(meminfo_text, "MemTotal:").unwrap_or(0);
    let free_kb = meminfo_value(meminfo_text, "MemFree:").unwrap_or(0);
    assert_kernel!(total_kb > 0, "procfs: MemTotal is non-zero");
    assert_kernel!(free_kb <= total_kb, "procfs: MemFree <= MemTotal");
    let pmm_total_kb = crate::memory::pmm::total_frames() as u64 * 4096 / 1024;
    let pmm_free_kb = crate::memory::pmm::free_frames() as u64 * 4096 / 1024;
    assert_eq_kernel!(
        total_kb,
        pmm_total_kb,
        "procfs: MemTotal agrees with the PMM frame count"
    );
    assert_eq_kernel!(
        free_kb,
        pmm_free_kb,
        "procfs: MemFree agrees with the PMM free count"
    );
    assert_eq_kernel!(
        meminfo_value(meminfo_text, "MemAvailable:"),
        Some(free_kb),
        "procfs: MemAvailable mirrors MemFree"
    );
    assert_kernel!(
        meminfo.len() <= 4096,
        "procfs: meminfo fits libuv's 4096-byte read buffer"
    );
    assert_kernel!(
        meminfo_value(meminfo_text, "MemTotal:").is_some() && meminfo_text.contains(" kB\n"),
        "procfs: meminfo uses the ' kB' unit"
    );

    // ── /proc/uptime ─────────────────────────────────────────────────────
    let uptime = read_path("/proc/uptime");
    let uptime_text = core::str::from_utf8(&uptime).unwrap_or("");
    let mut fields = uptime_text.trim_end_matches('\n').split(' ');
    let secs_field = fields.next().unwrap_or("");
    let idle_field = fields.next().unwrap_or("");
    let secs = secs_field
        .split_once('.')
        .and_then(|(s, c)| (c.len() == 2).then(|| s.parse::<u64>().ok()).flatten())
        .unwrap_or(u64::MAX);
    let now_secs = crate::task::scheduler::ticks() / crate::arch::x86_64::apic::TICK_HZ;
    assert_kernel!(
        secs != u64::MAX && secs + 1 >= now_secs && secs <= now_secs + 1,
        "procfs: /proc/uptime seconds track the tick clock"
    );
    assert_eq_kernel!(idle_field, "0.00", "procfs: idle field is 0.00");

    // ── /proc/version, /proc/filesystems, /proc/loadavg (slice 3) ────────
    let version = read_path("/proc/version");
    let version_text = core::str::from_utf8(&version).unwrap_or("");
    assert_kernel!(
        version_text.starts_with("pagh "),
        "procfs: /proc/version starts with the kernel name"
    );
    assert_kernel!(
        version_text.contains(env!("CARGO_PKG_VERSION")),
        "procfs: /proc/version carries the real crate version"
    );
    assert_kernel!(
        version_text.ends_with(" (x86_64) #1 SMP\n"),
        "procfs: /proc/version has the documented machine/build tail"
    );
    assert_eq_kernel!(
        version_text.lines().count(),
        1,
        "procfs: /proc/version is one line"
    );

    // The storage stage adds the three read-only foreign filesystems.
    let filesystems = read_path("/proc/filesystems");
    let filesystems_text = core::str::from_utf8(&filesystems).unwrap_or("");
    assert_eq_kernel!(
        filesystems_text.lines().count(),
        6,
        "procfs: /proc/filesystems lists all six implemented drivers"
    );
    for row in [
        "nodev\tproc\n",
        "nodev\tramfs\n",
        "\text2\n",
        "\tvfat\n",
        "\tiso9660\n",
        "\texfat\n",
    ] {
        assert_kernel!(
            filesystems_text.contains(row),
            "procfs: /proc/filesystems has the documented row"
        );
    }

    // Three numerically valid averages, then live scheduler counts and the
    let loadavg = read_path("/proc/loadavg");
    let loadavg_text = core::str::from_utf8(&loadavg).unwrap_or("");
    let fields: Vec<&str> = loadavg_text.trim_end_matches('\n').split(' ').collect();
    assert_eq_kernel!(fields.len(), 5, "procfs: /proc/loadavg has five fields");
    for field in &fields[..3] {
        let (whole, frac) = field.split_once('.').unwrap_or(("", ""));
        assert_kernel!(
            !whole.is_empty() && whole.bytes().all(|b| b.is_ascii_digit()),
            "procfs: loadavg integer part"
        );
        assert_kernel!(
            frac.len() == 2 && frac.bytes().all(|b| b.is_ascii_digit()),
            "procfs: loadavg two decimals"
        );
    }
    let pair: Vec<&str> = fields[3].split('/').collect();
    assert_eq_kernel!(pair.len(), 2, "procfs: loadavg runnable/total shape");
    let runnable = pair[0].parse::<u64>().unwrap_or(0);
    let total = pair[1].parse::<u64>().unwrap_or(0);
    assert_kernel!(
        runnable >= 1,
        "procfs: the running task is counted as runnable"
    );
    assert_kernel!(
        total >= runnable,
        "procfs: runnable/total is a live scheduler count"
    );
    let last_pid = fields[4].parse::<u64>().unwrap_or(0);
    assert_kernel!(last_pid > 0, "procfs: last_pid is a real allocated pid");
    assert_kernel!(
        last_pid >= crate::task::scheduler::current_pid(),
        "procfs: last_pid is at least the running pid"
    );

    // ── /proc/sys: the read-only sysctl stubs ────────────────────────────
    let sys_dir = match vfs::lookup_path("/proc/sys") {
        Ok(n) => n,
        Err(_) => {
            assert_kernel!(false, "procfs: /proc/sys must exist");
            return;
        }
    };
    assert_kernel!(sys_dir.is_directory(), "procfs: /proc/sys is a directory");
    assert_eq_kernel!(
        names(&sys_dir),
        alloc::vec![String::from("kernel")],
        "procfs: /proc/sys readdir"
    );
    let kernel_dir = match sys_dir.lookup("kernel") {
        Ok(n) => n,
        Err(_) => {
            assert_kernel!(false, "procfs: /proc/sys/kernel must exist");
            return;
        }
    };
    assert_kernel!(
        kernel_dir.is_directory(),
        "procfs: /proc/sys/kernel is a directory"
    );
    assert_eq_kernel!(
        names(&kernel_dir),
        alloc::vec![
            String::from("ostype"),
            String::from("osrelease"),
            String::from("hostname"),
        ],
        "procfs: /proc/sys/kernel readdir"
    );
    assert_eq_kernel!(
        read_path("/proc/sys/kernel/ostype"),
        b"Pagh\n".to_vec(),
        "procfs: /proc/sys/kernel/ostype is the kernel name"
    );
    let mut want_release = Vec::from(env!("CARGO_PKG_VERSION").as_bytes());
    want_release.push(b'\n');
    assert_eq_kernel!(
        read_path("/proc/sys/kernel/osrelease"),
        want_release,
        "procfs: /proc/sys/kernel/osrelease is the real version"
    );
    assert_eq_kernel!(
        read_path("/proc/sys/kernel/hostname"),
        b"pagh\n".to_vec(),
        "procfs: /proc/sys/kernel/hostname mirrors uname's nodename"
    );

    // ── /proc/stat: real tick accounting, Linux shape, no catch-all ──────
    // renderer must format counters, never derive time from the wall clock.
    let stat_node = match vfs::lookup_path("/proc/stat") {
        Ok(n) => n,
        Err(_) => {
            assert_kernel!(false, "procfs: /proc/stat must exist (not ENOENT)");
            return;
        }
    };
    assert_kernel!(
        !stat_node.is_directory(),
        "procfs: /proc/stat is a regular file"
    );

    let stat1 = read_path("/proc/stat");
    let stat1_text = core::str::from_utf8(&stat1).unwrap_or("");
    let mut stat1_lines = stat1_text.lines();
    let cpu1_line = stat1_lines.next().unwrap_or("");
    assert_kernel!(
        cpu1_line.starts_with("cpu  "),
        "procfs: /proc/stat first line starts 'cpu  ' (Linux aggregate gap)"
    );
    let cpu1 = stat_columns(cpu1_line);
    assert_eq_kernel!(cpu1.len(), 10, "procfs: /proc/stat has 10 cpu columns");
    let cpu0_line = stat1_lines.next().unwrap_or("");
    assert_kernel!(
        cpu0_line.starts_with("cpu0 "),
        "procfs: /proc/stat carries the single-CPU cpu0 line"
    );
    assert_eq_kernel!(
        stat_columns(cpu0_line),
        cpu1,
        "procfs: the one CPU's line equals the aggregate"
    );
    for (field, name) in [
        (1, "nice"),
        (4, "iowait"),
        (5, "irq"),
        (6, "softirq"),
        (7, "steal"),
        (8, "guest"),
        (9, "guest_nice"),
    ] {
        assert_eq_kernel!(
            cpu1[field],
            0,
            "procfs: /proc/stat has no fabricated accounting: a zero field must stay 0"
        );
        let _ = name;
    }
    let tail: Vec<&str> = stat1_lines.collect();
    assert_eq_kernel!(tail.len(), 5, "procfs: /proc/stat tail line count");
    for (line, key) in tail.iter().zip([
        "ctxt",
        "btime",
        "processes",
        "procs_running",
        "procs_blocked",
    ]) {
        let mut it = line.split_whitespace();
        assert_eq_kernel!(
            it.next(),
            Some(key),
            "procfs: /proc/stat line order is Linux's"
        );
        assert_kernel!(
            it.next().and_then(|v| v.parse::<u64>().ok()).is_some(),
            "procfs: /proc/stat numeric value parses"
        );
        assert_kernel!(it.next().is_none(), "procfs: one value per /proc/stat line");
    }
    let sum1 = cpu1[0] + cpu1[2] + cpu1[3];

    crate::task::scheduler::sleep_ticks(crate::arch::x86_64::apic::TICK_HZ);

    let stat2 = read_path("/proc/stat");
    let stat2_text = core::str::from_utf8(&stat2).unwrap_or("");
    let cpu2_line = stat2_text.lines().next().unwrap_or("");
    let cpu2 = stat_columns(cpu2_line);
    assert_eq_kernel!(cpu2.len(), 10, "procfs: second read keeps 10 columns");
    let sum2 = cpu2[0] + cpu2[2] + cpu2[3];
    assert_kernel!(
        cpu2[0] >= cpu1[0] && cpu2[2] >= cpu1[2] && cpu2[3] >= cpu1[3],
        "procfs: /proc/stat buckets never decrease"
    );
    assert_kernel!(
        sum2 > sum1,
        "procfs: user+system+idle strictly advances with ticks"
    );
    let delta = sum2 - sum1;
    assert_kernel!(
        delta >= crate::arch::x86_64::apic::TICK_HZ / 2,
        "procfs: one second of sleep charges roughly TICK_HZ ticks"
    );
    assert_kernel!(
        delta <= 2 * crate::arch::x86_64::apic::TICK_HZ,
        "procfs: tick accounting does not run ahead of the clock"
    );

    // ── snapshot/size consistency and EOF behaviour ──────────────────────
    let meminfo_node = match vfs::lookup_path("/proc/meminfo") {
        Ok(n) => n,
        Err(_) => {
            assert_kernel!(false, "procfs: /proc/meminfo lookup failed");
            return;
        }
    };
    let size = meminfo_node.size();
    assert_kernel!(size > 0, "procfs: size() is the rendered length, not 0");
    let mut big = alloc::vec![0u8; 8192];
    let n = meminfo_node.read(0, &mut big).unwrap_or(0) as u64;
    assert_kernel!(
        n == size,
        "procfs: one large read returns the whole file (size-driven EOF)"
    );
    assert_eq_kernel!(
        meminfo_node.read(size, &mut big).unwrap_or(999),
        0,
        "procfs: read at EOF returns 0"
    );
    assert_eq_kernel!(
        meminfo_node.read(size + 1, &mut big).unwrap_or(999),
        0,
        "procfs: read past EOF returns 0"
    );

    // ── the ENOENT matrix: no wildcard, no invented files ────────────────
    // table and unknown sysctl names must still be ENOENT (no catch-all).
    for path in [
        "/proc/1",
        "/proc/1234",
        "/proc/self/fd",
        "/proc/self/stat",
        "/proc/devices",
        "/proc/version/child",
        "/proc/stat/child",
        "/proc/cpuinfo/child",
        "/proc/sys/kernel/nonexistent",
        "/proc/sys/kernel/ostype/child",
        "/proc/sys/nonexistent",
        "/proc/nonexistent",
    ] {
        assert_kernel!(
            matches!(vfs::lookup_path(path), Err(VfsError::NotFound)),
            "procfs: an unknown /proc path is ENOENT, never a catch-all"
        );
    }

    // ── /proc/mounts exposes the real VFS table ──────────────────────────
    match vfs::lookup_path("/proc/mounts") {
        Ok(node) => {
            let mut buf = alloc::vec![0u8; 512];
            let n = node.read(0, &mut buf).unwrap_or(0) as u64;
            let text = core::str::from_utf8(&buf[..n as usize]).unwrap_or("");
            assert_kernel!(
                text.contains("/mnt /mnt ext2 rw 0 0"),
                "procfs: /proc/mounts lists the ext2 mount"
            );
            assert_kernel!(
                text.contains("/proc /proc proc ro 0 0"),
                "procfs: /proc/mounts lists procfs as read-only"
            );
            assert_kernel!(
                text.contains("/ / rootfs rw 0 0"),
                "procfs: /proc/mounts lists rootfs"
            );
        }
        Err(_) => assert_kernel!(false, "procfs: /proc/mounts lookup failed"),
    }

    // ── /proc/self is invisible to a task without CompatState ────────────
    assert_kernel!(
        matches!(vfs::lookup_path("/proc/self"), Err(VfsError::NotFound)),
        "procfs: /proc/self is ENOENT without CompatState"
    );
}

/// A synthetic compat state for the fdinfo/limits checks. The pid is above
fn synth(pid: u64) -> CompatState {
    CompatState::new(
        FdTable::with_standard_streams(),
        Arc::new(Spinlock::new(VmRegionSet::new(0, 0))),
        pid,
    )
}

fn text_of(path: &str) -> String {
    let bytes = read_path(path);
    String::from_utf8_lossy(&bytes).into_owned()
}

fn line<'a>(text: &'a str, key: &str) -> &'a str {
    text.lines()
        .find(|l| l.starts_with(key))
        .unwrap_or_else(|| panic!("missing limits row {key}"))
}

/// `/proc/<pid>/fdinfo/<n>` and `/proc/<pid>/limits` over a REAL synthetic
pub fn fdinfo_and_limits() {
    const FAKE: u64 = 0x7F00_0111;
    let me = scheduler::current_pid();
    // Save/restore rather than assuming the shell task has no compat state.
    let saved = compat::remove_compat(me);
    compat::install_compat(me, synth(me));
    compat::install_compat(FAKE, synth(FAKE));

    let meminfo = match vfs::lookup_path("/proc/meminfo") {
        Ok(n) => n,
        Err(_) => {
            assert_kernel!(false, "procfs fdinfo: /proc/meminfo lookup failed");
            return;
        }
    };
    let meminfo_ino = meminfo.fs_ino();

    let file_fd = compat::with_pid_compat(FAKE, |cs| {
        let fd = cs
            .fds
            .lock()
            .alloc_with_flags(
                OpenObject::File {
                    node: Arc::clone(&meminfo),
                    path: String::from("/proc/meminfo"),
                    offset: 123,
                },
                O_RDONLY,
            )
            .ok()?;
        cs.fds.lock().set_cloexec(fd, true);
        Some(fd)
    })
    .flatten()
    .unwrap_or(0);

    // ── fdinfo directory: numeric entries over the live fd table ────────
    let dir = match vfs::lookup_path(&alloc::format!("/proc/{FAKE}/fdinfo")) {
        Ok(n) => n,
        Err(_) => {
            assert_kernel!(false, "procfs fdinfo: directory lookup failed");
            return;
        }
    };
    assert_kernel!(dir.is_directory(), "procfs fdinfo: fdinfo is a directory");
    let listed = names(&dir);
    for fd in [0u32, 1, 2, file_fd] {
        assert_kernel!(
            listed.contains(&alloc::format!("{fd}")),
            "procfs fdinfo: readdir lists an open fd"
        );
    }

    let file_path = alloc::format!("/proc/{FAKE}/fdinfo/{file_fd}");
    let text = text_of(&file_path);
    assert_eq_kernel!(
        line(&text, "pos:"),
        "pos:	123",
        "procfs fdinfo: pos is the real file offset"
    );
    // O_RDONLY (0) plus FD_CLOEXEC (0o2000000), in Linux's 0%o form.
    assert_eq_kernel!(
        line(&text, "flags:"),
        &alloc::format!("flags:	0{:o}", O_CLOEXEC),
        "procfs fdinfo: flags is the real open flags plus FD_CLOEXEC"
    );
    let want_proc_mnt = {
        let mounts = vfs::mount_snapshot();
        mounts
            .iter()
            .position(|m| m.point == "/proc")
            .map(|i| i as u64 + 1)
            .unwrap_or(u64::MAX)
    };
    assert_eq_kernel!(
        line(&text, "mnt_id:"),
        &alloc::format!("mnt_id:	{want_proc_mnt}"),
        "procfs fdinfo: mnt_id matches the live mount table"
    );
    assert_eq_kernel!(
        line(&text, "ino:"),
        &alloc::format!("ino:	{meminfo_ino}"),
        "procfs fdinfo: ino is the backing VFS inode"
    );

    // Creation-only flags (`O_CREAT`, `O_TRUNC`) are not part of Linux's
    // `f_flags`; fdinfo must show only the flags the descriptor keeps.
    let created_fd = compat::with_pid_compat(FAKE, |cs| {
        cs.fds
            .lock()
            .alloc_with_flags(
                OpenObject::File {
                    node: Arc::clone(&meminfo),
                    path: String::from("/proc/meminfo"),
                    offset: 0,
                },
                O_RDONLY | 0o100 | 0o1000, // O_CREAT | O_TRUNC
            )
            .ok()
    })
    .flatten()
    .unwrap_or(0);
    let created = text_of(&alloc::format!("/proc/{FAKE}/fdinfo/{created_fd}"));
    assert_eq_kernel!(
        line(&created, "flags:"),
        "flags:\t00",
        "procfs fdinfo: O_CREAT/O_TRUNC are cleared from f_flags"
    );
    compat::with_pid_compat(FAKE, |cs| cs.fds.lock().close(created_fd));

    // Stdio has no VFS mount/inode; 0 is the documented sentinel, never a
    let stdio = text_of(&alloc::format!("/proc/{FAKE}/fdinfo/0"));
    assert_eq_kernel!(
        line(&stdio, "mnt_id:"),
        "mnt_id:	0",
        "procfs fdinfo: stdio reports no mount"
    );
    assert_eq_kernel!(
        line(&stdio, "ino:"),
        "ino:	0",
        "procfs fdinfo: stdio reports no inode"
    );

    // ── dynamic lookup: closed fd and dead pid are ENOENT ───────────────
    compat::with_pid_compat(FAKE, |cs| cs.fds.lock().close(file_fd));
    assert_kernel!(
        matches!(vfs::lookup_path(&file_path), Err(VfsError::NotFound)),
        "procfs fdinfo: a closed fd is ENOENT"
    );
    compat::remove_compat(FAKE);
    assert_kernel!(
        matches!(
            vfs::lookup_path(&alloc::format!("/proc/{FAKE}/fdinfo/0")),
            Err(VfsError::NotFound)
        ),
        "procfs fdinfo: a dead pid is ENOENT"
    );

    // ── limits: target overrides + kernel defaults + unlimited ──────────
    compat::install_compat(FAKE, synth(FAKE));
    compat::with_pid_compat(FAKE, |cs| {
        cs.rlimits.insert(7, (123, 456)); // RLIMIT_NOFILE
        cs.rlimits.insert(3, (7 * 1024 * 1024, u64::MAX)); // RLIMIT_STACK
    });
    let limits = text_of(&alloc::format!("/proc/{FAKE}/limits"));
    assert_kernel!(
        limits.starts_with(
            "Limit                     Soft Limit           Hard Limit           Units     \n"
        ),
        "procfs limits: Linux header is byte-exact"
    );
    assert_eq_kernel!(
        limits.lines().count(),
        17,
        "procfs limits: header plus 16 rlimit rows"
    );
    // Linux columns: name 0..25, soft 26..46, hard 47..67, unit 68..78.
    let nofile = line(&limits, "Max open files");
    assert_eq_kernel!(
        &nofile[26..46],
        "123                 ",
        "procfs limits: per-process soft limit is rendered"
    );
    assert_eq_kernel!(
        &nofile[47..67],
        "456                 ",
        "procfs limits: per-process hard limit is rendered"
    );
    let stack = line(&limits, "Max stack size");
    assert_eq_kernel!(
        stack[26..46].trim_end(),
        "7340032",
        "procfs limits: real soft stack value"
    );
    assert_eq_kernel!(
        stack[47..67].trim_end(),
        "unlimited",
        "procfs limits: real unlimited hard stack"
    );
    let cpu = line(&limits, "Max cpu time");
    assert_eq_kernel!(
        cpu[26..46].trim_end(),
        "unlimited",
        "procfs limits: unmodelled soft limit is unlimited"
    );
    assert_eq_kernel!(
        cpu[47..67].trim_end(),
        "unlimited",
        "procfs limits: unmodelled hard limit is unlimited"
    );

    // ── /proc/self/fdinfo + /proc/self/limits ───────────────────────────
    let self_info = text_of("/proc/self/fdinfo/0");
    assert_kernel!(
        self_info.starts_with("pos:\t0\n"),
        "procfs fdinfo: /proc/self/fdinfo resolves the calling process"
    );
    let self_limits = text_of("/proc/self/limits");
    assert_eq_kernel!(
        self_limits.lines().count(),
        17,
        "procfs limits: /proc/self/limits has the same 17 lines"
    );

    // Restore the pre-test registry state.
    compat::remove_compat(FAKE);
    compat::remove_compat(me);
    if let Some(previous) = saved {
        compat::install_compat(me, previous);
    }
}

/// A synthetic task of thread group `tgid`: the same shape `synth` builds,
fn thread_state(pid: u64, tgid: u64, ppid: u64) -> CompatState {
    let mut st = synth(pid);
    st.tid = pid;
    st.tgid = tgid;
    st.pgid = tgid;
    st.ppid = ppid;
    st.exe_path = String::from("/mnt/tasktest");
    st.cmdline = Vec::from(&b"tasktest\0--flag\0"[..]);
    st
}

/// `/proc/<pid>/maps` file identity (slice 7, `docs/procfs.md` §14).
pub fn maps_file_identity() {
    const FAKE: u64 = 0x7F00_4001;
    /// The image inode the launch path would have captured (`path_ino`).
    const IMAGE_INO: u64 = 0x00AB_CDEF;
    /// The backing file of the file-backed mmap.
    const MMAP_INO: u64 = 0x0001_2345;
    /// Page-aligned offset of that mapping inside the file.
    const MMAP_OFF: u64 = 0x2000;

    let me = scheduler::current_pid();
    let saved = compat::remove_compat(me);
    compat::install_compat(FAKE, synth(FAKE));

    // The synthetic process image: one PT_R|W|X segment at 4 MiB.
    compat::with_pid_compat(FAKE, |cs| {
        cs.exe_path = String::from("/mnt/lxselftest");
        let mut vm = cs.vm.lock();
        vm.insert_region(MmapRegion {
            base: 0x400000,
            pages: 1,
            writable: true,
            nx: false,
            prot: 7,
            anon: false,
            backing: Some(MmapBacking {
                shared: None,
                image: Some(crate::arch::x86_64::linux::mem::ImageSource {
                    bytes: Arc::new(Vec::<u8>::new()),
                    vaddr: 0x400000,
                    offset: 0,
                    len: 0,
                }),
                path: cs.exe_path.clone(),
                ino: IMAGE_INO,
                file_offset: 0,
            }),
        });
        vm.insert_region(MmapRegion {
            base: 0x2000_0000,
            pages: 1,
            writable: false,
            nx: true,
            prot: crate::arch::x86_64::linux::mem::PROT_READ,
            anon: false,
            backing: Some(MmapBacking {
                shared: None,
                image: None,
                path: String::from("/mnt/lxselftest.data"),
                ino: MMAP_INO,
                file_offset: MMAP_OFF,
            }),
        });
        vm.insert_region(MmapRegion {
            base: 0x3000_0000,
            pages: 1,
            writable: true,
            nx: true,
            prot: crate::arch::x86_64::linux::mem::PROT_READ
                | crate::arch::x86_64::linux::mem::PROT_WRITE,
            anon: true,
            backing: None,
        });
    });

    let maps = text_of(&alloc::format!("/proc/{FAKE}/maps"));

    // Image segment: real `08:00 <ino>` + pathname, no invented zeros.
    let image_line = alloc::format!(
        "00400000-00401000 rwxp 00000000 08:00 {} /mnt/lxselftest",
        IMAGE_INO
    );
    assert_kernel!(
        maps.contains(&image_line),
        "procfs maps: image segment carries the real dev/inode/path"
    );

    // File-backed mmap: real identity AND the captured file offset.
    let mmap_line = alloc::format!(
        "20000000-20001000 r--p {:08x} 08:00 {} /mnt/lxselftest.data",
        MMAP_OFF,
        MMAP_INO
    );
    assert_kernel!(
        maps.contains(&mmap_line),
        "procfs maps: file-backed mmap carries dev/inode/offset/path"
    );

    // Anonymous mmap: honest `00:00 0`, no pathname, no trailing space.
    assert_kernel!(
        maps.contains("30000000-30001000 rw-p 00000000 00:00 0\n"),
        "procfs maps: anonymous mmap keeps the 00:00 0 sentinel"
    );
    // Stack is always printed; it has no backing file.
    let stack_ok = maps.lines().any(|l| {
        l.contains(" [stack]")
            && l.contains(" 00:00 0 ")
            && !l.contains(" 08:00 ")
            && l.ends_with("[stack]")
    });
    assert_kernel!(
        stack_ok,
        "procfs maps: [stack] has no invented file identity"
    );
    // Every emitted line has the Linux field shape.
    let mut lines = 0;
    let mut malformed = 0;
    for line in maps.lines() {
        lines += 1;
        let mut it = line.splitn(6, ' ');
        let range = it.next().unwrap_or("");
        let perms = it.next().unwrap_or("");
        let off = it.next().unwrap_or("");
        let dev = it.next().unwrap_or("");
        let ino = it.next().unwrap_or("");
        let ok = range.split_once('-').is_some()
            && perms.len() == 4
            && off.len() == 8
            && dev.split_once(':').is_some()
            && ino.parse::<u64>().is_ok();
        if !ok {
            malformed += 1;
        }
    }
    assert_kernel!(lines >= 3, "procfs maps: the map is not empty");
    assert_eq_kernel!(malformed, 0, "procfs maps: every line is well formed");

    // Restore the registry.
    compat::remove_compat(FAKE);
    if let Some(previous) = saved {
        compat::install_compat(me, previous);
    }
}

/// `/proc/<pid>/task` and `/proc/self/task` (slice 6, `docs/procfs.md`
/// non-destructive (AGENTS.md invariant 8).
pub fn task_tree() {
    // Above any pid the allocator hands out during the suite; all four are
    const LEADER: u64 = 0x7F00_2001;
    const THREAD1: u64 = 0x7F00_2002;
    const THREAD2: u64 = 0x7F00_2003;
    const OTHER: u64 = 0x7F00_3001;
    const DEAD: u64 = 0x7F00_3FFF;
    let me = scheduler::current_pid();

    // ── the task directory is part of the pid directory ─────────────────
    let saved = compat::remove_compat(me);
    compat::install_compat(LEADER, thread_state(LEADER, LEADER, 1));
    compat::install_compat(THREAD1, thread_state(THREAD1, LEADER, LEADER));
    compat::install_compat(THREAD2, thread_state(THREAD2, LEADER, LEADER));
    compat::install_compat(OTHER, thread_state(OTHER, OTHER, 1));
    // Per-thread state, not group state: THREAD1 has a pending signal that
    compat::with_pid_compat(THREAD1, |cs| cs.sig_pending = 0b1);

    let pid_dir = match vfs::lookup_path(&alloc::format!("/proc/{LEADER}")) {
        Ok(n) => n,
        Err(_) => {
            assert_kernel!(false, "procfs task: /proc/<pid> lookup failed");
            return;
        }
    };
    let pid_children = names(&pid_dir);
    assert_eq_kernel!(
        pid_children.last().map(String::as_str),
        Some("task"),
        "procfs task: `task` is the last entry of /proc/<pid>"
    );

    // ── /proc/<pid>/task lists exactly the live threads of the group ────
    let task_path = alloc::format!("/proc/{LEADER}/task");
    let task_dir = match vfs::lookup_path(&task_path) {
        Ok(n) => n,
        Err(_) => {
            assert_kernel!(false, "procfs task: /proc/<pid>/task lookup failed");
            return;
        }
    };
    assert_kernel!(task_dir.is_directory(), "procfs task: task is a directory");
    assert_eq_kernel!(
        task_dir.fs_ino(),
        crate::vfs::procfs_format::pid_task_dir_ino(LEADER),
        "procfs task: the task directory reports its table inode"
    );
    assert_eq_kernel!(
        names(&task_dir),
        alloc::vec![
            alloc::format!("{LEADER}"),
            alloc::format!("{THREAD1}"),
            alloc::format!("{THREAD2}"),
        ],
        "procfs task: readdir lists the live threads, ascending"
    );

    // ── task/<tid> IS the pid directory (one task, one inode) ───────────
    for tid in [LEADER, THREAD1, THREAD2] {
        let thread_path = alloc::format!("/proc/{LEADER}/task/{tid}");
        let thread = match vfs::lookup_path(&thread_path) {
            Ok(n) => n,
            Err(_) => {
                assert_kernel!(false, "procfs task: task/<tid> lookup failed");
                continue;
            }
        };
        let own = match vfs::lookup_path(&alloc::format!("/proc/{tid}")) {
            Ok(n) => n,
            Err(_) => {
                assert_kernel!(false, "procfs task: /proc/<tid> lookup failed");
                continue;
            }
        };
        assert_eq_kernel!(
            thread.fs_ino(),
            crate::vfs::procfs_format::pid_dir_ino(tid),
            "procfs task: task/<tid> has the pid-directory inode"
        );
        assert_eq_kernel!(
            thread.fs_ino(),
            own.fs_ino(),
            "procfs task: task/<tid> and /proc/<tid> are the same object"
        );
    }

    // ── task/<tid>/stat is the per-TASK stat line ───────────────────────
    let stat = text_of(&alloc::format!("/proc/{LEADER}/task/{THREAD1}/stat"));
    let open = stat.find('(').unwrap_or(0);
    assert_eq_kernel!(
        stat[..open].trim_end(),
        alloc::format!("{THREAD1}"),
        "procfs task: task/<tid>/stat reports the THREAD pid"
    );
    assert_kernel!(
        stat.contains("(tasktest)"),
        "procfs task: task/<tid>/stat carries the inherited comm"
    );
    let close = stat.rfind(')').unwrap_or(stat.len());
    let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    // Fields 3..52 => 50 tokens after the comm; thread count is field 20,
    assert_eq_kernel!(
        fields.len(),
        50,
        "procfs task: task/<tid>/stat has the Linux 52-field width"
    );
    assert_eq_kernel!(
        fields.get(17).copied(),
        Some("3"),
        "procfs task: task/<tid>/stat field 20 is the group thread count"
    );
    assert_eq_kernel!(
        fields.get(1).copied(),
        Some(alloc::format!("{LEADER}").as_str()),
        "procfs task: task/<tid>/stat ppid is the recorded parent task"
    );

    // ── task/<tid>/status is the per-THREAD status ──────────────────────
    let status = text_of(&alloc::format!("/proc/{LEADER}/task/{THREAD1}/status"));
    assert_kernel!(
        status.contains(&alloc::format!("Tgid:\t{LEADER}\n")),
        "procfs task: task/<tid>/status reports the target's Tgid"
    );
    assert_kernel!(
        status.contains(&alloc::format!("Pid:\t{THREAD1}\n")),
        "procfs task: task/<tid>/status reports the THREAD pid"
    );
    assert_kernel!(
        status.contains("Threads:\t3\n"),
        "procfs task: task/<tid>/status reports the group thread count"
    );
    assert_kernel!(
        status.contains("SigPnd:\t0000000000000001\n"),
        "procfs task: task/<tid>/status reports the target's own pending set"
    );
    let leader_status = text_of(&alloc::format!("/proc/{LEADER}/task/{LEADER}/status"));
    assert_kernel!(
        leader_status.contains("SigPnd:\t0000000000000000\n"),
        "procfs task: a sibling's status is not the querying thread's"
    );

    // ── cmdline is the image argv the thread inherited ──────────────────
    assert_eq_kernel!(
        read_path(&alloc::format!("/proc/{LEADER}/task/{THREAD2}/cmdline")),
        Vec::from(&b"tasktest\0--flag\0"[..]),
        "procfs task: task/<tid>/cmdline is the inherited argv snapshot"
    );

    // ── a non-leader thread's `task` is the whole group ─────────────────
    let thread_task = match vfs::lookup_path(&alloc::format!("/proc/{THREAD1}/task")) {
        Ok(n) => n,
        Err(_) => {
            assert_kernel!(false, "procfs task: non-leader task dir lookup failed");
            return;
        }
    };
    assert_eq_kernel!(
        names(&thread_task),
        names(&task_dir),
        "procfs task: /proc/<tid>/task is the thread's group, not an empty dir"
    );

    // ── ENOENT matrix: no wildcard, no cross-group task ─────────────────
    for path in [
        alloc::format!("/proc/{LEADER}/task/{OTHER}"), // live, other group
        alloc::format!("/proc/{LEADER}/task/{DEAD}"),  // never registered
        alloc::format!("/proc/{LEADER}/task/notanumber"),
        alloc::format!("/proc/{DEAD}/task"), // dead pid: the dir itself
        alloc::format!("/proc/{DEAD}/task/{DEAD}"),
    ] {
        assert_kernel!(
            matches!(vfs::lookup_path(&path), Err(VfsError::NotFound)),
            "procfs task: a non-thread path is ENOENT"
        );
    }

    // ── /proc/self/task is the reader's own thread group ────────────────
    compat::install_compat(me, thread_state(me, LEADER, LEADER));
    let self_task = match vfs::lookup_path("/proc/self/task") {
        Ok(n) => n,
        Err(_) => {
            assert_kernel!(false, "procfs task: /proc/self/task lookup failed");
            return;
        }
    };
    let mut want = alloc::vec![LEADER, THREAD1, THREAD2, me,];
    want.sort_unstable();
    let want_names: Vec<String> = want.iter().map(|p| alloc::format!("{p}")).collect();
    assert_eq_kernel!(
        names(&self_task),
        want_names,
        "procfs task: /proc/self/task lists the reader's thread group"
    );
    let self_thread = text_of(&alloc::format!("/proc/self/task/{THREAD1}/status"));
    assert_kernel!(
        self_thread.contains(&alloc::format!("Tgid:\t{LEADER}\n")),
        "procfs task: /proc/self/task/<tid> resolves a sibling thread"
    );

    // ── a task without CompatState has no `/proc/self/task` (§5.5) ─────
    compat::remove_compat(me);
    assert_kernel!(
        matches!(vfs::lookup_path("/proc/self/task"), Err(VfsError::NotFound)),
        "procfs task: /proc/self/task is ENOENT without CompatState"
    );

    // ── restore the pre-test registry state ─────────────────────────────
    compat::remove_compat(LEADER);
    compat::remove_compat(THREAD1);
    compat::remove_compat(THREAD2);
    compat::remove_compat(OTHER);
    if let Some(previous) = saved {
        compat::install_compat(me, previous);
    }
    assert_kernel!(
        matches!(
            vfs::lookup_path(&alloc::format!("/proc/{LEADER}/task")),
            Err(VfsError::NotFound)
        ),
        "procfs task: a dead process's task directory is ENOENT"
    );
}
