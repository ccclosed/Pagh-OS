// Feature: procfs (issue #11), contract `docs/procfs.md` §4.6/§5.3/§7.2. (The
// p51-p55 numbers from the original plan now belong to other properties: OpenPGP.)
// `/proc/self/maps` is the address-space map read by sanitizers,
// `addr2line`-style symbolizers, Go's `runtime.dumpregs` and debuggers. Those
// consumers parse the fixed fields positionally and binary-search the range list,
// so the line shape, the ordering and the absence of overlap are all contract.
//
// Slice 7 (§14) gives file-backed lines their real `st_dev`/`st_ino` and, for
// `mmap`s, the file offset and pathname: the properties below pin that a real
// identity is rendered verbatim and only anonymous regions keep `00:00 0`.
//
// The same file covers the procfs path/inode table (identity must be stable across
// `readdir`/`stat`) and the chroot predicate that keeps `/proc` reachable
// (`docs/procfs.md` §1.3).

use crate::io::guest_path_keeps_root;
use crate::procfs_format::{
    dev_bytes, format_maps, parse_pid_component, pid_dir_ino, pid_file_ino, proc_pid_file,
    MapsRegion,
    PROC_FILES, PROC_INO_BASE, PROC_PID_FILES, PROC_PID_INO_MASK, PROC_PID_INO_STRIDE,
    PROC_NET_DIR_INO, PROC_NET_FILES, PROC_PID_ORDER, PROC_ROOT_ORDER, PROC_SELF_FILES,
    PROC_SYS_FILES, PROT_EXEC, PROT_READ, PROT_WRITE,
};
use proptest::prelude::*;

/// Parse one maps line the way a symbolizer does: address range, perms, offset,
/// `major:minor`, inode, optional pathname.
fn parse_line(line: &str) -> Option<(u64, u64, String, u64, (u8, u8), u64, Option<&str>)> {
    let mut it = line.splitn(6, ' ');
    let range = it.next()?;
    let perms = it.next()?;
    let offset = it.next()?;
    let dev = it.next()?;
    let ino = it.next()?;
    let path = it.next();

    let (start, end) = range.split_once('-')?;
    if start.len() < 8 || end.len() < 8 {
        return None;
    }
    if start.contains("0x") || end.contains("0x") {
        return None;
    }
    let start = u64::from_str_radix(start, 16).ok()?;
    let end = u64::from_str_radix(end, 16).ok()?;

    if perms.len() != 4
        || !matches!(perms.as_bytes()[0], b'r' | b'-')
        || !matches!(perms.as_bytes()[1], b'w' | b'-')
        || !matches!(perms.as_bytes()[2], b'x' | b'-')
        || perms.as_bytes()[3] != b'p'
    {
        return None;
    }
    if offset.len() != 8 || u64::from_str_radix(offset, 16).is_err() {
        return None;
    }
    let (maj, min) = dev.split_once(':')?;
    if maj.len() != 2 || min.len() != 2 {
        return None;
    }
    let maj = u8::from_str_radix(maj, 16).ok()?;
    let min = u8::from_str_radix(min, 16).ok()?;
    let ino: u64 = ino.parse().ok()?;
    Some((
        start,
        end,
        perms.to_string(),
        // `offset` is hex on the line (Linux), so parse it as hex even though
        // the validator above already proved it is 8 hex digits.
        u64::from_str_radix(offset, 16).ok()?,
        (maj, min),
        ino,
        path,
    ))
}

fn region() -> impl Strategy<Value = MapsRegion<'static>> {
    (
        0u64..(1u64 << 40),
        1u64..(1u64 << 20),
        prop::sample::select(vec![
            0u32,
            PROT_READ,
            PROT_READ | PROT_WRITE,
            PROT_READ | PROT_EXEC,
        ]),
        prop::option::of(prop::sample::select(vec![
            "[heap]",
            "[stack]",
            "/mnt/bin/app",
        ])),
    )
        .prop_map(|(start, len, prot, path)| MapsRegion {
            start,
            end: start + len,
            prot,
            file_offset: 0,
            dev_major: 0,
            dev_minor: 0,
            ino: 0,
            path,
        })
}

proptest! {
    /// Every line is parseable, ranges are ascending and disjoint, and each input
    /// region is covered by the output.
    #[test]
    fn maps_lines_are_sorted_disjoint_and_cover_the_input(regions in prop::collection::vec(region(), 0..8)) {
        let out = format_maps(&regions);
        let text = core::str::from_utf8(&out).unwrap();
        if regions.is_empty() {
            prop_assert!(out.is_empty());
            return Ok(());
        }
        prop_assert!(text.ends_with('\n'));

        let mut prev_end = 0u64;
        for line in text.trim_end_matches('\n').lines() {
            let (start, end, _perms, _off, _dev, _ino, _path) =
                parse_line(line).unwrap_or_else(|| panic!("unparseable maps line {line:?}"));
            prop_assert!(start < end);
            prop_assert!(start >= prev_end, "ranges must not overlap: {:?}", line);
            prev_end = end;
        }

        // Every input address is inside some emitted range.
        let lines: Vec<(u64, u64)> = text
            .trim_end_matches('\n')
            .lines()
            .map(|l| {
                let (s, e, ..) = parse_line(l).unwrap();
                (s, e)
            })
            .collect();
        for r in &regions {
            prop_assert!(
                lines.iter().any(|(s, e)| *s <= r.start && r.end <= *e),
                "region {:x}-{:x} not covered",
                r.start,
                r.end
            );
        }
    }

    /// An anonymous line ends at the inode — no trailing space and no invented
    /// pathname.
    #[test]
    fn anonymous_lines_have_no_trailing_space(regions in prop::collection::vec(region(), 1..4)) {
        let out = format_maps(&regions);
        let text = core::str::from_utf8(&out).unwrap();
        for line in text.trim_end_matches('\n').lines() {
            let (_s, _e, _p, _o, _d, _i, path) = parse_line(line).unwrap();
            if path.is_none() {
                // Anonymous: exactly the five fixed fields, no trailing space.
                prop_assert_eq!(line.split(' ').count(), 5, "anonymous line {:?}", line);
                prop_assert!(!line.ends_with(' '));
            }
        }
    }
}

/// A labelled region keeps exactly one space before the label, as Linux emits.
#[test]
fn labelled_lines_have_one_space_before_the_path() {
    let out = format_maps(&[
        MapsRegion {
            start: 0x7fff_0000,
            end: 0x7fff_1000,
            prot: PROT_READ | PROT_WRITE,
            file_offset: 0,
            dev_major: 0,
            dev_minor: 0,
            ino: 0,
            path: Some("[stack]"),
        },
        MapsRegion {
            start: 0x400000,
            end: 0x401000,
            prot: PROT_READ | PROT_EXEC,
            file_offset: 0,
            dev_major: 8,
            dev_minor: 0,
            ino: 42,
            path: Some("/mnt/bin/app"),
        },
    ]);
    let text = core::str::from_utf8(&out).unwrap();
    assert!(
        text.contains("7fff0000-7fff1000 rw-p 00000000 00:00 0 [stack]\n"),
        "got:\n{text}"
    );
    assert!(
        text.contains("00400000-00401000 r-xp 00000000 08:00 42 /mnt/bin/app\n"),
        "got:\n{text}"
    );
}

/// Overlapping inputs are coalesced instead of producing a range list a
/// binary-searching consumer would misread.
#[test]
fn overlapping_regions_are_merged() {
    let mk = |start: u64, end: u64, prot: u32| MapsRegion {
        start,
        end,
        prot,
        file_offset: 0,
        dev_major: 0,
        dev_minor: 0,
        ino: 0,
        path: None,
    };
    let out = format_maps(&[
        mk(0x1000, 0x3000, PROT_READ),
        mk(0x2000, 0x4000, PROT_WRITE),
    ]);
    let text = core::str::from_utf8(&out).unwrap();
    assert_eq!(text.lines().count(), 1, "got:\n{text}");
    // `{:08x}` is a minimum width: an 8-digit address is not zero-padded to 16.
    assert!(text.starts_with("00001000-00004000 rw-p"), "got:\n{text}");
}

/// The path/inode table: names as agreed, one identity per path, all inodes
/// distinct, none inside the synthetic FNV range.
#[test]
fn procfs_table_is_stable_and_unique() {
    assert_eq!(
        PROC_ROOT_ORDER,
        [
            "self",
            "sys",
            "cpuinfo",
            "meminfo",
            "uptime",
            "stat",
            "version",
            "filesystems",
            "loadavg",
            "mounts",
            "net",
        ]
    );
    assert_eq!(
        PROC_FILES.iter().map(|e| e.name).collect::<Vec<_>>(),
        [
            "cpuinfo",
            "meminfo",
            "uptime",
            "stat",
            "version",
            "filesystems",
            "loadavg",
            "mounts",
        ]
    );
    assert_eq!(
        PROC_SELF_FILES.iter().map(|e| e.name).collect::<Vec<_>>(),
        [
            "exe",
            "cmdline",
            "status",
            "maps",
            "stat",
            "statm",
            "mounts",
            "cgroup",
            "mountinfo",
            "limits",
        ]
    );
    assert_eq!(
        PROC_PID_FILES.iter().map(|e| e.name).collect::<Vec<_>>(),
        PROC_PID_ORDER
    );
    assert_eq!(
        PROC_SYS_FILES.iter().map(|e| e.name).collect::<Vec<_>>(),
        ["ostype", "osrelease", "hostname"]
    );
    assert_eq!(
        PROC_NET_FILES.iter().map(|e| e.name).collect::<Vec<_>>(),
        ["dev"],
        "/proc/net exists only for `dev` (slice 8)"
    );
    assert_eq!(
        crate::procfs_format::proc_net_file("dev").unwrap().ino,
        PROC_INO_BASE + 24
    );
    assert_eq!(PROC_NET_DIR_INO, PROC_INO_BASE + 23);
    assert!(crate::procfs_format::proc_net_file("tcp").is_none());
    assert!(crate::procfs_format::proc_net_file("").is_none());
    assert_eq!(
        crate::procfs_format::proc_file("cpuinfo").unwrap().ino,
        PROC_INO_BASE + 6
    );
    assert_eq!(
        crate::procfs_format::proc_file("stat").unwrap().ino,
        PROC_INO_BASE + 9,
        "/proc/stat is a real node with its own stable inode (slice 2)"
    );
    assert_eq!(
        crate::procfs_format::proc_file("version").unwrap().ino,
        PROC_INO_BASE + 15,
        "/proc/version is a real node with its own stable inode (slice 3)"
    );
    assert_eq!(
        crate::procfs_format::proc_file("filesystems").unwrap().ino,
        PROC_INO_BASE + 16
    );
    assert_eq!(
        crate::procfs_format::proc_file("loadavg").unwrap().ino,
        PROC_INO_BASE + 17
    );
    assert_eq!(
        crate::procfs_format::proc_sys_file("hostname").unwrap().ino,
        PROC_INO_BASE + 14
    );
    // The per-pid family and other deferred paths stay absent from the table:
    // `ProcDir::lookup` then returns NotFound, never a wildcard.
    // Numeric pids are NOT static table rows: the kernel-facing lookup parses
    // the component and then requires the pid to be LIVE. The pure table only
    // knows the names of the files inside a pid directory.
    assert!(crate::procfs_format::proc_file("1").is_none());
    assert!(crate::procfs_format::proc_file("statm").is_none());
    assert!(crate::procfs_format::proc_file("mounts").is_some());
    assert!(crate::procfs_format::proc_self_file("mounts").is_some());
    assert!(crate::procfs_format::proc_file("devices").is_none());
    assert!(crate::procfs_format::proc_self_file("fd").is_none());
    assert!(crate::procfs_format::proc_self_file("limits").is_some());
    assert!(crate::procfs_format::proc_self_file("status/x").is_none());
    assert!(crate::procfs_format::proc_self_file("").is_none());
    assert!(crate::procfs_format::proc_sys_file("kernel").is_none());
    assert!(crate::procfs_format::proc_sys_file("random").is_none());
    assert!(crate::procfs_format::proc_sys_file("").is_none());
    assert!(proc_pid_file("exe").is_none());
    assert!(proc_pid_file("statm").is_none());
    assert!(proc_pid_file("limits").is_some());
    assert!(proc_pid_file("stat/child").is_none());

    let mut inos: Vec<u64> = Vec::new();
    for e in PROC_FILES
        .iter()
        .chain(PROC_SELF_FILES.iter())
        .chain(PROC_SYS_FILES.iter())
        .chain(PROC_NET_FILES.iter())
        .copied()
    {
        assert!(
            e.ino & (1 << 63) == 0,
            "{} must stay below the FNV range",
            e.name
        );
        assert!(
            e.ino > 0x0054_0000,
            "{} must stay above the ramfs range",
            e.name
        );
        assert!(!inos.contains(&e.ino), "duplicate inode for {}", e.name);
        inos.push(e.ino);
    }
}

/// The chroot predicate: only a whole first component keeps the VFS root, which
/// is what makes absolute `/proc/...` reach the synthetic tree.
#[test]
fn chroot_predicate_is_component_exact() {
    for keep in [
        "/proc",
        "/proc/self/status",
        "/mnt",
        "/dev/null",
        "/tmp/x",
        "/sys",
        "/usb0p1",
        "/usb0p1/e2e.txt",
        "/usb0",
        "/usb999999p999999",
        "/mnt/usb0p1",
    ] {
        assert!(guest_path_keeps_root(keep), "{keep} must keep the root");
    }
    for map in [
        "/",
        "/usr/bin/x",
        "/process",
        "/procfoo",
        "/usbfoo",
        "/usb0p0",
        "/usb1000000",
        "/media/usb0p1",
        "/devices",
        "/etc/resolv.conf",
    ] {
        assert!(!guest_path_keeps_root(map), "{map} must map under /mnt");
    }
    // The procfs entry point specifically: never remapped.
    assert!(guest_path_keeps_root("/proc"));
    assert!(guest_path_keeps_root("/proc/meminfo"));
}

/// The pid path/inode rules: a component is a pid only when it is decimal,
/// non-zero and fits a signed 32-bit `pid_t`; every pid directory's identity is
/// stable, distinct, and stays below the FNV bit.
#[test]
fn pid_components_and_inodes_are_well_formed() {
    assert_eq!(parse_pid_component("1"), Some(1));
    assert_eq!(parse_pid_component("42"), Some(42));
    assert_eq!(parse_pid_component("01"), Some(1));
    assert_eq!(parse_pid_component(&i32::MAX.to_string()), Some(i32::MAX as u64));
    for bad in ["", "0", "00", "-1", "+1", "1a", "a1", " 1", "1 ", "2147483648", "18446744073709551616"] {
        assert_eq!(parse_pid_component(bad), None, "{bad:?} is not a pid");
    }

    let mut seen: Vec<u64> = Vec::new();
    for pid in [1u64, 2, 3, 42, 999_999, i32::MAX as u64] {
        let dir = pid_dir_ino(pid);
        assert_eq!(dir & (1 << 63), 0, "pid {pid} inode must stay below the FNV bit");
        assert!(dir > PROC_INO_BASE + 11, "pid inode must be above the static range");
        for slot in 1..=4 {
            let ino = pid_file_ino(pid, slot);
            assert_eq!(ino, dir + slot);
            assert!(!seen.contains(&ino), "duplicate pid-file inode {ino}");
            seen.push(ino);
        }
        assert!(PROC_PID_INO_STRIDE > 4);
    }
    // Distinct pids never share a directory inode.
    assert_ne!(pid_dir_ino(7), pid_dir_ino(8));
    // The mask is what keeps an arbitrary u64 below bit 63.
    assert_eq!(pid_dir_ino(u64::MAX), pid_dir_ino(PROC_PID_INO_MASK));
}


#[test]
fn mounts_format_is_linux_shaped() {
    let lines = crate::procfs_format::format_mounts(&[
        ("/", "rootfs", false),
        ("/dev", "devtmpfs", false),
        ("/mnt", "ext2", true),
        ("/proc", "proc", true),
    ]);
    let text = core::str::from_utf8(&lines).unwrap();
    assert_eq!(text.lines().count(), 4);
    let expected = [
        ("/", "rootfs", "rw"),
        ("/dev", "devtmpfs", "rw"),
        ("/mnt", "ext2", "ro"),
        ("/proc", "proc", "ro"),
    ];
    for (line, (point, fs, mode)) in text.lines().zip(expected) {
        let fields: Vec<&str> = line.split(' ').collect();
        assert_eq!(fields.len(), 6, "field count: {line}");
        assert_eq!(fields[0], point);
        assert_eq!(fields[1], point);
        assert_eq!(fields[2], fs);
        assert_eq!(fields[3], mode);
        assert_eq!(fields[4], "0");
        assert_eq!(fields[5], "0");
    }
}

/// A file-backed line's device, inode, offset and pathname survive rendering
/// verbatim. This is the slice-7 contract (`docs/procfs.md` §14): the maps line
/// must agree with `stat(2)`/`fdinfo` on the same file instead of claiming
/// `00:00 0`.
proptest! {
    #[test]
    fn file_backed_identity_round_trips(
        start in 0u64..(1u64 << 40),
        len in 1u64..(1u64 << 20),
        file_offset in (0u64..1024).prop_map(|n| n * 4096),
        dev_major in any::<u8>(),
        dev_minor in any::<u8>(),
        ino in 1u64..u64::MAX,
        path in "[a-z][a-z0-9/._-]{0,31}",
    ) {
        let region = MapsRegion {
            start,
            end: start + len,
            prot: PROT_READ,
            file_offset,
            dev_major,
            dev_minor,
            ino,
            path: Some(path.as_str()),
        };
        let out = format_maps(&[region]);
        let text = core::str::from_utf8(&out).unwrap().trim_end_matches('\n');
        let (s, e, perms, off, dev, got_ino, got_path) = parse_line(text).unwrap();
        prop_assert_eq!(s, start);
        prop_assert_eq!(e, start + len);
        prop_assert_eq!(&perms, "r--p");
        prop_assert_eq!(off, file_offset);
        prop_assert_eq!(dev, (dev_major, dev_minor));
        prop_assert_eq!(got_ino, ino);
        prop_assert_eq!(got_path, Some(path.as_str()));
    }
}

/// The `08:00` every VFS node reports through `stat(2)` is exactly the
/// `major:minor` a file-backed maps line prints (`STAT_DEV_VFS = 0x0800`).
#[test]
fn stat_dev_renders_as_08_00() {
    assert_eq!(dev_bytes(0x0800), (8, 0));
    let out = format_maps(&[MapsRegion {
        start: 0x0040_0000,
        end: 0x0040_1000,
        prot: PROT_READ | PROT_EXEC,
        file_offset: 0,
        dev_major: 8,
        dev_minor: 0,
        ino: 42,
        path: Some("/mnt/lxselftest"),
    }]);
    assert_eq!(
        core::str::from_utf8(&out).unwrap(),
        "00400000-00401000 r-xp 00000000 08:00 42 /mnt/lxselftest\n"
    );
}

/// Anonymous regions and the synthetic `[heap]`/`[stack]` labels carry the
/// honest "no backing file" identity: `00:00 0`, and no pathname means no
/// trailing space.
#[test]
fn anonymous_lines_keep_the_nil_identity() {
    let out = format_maps(&[MapsRegion {
        start: 0x7fff_0000,
        end: 0x7fff_1000,
        prot: PROT_READ | PROT_WRITE,
        file_offset: 0,
        dev_major: 0,
        dev_minor: 0,
        ino: 0,
        path: None,
    }]);
    let text = core::str::from_utf8(&out).unwrap();
    assert_eq!(text, "7fff0000-7fff1000 rw-p 00000000 00:00 0\n");
    assert!(!text.contains("  "));
}
