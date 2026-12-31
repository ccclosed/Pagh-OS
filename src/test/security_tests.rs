use super::mock_block::MockBlockDevice;
use crate::arch::x86_64::linux::cred::{gid, Access, Creds, GROUPS_CAP};
use crate::arch::x86_64::linux::errno::Errno;
use crate::arch::x86_64::linux::kill::kill_permits;
use crate::arch::x86_64::linux::misc;
use crate::fs::ext2::Ext2Fs;
use crate::task::compat::{self, CompatState};
use crate::task::fd::FdTable;
use crate::task::scheduler;
use crate::vfs::VfsError;
use alloc::sync::Arc;

const FMT_TOTAL_BLOCKS: usize = 256 + 1 + 64;

fn fresh_ext2() -> Arc<MockBlockDevice> {
    let dev = MockBlockDevice::with_fs_blocks(FMT_TOTAL_BLOCKS + 8);
    Ext2Fs::format(dev.clone()).expect("format");
    dev
}

/// Owner/group/other selection, root bypass and the execute rule.
pub fn permission_matrix() {
    let owner = Creds::new(1000, 100, 1000, 100, 1000, 100);
    let group = Creds::new(2000, 100, 2000, 100, 2000, 100);
    let other = Creds::new(3000, 300, 3000, 300, 3000, 300);
    let file = (1000u32, 100u32);

    // 0640: owner rw, group r, other none.
    let mode = 0o640;
    assert_kernel!(owner.may(mode, file, Access::Read), "owner reads 0640");
    assert_kernel!(owner.may(mode, file, Access::Write), "owner writes 0640");
    assert_kernel!(
        !owner.may(mode, file, Access::Execute),
        "owner cannot exec 0640"
    );
    assert_kernel!(group.may(mode, file, Access::Read), "group reads 0640");
    assert_kernel!(
        !group.may(mode, file, Access::Write),
        "group cannot write 0640"
    );
    assert_kernel!(!other.may(mode, file, Access::Read), "other denied 0640");

    // 0755: group/other execute without read.
    assert_kernel!(group.may(0o755, file, Access::Execute), "group execs 0755");
    assert_kernel!(other.may(0o755, file, Access::Execute), "other execs 0755");
    assert_kernel!(
        !other.may(0o755, file, Access::Write),
        "other cannot write 0755"
    );

    // Root bypasses r/w on a mode-0000 file, but execute still needs an x
    let root = Creds::ROOT;
    assert_kernel!(root.may(0o000, file, Access::Read), "root reads mode 0000");
    assert_kernel!(
        root.may(0o000, file, Access::Write),
        "root writes mode 0000"
    );
    assert_kernel!(
        !root.may(0o000, file, Access::Execute),
        "root cannot exec 0000"
    );
    assert_kernel!(
        !root.may(0o644, file, Access::Execute),
        "root cannot exec 0644"
    );
    assert_kernel!(root.may(0o001, file, Access::Execute), "root execs 0001");
    assert_kernel!(root.may(0o100, file, Access::Execute), "root execs 0100");
    assert_kernel!(root.may(0o010, file, Access::Execute), "root execs 0010");

    // Type/special bits must not leak into the permission decision.
    assert_kernel!(
        owner.may(0o104640, file, Access::Read),
        "type bits ignored by may()"
    );
    assert_kernel!(
        !owner.may(0o104640, file, Access::Execute),
        "type bits do not grant execute"
    );
}

/// setuid/setgid/setreuid/setresuid transitions (Linux ownership rules).
pub fn setid_transitions() {
    // Root may set any id; all three identities move together.
    let c = Creds::ROOT.setuid(1000).expect("root setuid");
    assert_eq_kernel!(
        (c.uid, c.euid, c.suid),
        (1000, 1000, 1000),
        "root setuid all"
    );
    let c = Creds::ROOT.setgid(100).expect("root setgid");
    assert_eq_kernel!((c.gid, c.egid, c.sgid), (100, 100, 100), "root setgid all");

    // Non-root may only choose the real or saved id.
    let plain = Creds::new(1000, 100, 1000, 100, 1000, 100);
    assert_kernel!(plain.setuid(0).is_none(), "plain setuid(0) -> EPERM");
    assert_kernel!(plain.setgid(0).is_none(), "plain setgid(0) -> EPERM");
    let saved = Creds::new(1000, 100, 1000, 100, 0, 0);
    assert_kernel!(saved.setuid(0).is_some(), "saved uid 0 is reachable");
    assert_kernel!(saved.setgid(0).is_some(), "saved gid 0 is reachable");
    let next = saved.setuid(0).expect("saved uid");
    assert_eq_kernel!(
        (next.uid, next.euid, next.suid),
        (1000, 0, 0),
        "non-root setuid keeps the real id"
    );

    // setresuid: an unprivileged caller can only name ids it owns.
    let owned = Creds::new(1000, 100, 1001, 100, 1002, 100);
    assert_kernel!(owned.setresuid(Some(1002), None, None).is_some(), "owned r");
    assert_kernel!(owned.setresuid(None, None, Some(1000)).is_some(), "owned s");
    assert_kernel!(owned.setresuid(Some(0), None, None).is_none(), "not owned");
    assert_kernel!(
        owned.setresgid(Some(0), None, None).is_none(),
        "gid not owned"
    );
    let res = Creds::ROOT
        .setresuid(Some(1), Some(2), Some(3))
        .expect("root resuid");
    assert_eq_kernel!((res.uid, res.euid, res.suid), (1, 2, 3), "root resuid");

    // setreuid(-1,-1) is a no-op; a real change resets the saved id.
    assert_eq_kernel!(saved.setreuid(None, None), Some(saved), "setreuid no-op");
    let changed = saved.setreuid(Some(0), Some(0)).expect("owned real id");
    assert_eq_kernel!(changed.suid, 0, "saved follows the new effective id");
}

/// chmod is owner-or-root, chown is root-only; ext2 stores both.
pub fn chmod_chown_rules() {
    let root = Creds::ROOT;
    let owner = Creds::new(1000, 100, 1000, 100, 1000, 100);
    let stranger = Creds::new(2000, 200, 2000, 200, 2000, 200);
    assert_kernel!(root.may_chmod((1000, 100)), "root may chmod");
    assert_kernel!(root.may_chown(), "root may chown");
    assert_kernel!(owner.may_chmod((1000, 100)), "owner may chmod");
    assert_kernel!(!stranger.may_chmod((1000, 100)), "stranger may not chmod");
    assert_kernel!(!owner.may_chown(), "owner may not chown");

    // ext2 metadata write-back, through the same VFS calls the syscalls use.
    let dev = fresh_ext2();
    let fs = Ext2Fs::mount_fs(dev).expect("mount ext2");
    let rootdir = fs.root_node();
    let _ = rootdir.remove("sec-model.tmp");
    let node = rootdir.create_file("sec-model.tmp").expect("create");
    assert_eq_kernel!(node.mode() & 0o777, 0o644, "new file defaults to 0644");
    assert_eq_kernel!(node.owner(), (0, 0), "new file is root-owned");
    node.set_mode(0o640).expect("set_mode");
    assert_eq_kernel!(node.mode() & 0o777, 0o640, "ext2 mode round-trips");
    node.set_owner(1000, 100).expect("set_owner");
    assert_eq_kernel!(node.owner(), (1000, 100), "ext2 owner round-trips");

    // The metadata is what the permission decision reads.
    assert_kernel!(
        !stranger.may(node.mode(), node.owner(), Access::Read),
        "a foreign uid cannot read 0640"
    );
    assert_kernel!(
        owner.may(node.mode(), node.owner(), Access::Write),
        "owner writes 0640"
    );
    assert_kernel!(
        !owner.may(node.mode(), node.owner(), Access::Execute),
        "0640 is not executable"
    );
    // Reject an owner that ext2's u16 fields cannot represent rather than
    assert_eq_kernel!(
        node.set_owner(70000, 0).err(),
        Some(VfsError::InvalidArgument),
        "out-of-range uid is EINVAL"
    );

    assert_kernel!(rootdir.remove("sec-model.tmp").is_ok(), "cleanup remove");
}

/// kill: root or same real/effective uid, nothing else.
pub fn kill_permission_rules() {
    assert_kernel!(kill_permits(0, 0, 0), "root -> root");
    assert_kernel!(kill_permits(0, 1000, 1001), "root -> anyone");
    assert_kernel!(kill_permits(1000, 1000, 1001), "real-id match");
    assert_kernel!(kill_permits(1000, 1001, 1000), "effective-id match");
    assert_kernel!(!kill_permits(1000, 1001, 1002), "foreign uid -> EPERM");
    assert_kernel!(!kill_permits(0xFFFF_FFFF, 0, 0), "non-root not owner");
}

/// The real syscall handlers: get/set id round-trips against a synthetic
pub fn syscall_cred_roundtrip() {
    let me = scheduler::current_pid();
    let st = CompatState::new(
        FdTable::with_standard_streams(),
        Arc::new(crate::sync::spinlock::Spinlock::new(
            crate::arch::x86_64::linux::mem::VmRegionSet::new(0, 0),
        )),
        me,
    );
    compat::install_compat(me, st);

    assert_eq_kernel!(misc::sys_getuid(), Ok(0), "getuid starts at 0");
    assert_eq_kernel!(misc::sys_getgid(), Ok(0), "getgid starts at 0");
    assert_eq_kernel!(misc::sys_geteuid(), Ok(0), "geteuid starts at 0");
    assert_eq_kernel!(misc::sys_getegid(), Ok(0), "getegid starts at 0");

    // Root may drop to an arbitrary user/group; all three ids follow. Do the
    assert_eq_kernel!(misc::sys_setgid(100), Ok(0), "root setgid(100)");
    assert_eq_kernel!(misc::sys_getgid(), Ok(100), "getgid after setgid");
    assert_eq_kernel!(misc::sys_getegid(), Ok(100), "getegid after setgid");
    assert_eq_kernel!(misc::sys_setuid(1000), Ok(0), "root setuid(1000)");
    assert_eq_kernel!(misc::sys_getuid(), Ok(1000), "getuid after setuid");
    assert_eq_kernel!(misc::sys_geteuid(), Ok(1000), "geteuid after setuid");

    // Now unprivileged: becoming root is EPERM, setresuid to owned ids works.
    assert_eq_kernel!(misc::sys_setuid(0), Err(Errno::EPERM), "setuid(0) EPERM");
    assert_eq_kernel!(misc::sys_setgid(0), Err(Errno::EPERM), "setgid(0) EPERM");
    assert_eq_kernel!(
        misc::sys_setresuid(1000, 1000, 1000),
        Ok(0),
        "setresuid to owned ids"
    );
    assert_eq_kernel!(
        misc::sys_setresgid(100, 100, 100),
        Ok(0),
        "setresgid to owned ids"
    );
    assert_eq_kernel!(
        misc::sys_setresuid(0, u32::MAX as u64, u32::MAX as u64),
        Err(Errno::EPERM),
        "setresuid(0) EPERM"
    );

    // ── фаза 1: дополнительные группы ──────────────────────────────────
    // контракт размера/указателя, а сам массив проходит через `Creds`
    assert_eq_kernel!(compat::set_current_creds(Creds::ROOT), true, "back to root");
    assert_eq_kernel!(misc::sys_getgroups(0, 0), Ok(0), "root has no groups");
    let grouped = Creds::ROOT
        .with_groups(&[gid::TTY, gid::VIDEO, gid::INPUT])
        .expect("three groups fit");
    assert_eq_kernel!(
        compat::set_current_creds(grouped),
        true,
        "install supplementary groups"
    );
    assert_eq_kernel!(
        misc::sys_getgroups(0, 0),
        Ok(3),
        "getgroups(0) reports the count"
    );
    assert_eq_kernel!(
        misc::sys_getgroups(2, 0x1000),
        Err(Errno::EINVAL),
        "getgroups(size < ngroups) is EINVAL"
    );
    assert_eq_kernel!(
        misc::sys_getgroups(4, 1),
        Err(Errno::EFAULT),
        "getgroups(bad list) is EFAULT"
    );
    assert_eq_kernel!(
        misc::sys_setgroups(GROUPS_CAP as u64 + 1, 0),
        Err(Errno::EINVAL),
        "setgroups(count > cap) is EINVAL"
    );
    assert_eq_kernel!(
        misc::sys_setgroups(0, 0),
        Ok(0),
        "setgroups(0) clears as root"
    );
    assert_eq_kernel!(
        misc::sys_getgroups(0, 0),
        Ok(0),
        "cleared group set is empty"
    );
    assert_eq_kernel!(misc::sys_setuid(1000), Ok(0), "drop to uid 1000");
    assert_eq_kernel!(
        misc::sys_setgroups(0, 0),
        Err(Errno::EPERM),
        "unprivileged setgroups is EPERM"
    );

    compat::remove_compat(me);
    assert_kernel!(
        !compat::current_has_compat(),
        "synthetic credential state removed"
    );
}

/// Проверить один узел `/dev`: режим и владелец ровно те, что обещает
fn check_device_node(path: &str, want_mode: u32, want_owner: (u32, u32), label: &str) -> bool {
    match crate::vfs::lookup_path(path) {
        Ok(node) => {
            assert_eq_kernel!(node.mode() & 0o7777, want_mode, label);
            assert_eq_kernel!(node.owner(), want_owner, label);
            true
        }
        Err(_) => {
            skip_kernel!("vfs", label);
            false
        }
    }
}

/// Узлы `/dev` несут групповые права фазы 1, а `Creds::may` их учитывает:
pub fn device_group_permissions() {
    if !check_device_node("/dev/fb0", 0o660, (0, gid::VIDEO), "fb0 root:video 0660") {
        return;
    }
    check_device_node(
        "/dev/input/event0",
        0o660,
        (0, gid::INPUT),
        "event0 root:input 0660",
    );
    check_device_node(
        "/dev/vtconsole0",
        0o660,
        (0, gid::TTY),
        "vtconsole0 root:tty 0660",
    );
    check_device_node(
        "/dev/vtinput",
        0o660,
        (0, gid::INPUT),
        "vtinput root:input 0660",
    );
    check_device_node("/dev/null", 0o666, (0, 0), "null 0666");
    check_device_node("/dev/zero", 0o666, (0, 0), "zero 0666");
    check_device_node("/dev/full", 0o666, (0, 0), "full 0666");

    let desktop_user = Creds::new(1000, gid::OLEG, 1000, gid::OLEG, 1000, gid::OLEG)
        .with_groups(&[gid::TTY, gid::VIDEO, gid::INPUT])
        .expect("three groups fit");
    let fb_owner = (0, gid::VIDEO);
    assert_kernel!(
        desktop_user.may(0o660, fb_owner, Access::Read),
        "video member reads fb0"
    );
    assert_kernel!(
        desktop_user.may(0o660, fb_owner, Access::Write),
        "video member writes fb0"
    );
    let plain = Creds::new(1000, gid::OLEG, 1000, gid::OLEG, 1000, gid::OLEG);
    assert_kernel!(
        !plain.may(0o660, fb_owner, Access::Read),
        "non-video user cannot read fb0"
    );
    assert_kernel!(
        plain.may(0o666, (0, 0), Access::Write),
        "null/zero/full remain world-writable"
    );
    assert_kernel!(
        Creds::ROOT.may(0o660, fb_owner, Access::Read),
        "root bypass unchanged"
    );

    if let Ok(zero) = crate::vfs::lookup_path("/dev/zero") {
        let mut buf = [0xAAu8; 4];
        assert_eq_kernel!(zero.read(0, &mut buf), Ok(4), "zero reads 4 bytes");
        assert_eq_kernel!(buf, [0u8; 4], "zero fills with zeroes");
    }
    if let Ok(full) = crate::vfs::lookup_path("/dev/full") {
        assert_eq_kernel!(
            full.write(0, b"x"),
            Err(VfsError::NoSpace),
            "full rejects writes with ENOSPC"
        );
    }
}

/// `/etc/passwd` и `/etc/group` фазы 1 установлены провижинингом и
pub fn identity_database_files() {
    let read = |path: &str| -> Option<alloc::string::String> {
        let node = crate::vfs::lookup_path(path).ok()?;
        let size = node.size() as usize;
        if size == 0 || size > 64 * 1024 {
            return None;
        }
        let mut buf = alloc::vec![0u8; size];
        let mut off = 0usize;
        while off < size {
            match node.read(off as u64, &mut buf[off..]) {
                Ok(0) => break,
                Ok(n) => off += n,
                Err(_) => return None,
            }
        }
        buf.truncate(off);
        alloc::string::String::from_utf8(buf).ok()
    };
    let Some(passwd_text) = read("/mnt/etc/passwd") else {
        skip_kernel!("no /mnt", "/etc/passwd installed");
        return;
    };
    let Some(group_text) = read("/mnt/etc/group") else {
        skip_kernel!("no /mnt", "/etc/group installed");
        return;
    };
    let users = crate::shell::identity_db::parse_passwd(&passwd_text);
    let groups = crate::shell::identity_db::parse_group(&group_text);
    let Some(oleg) = crate::shell::identity_db::user_by_name(&users, "oleg") else {
        assert_kernel!(false, "/etc/passwd has oleg");
        return;
    };
    assert_eq_kernel!((oleg.uid, oleg.gid), (1000, 1000), "oleg uid/gid 1000");
    let root = crate::shell::identity_db::user_by_name(&users, "root").expect("root in passwd");
    assert_eq_kernel!((root.uid, root.gid), (0, 0), "root uid/gid 0");
    assert_eq_kernel!(
        crate::shell::identity_db::supplementary_groups_for_user(&users, &groups, "oleg"),
        Some(alloc::vec![gid::TTY, gid::VIDEO, gid::INPUT]),
        "oleg supplementary groups = tty,video,input"
    );
    assert_eq_kernel!(
        crate::shell::identity_db::groups_for_user(&users, &groups, "oleg"),
        Some(alloc::vec![gid::OLEG, gid::TTY, gid::VIDEO, gid::INPUT]),
        "oleg display groups"
    );
    assert_eq_kernel!(
        crate::shell::identity_db::group_name(&groups, gid::VIDEO),
        Some("video"),
        "video gid is named"
    );
}

/// fork/clone наследуют дополнительные группы; это чистая копия
pub fn group_inheritance() {
    const CHILD: u64 = 0x7E00_00C1;
    const THREAD: u64 = 0x7E00_00C2;
    const PARENT_PML4: u64 = 0x7F00_1000;
    const CHILD_PML4: u64 = 0x7F00_2000;
    let me = scheduler::current_pid();
    let saved = compat::remove_compat(me);
    let mut state = CompatState::new(
        FdTable::with_standard_streams(),
        Arc::new(crate::sync::spinlock::Spinlock::new(
            crate::arch::x86_64::linux::mem::VmRegionSet::new(0, 0),
        )),
        me,
    );
    state.creds = Creds::new(1000, 1000, 1000, 1000, 1000, 1000)
        .with_groups(&[gid::TTY, gid::VIDEO, gid::INPUT])
        .expect("three groups fit");
    state.pml4 = PARENT_PML4;
    compat::install_compat(me, state);

    let want = Some(alloc::vec![gid::TTY, gid::VIDEO, gid::INPUT]);
    assert_kernel!(
        compat::fork_current_compat(CHILD, 0, CHILD_PML4),
        "fork compat clone"
    );
    assert_eq_kernel!(
        compat::creds_of(CHILD).map(|c| c.groups().to_vec()),
        want,
        "fork inherits supplementary groups"
    );
    assert_eq_kernel!(
        compat::creds_of(CHILD).map(|c| c.uid),
        Some(1000),
        "fork inherits ids"
    );
    assert_eq_kernel!(
        compat::compat_pml4(CHILD),
        Some(CHILD_PML4),
        "fork publishes the child's own PML4"
    );
    assert_eq_kernel!(
        compat::compat_pml4(me),
        Some(PARENT_PML4),
        "fork leaves the parent's PML4 in place"
    );
    assert_kernel!(
        compat::clone_current_compat(THREAD, None, 0, PARENT_PML4),
        "thread compat clone"
    );
    assert_eq_kernel!(
        compat::creds_of(THREAD).map(|c| c.groups().to_vec()),
        want,
        "clone inherits supplementary groups"
    );
    assert_eq_kernel!(
        compat::compat_pml4(THREAD),
        Some(PARENT_PML4),
        "CLONE_VM shares the parent's PML4"
    );

    compat::remove_compat(CHILD);
    compat::remove_compat(THREAD);
    compat::remove_compat(me);
    if let Some(previous) = saved {
        compat::install_compat(me, previous);
    }
}

/// CLONE_FILES делит open/close/FD_CLOEXEC и время жизни одной таблицы.
pub fn fd_table_inheritance() {
    use crate::task::fd::OpenObject;
    const SHARED: u64 = 0x7E00_00E1;
    const PRIVATE: u64 = 0x7E00_00E2;
    const FORKED: u64 = 0x7E00_00E3;
    const PML4: u64 = 0x7F00_5000;
    let me = scheduler::current_pid();
    let saved = compat::remove_compat(me);
    let mut state = CompatState::new(
        FdTable::with_standard_streams(),
        Arc::new(crate::sync::spinlock::Spinlock::new(
            crate::arch::x86_64::linux::mem::VmRegionSet::new(0, 0),
        )),
        me,
    );
    state.pml4 = PML4;
    compat::install_compat(me, state);
    let mut frame = crate::arch::x86_64::linux::regs::SavedRegs {
        rax: crate::arch::x86_64::linux::abi::nr::VFORK,
        ..Default::default()
    };
    assert_eq_kernel!(
        crate::arch::x86_64::linux::linux_dispatch(&mut frame, 0),
        crate::arch::x86_64::linux::errno::encode_errno(
            crate::arch::x86_64::linux::errno::Errno::ENOSYS
        ),
        "vfork: direct dispatch without a user RSP slot is refused"
    );
    frame.rax = crate::arch::x86_64::linux::abi::nr::FORK;
    assert_eq_kernel!(
        crate::arch::x86_64::linux::linux_dispatch(&mut frame, 0),
        crate::arch::x86_64::linux::errno::encode_errno(
            crate::arch::x86_64::linux::errno::Errno::ENOSYS
        ),
        "fork: direct dispatch without a user RSP slot is refused"
    );
    assert_kernel!(
        compat::clone_current_compat_with_files(SHARED, None, 0, PML4, true),
        "fds: clone shares table with CLONE_FILES"
    );
    assert_kernel!(
        !compat::has_child(me, SHARED as i64),
        "wait4: thread is not a child process"
    );
    assert_kernel!(
        compat::clone_current_compat_with_files(PRIVATE, None, 0, PML4, false),
        "fds: CLONE_VM alone copies fd table"
    );
    assert_kernel!(
        compat::fork_current_compat(FORKED, 0, PML4 + 4096),
        "fds: fork copies fd table"
    );
    let fd =
        compat::with_current_compat(|cs| cs.fds.lock().alloc(OpenObject::Console).ok()).flatten();
    assert_kernel!(fd.is_some(), "fds: parent opens after threads are created");
    if let Some(fd) = fd {
        assert_eq_kernel!(
            compat::with_pid_compat(SHARED, |cs| cs.fds.lock().get(fd).is_some()),
            Some(true),
            "fds: worker sees newly opened parent fd"
        );
        assert_eq_kernel!(
            compat::with_pid_compat(PRIVATE, |cs| cs.fds.lock().get(fd).is_some()),
            Some(false),
            "fds: private clone does not see later open"
        );
        assert_eq_kernel!(
            compat::with_pid_compat(FORKED, |cs| cs.fds.lock().get(fd).is_some()),
            Some(false),
            "fds: fork does not see later open"
        );
        compat::with_pid_compat(SHARED, |cs| cs.fds.lock().set_cloexec(fd, true));
        assert_eq_kernel!(
            compat::with_current_compat(|cs| cs.fds.lock().is_cloexec(fd)),
            Some(true),
            "fds: FD_CLOEXEC shared with table"
        );
        let closed = compat::with_pid_compat(SHARED, |cs| cs.fds.lock().close(fd).is_ok());
        assert_eq_kernel!(closed, Some(true), "fds: worker can close parent fd");
        assert_eq_kernel!(
            compat::with_current_compat(|cs| cs.fds.lock().get(fd).is_none()),
            Some(true),
            "fds: close visible to parent"
        );
        let worker_fd =
            compat::with_pid_compat(SHARED, |cs| cs.fds.lock().alloc(OpenObject::Stdin).ok())
                .flatten();
        assert_eq_kernel!(
            worker_fd,
            Some(fd),
            "fds: shared table reuses one free slot"
        );
        use crate::arch::x86_64::linux::{io, io_sys};
        assert_eq_kernel!(
            io_sys::sys_close_range(
                fd as u64,
                fd as u64,
                (io::CLOSE_RANGE_UNSHARE | io::CLOSE_RANGE_CLOEXEC) as u64
            ),
            Ok(0),
            "fds: unshare before CLOEXEC"
        );
        assert_eq_kernel!(
            compat::with_current_compat(|cs| cs.fds.lock().is_cloexec(fd)),
            Some(true),
            "fds: parent sees CLOEXEC"
        );
        assert_eq_kernel!(
            compat::with_pid_compat(SHARED, |cs| cs.fds.lock().is_cloexec(fd)),
            Some(false),
            "fds: worker kept its old flags"
        );
        assert_eq_kernel!(
            io_sys::sys_close_range(fd as u64, fd as u64, 0),
            Ok(0),
            "fds: close in private table"
        );
        assert_eq_kernel!(
            compat::with_pid_compat(SHARED, |cs| cs.fds.lock().get(fd).is_some()),
            Some(true),
            "fds: worker kept its fd"
        );
        compat::remove_compat(SHARED);
        assert_eq_kernel!(
            compat::with_current_compat(|cs| cs.fds.lock().get(fd).is_some()),
            Some(false),
            "fds: worker exit leaves parent table unchanged"
        );
    }
    for pid in [SHARED, PRIVATE, FORKED, me] {
        compat::remove_compat(pid);
    }
    if let Some(previous) = saved {
        compat::install_compat(me, previous);
    }
}

/// Гибридный IPC, этап S3: `CompatState.pml4` — единственный способ найти
pub fn compat_space_publication() {
    const ME_PML4: u64 = 0x7F00_3000;
    const CHILD_PML4: u64 = 0x7F00_4000;
    const CHILD: u64 = 0x7E00_00D1;
    const THREAD: u64 = 0x7E00_00D2;
    const THREAD_FOREIGN: u64 = 0x7E00_00D3;
    let me = scheduler::current_pid();
    let saved = compat::remove_compat(me);

    let mut state = CompatState::new(
        FdTable::with_standard_streams(),
        Arc::new(crate::sync::spinlock::Spinlock::new(
            crate::arch::x86_64::linux::mem::VmRegionSet::new(0, 0),
        )),
        me,
    );
    state.pml4 = ME_PML4;
    compat::install_compat(me, state);
    assert_eq_kernel!(
        compat::compat_pml4(me),
        Some(ME_PML4),
        "compat_pml4 publishes the bound PML4"
    );

    let _ = compat::with_pid_compat(me, |st| st.pml4 = 0);
    assert_eq_kernel!(
        compat::compat_pml4(me),
        None,
        "unbound CompatState is not resolvable"
    );

    let _ = compat::with_pid_compat(me, |st| st.pml4 = ME_PML4 + 1);
    assert_eq_kernel!(
        compat::compat_pml4(me),
        None,
        "misaligned PML4 is refused before any page-table walk"
    );

    let _ = compat::with_pid_compat(me, |st| st.pml4 = crate::memory::vmm::kernel_pml4_phys());
    assert_eq_kernel!(
        compat::compat_pml4(me),
        None,
        "the kernel PML4 is never a client address space"
    );

    let _ = compat::with_pid_compat(me, |st| st.pml4 = ME_PML4);
    assert_kernel!(
        compat::fork_current_compat(CHILD, 0, CHILD_PML4),
        "fork publishes a fresh PML4"
    );
    assert_eq_kernel!(
        compat::compat_pml4(CHILD),
        Some(CHILD_PML4),
        "the forked child never inherits the parent PML4"
    );
    assert_eq_kernel!(
        compat::compat_pml4(me),
        Some(ME_PML4),
        "the parent keeps its own PML4 after fork"
    );

    assert_kernel!(
        compat::clone_current_compat(THREAD, None, 0, ME_PML4),
        "CLONE_VM thread shares the active PML4"
    );
    assert_eq_kernel!(
        compat::compat_pml4(THREAD),
        Some(ME_PML4),
        "the thread's PML4 equals its creator's"
    );
    assert_kernel!(
        !compat::clone_current_compat(THREAD_FOREIGN, None, 0, CHILD_PML4),
        "CLONE_VM thread rejects a foreign active PML4"
    );

    compat::remove_compat(THREAD);
    compat::remove_compat(CHILD);
    compat::remove_compat(me);
    if let Some(previous) = saved {
        compat::install_compat(me, previous);
    }
}
