//! Подключение томов USB и сведения о файловой системе.

use super::*;

/// Linux x86_64 `struct statfs` (подмножество, заполненное правдоподобными значениями).
#[repr(C)]
struct LinuxStatfs {
    f_type: i64,
    f_bsize: i64,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_fsid: [i32; 2],
    f_namelen: i64,
    f_frsize: i64,
    f_flags: i64,
    f_spare: [i64; 4],
}

/// Магия суперблока ext2, сообщается в `f_type`, чтобы `df`-подобные пробы узнавали ФС.
const EXT2_SUPER_MAGIC: i64 = 0xEF53;

/// Магия ramfs (`RAMFS_MAGIC` в Linux): псевдо-ФС, у которой нет блочной
const RAMFS_MAGIC: i64 = 0x858458F6;

/// Собрать снимок `statfs`. Магия и read-only берутся с корневого узла mount;
/// `fs_stat()` остаётся старым источником ёмкости.
fn build_statfs_for(fs: Option<vfs::FsStat>, magic: Option<i64>, read_only: bool) -> LinuxStatfs {
    let flags = if read_only { 1 } else { 0 };
    match fs {
        Some(fs) => LinuxStatfs {
            f_type: magic.unwrap_or(EXT2_SUPER_MAGIC),
            f_bsize: fs.block_size as i64,
            f_blocks: fs.blocks_total,
            f_bfree: fs.blocks_free,
            f_bavail: fs.blocks_free,
            f_files: fs.inodes_total,
            f_ffree: fs.inodes_free,
            f_fsid: [0, 0],
            f_namelen: 255,
            f_frsize: fs.block_size as i64,
            f_flags: flags,
            f_spare: [0; 4],
        },
        None => LinuxStatfs {
            f_type: magic.unwrap_or(RAMFS_MAGIC),
            f_bsize: 4096,
            f_blocks: 0,
            f_bfree: 0,
            f_bavail: 0,
            f_files: 0,
            f_ffree: 0,
            f_fsid: [0, 0],
            f_namelen: 255,
            f_frsize: 4096,
            f_flags: flags,
            f_spare: [0; 4],
        },
    }
}

/// Скопировать собранный `statfs` в проверенный буфер пользователя.
fn write_statfs(
    buf: u64,
    fs: Option<vfs::FsStat>,
    magic: Option<i64>,
    read_only: bool,
) -> Result<(), Errno> {
    let sf = build_statfs_for(fs, magic, read_only);
    let bytes = unsafe {
        core::slice::from_raw_parts(
            &sf as *const LinuxStatfs as *const u8,
            core::mem::size_of::<LinuxStatfs>(),
        )
    };
    copy_out(buf, bytes)
}

/// `mount` разрешает только точку монтирования `"/" + source`.
pub fn sys_mount(
    source: u64,
    target: u64,
    filesystemtype: u64,
    mountflags: u64,
    _data: u64,
) -> Result<u64, Errno> {
    if !current_creds().is_root() {
        return Err(Errno::EPERM);
    }
    if filesystemtype == 0 {
        return Err(Errno::EINVAL);
    }
    let fstype = read_user_cstr(filesystemtype)?;
    let source = read_user_cstr(source)?;
    let target = read_user_cstr(target)?;
    if target.len() > 15 {
        crate::warn!(
            "[linux] mount: bad_mount target too long ({} bytes; max 15): {}",
            target.len(),
            target
        );
        return Err(Errno::ENAMETOOLONG);
    }
    let expected = alloc::format!("/{}", source);
    if target != expected {
        crate::warn!(
            "[linux] mount: bad_mount {} -> {} (target must be exactly {})",
            source,
            target,
            expected
        );
        return Err(Errno::EINVAL);
    }
    match crate::drivers::usb_storage::mount_typed(&source, &target, &fstype, mountflags) {
        Ok(()) => Ok(0),
        Err(crate::drivers::usb_storage::MountError::NoDevice) => Err(Errno::ENODEV),
        Err(crate::drivers::usb_storage::MountError::NotPagh) => Err(Errno::EINVAL),
        Err(crate::drivers::usb_storage::MountError::Busy) => Err(Errno::EBUSY),
        Err(crate::drivers::usb_storage::MountError::Io) => Err(Errno::EIO),
        Err(crate::drivers::usb_storage::MountError::Invalid) => Err(Errno::EINVAL),
        Err(crate::drivers::usb_storage::MountError::ReadOnly) => Err(Errno::EROFS),
    }
}

/// `umount2(2)` (nr 166): `flags` — 0 или `MNT_FORCE` (1).
pub fn sys_umount2(target: u64, flags: u64) -> Result<u64, Errno> {
    const MNT_FORCE: u64 = 1;
    if !current_creds().is_root() {
        return Err(Errno::EPERM);
    }
    if flags & !MNT_FORCE != 0 {
        return Err(Errno::EINVAL);
    }
    let target = read_user_cstr(target)?;
    match crate::drivers::usb_storage::umount(&target, flags & MNT_FORCE != 0) {
        Ok(crate::drivers::usb_storage::UmountOutcome::Clean)
        | Ok(crate::drivers::usb_storage::UmountOutcome::Forced) => Ok(0),
        Ok(crate::drivers::usb_storage::UmountOutcome::DirtyDetach) => Err(Errno::EIO),
        Err(crate::drivers::usb_storage::MountError::Busy) => Err(Errno::EBUSY),
        Err(crate::drivers::usb_storage::MountError::Io) => Err(Errno::EIO),
        Err(_) => Err(Errno::EINVAL),
    }
}

pub fn sys_statfs(path: u64, buf: u64) -> Result<u64, Errno> {
    check_user_ptr_writable(buf, core::mem::size_of::<LinuxStatfs>() as u64)?;
    let p = read_user_cstr(path)?;
    let abs = resolve_path(&p);
    // `statfs(2)` разыменовывает симлинки, как `stat`.
    let node = walk(&abs, true)?;
    write_statfs(buf, node.fs_stat(), node.fs_magic(), node.is_read_only())?;
    Ok(0)
}

/// `fstatfs` (138): заполнить пользовательский `struct statfs` для открытого
/// дескриптора (он обязан быть валидным, иначе `EBADF`). Возвращает 0.
pub fn sys_fstatfs(fd: u64, buf: u64) -> Result<u64, Errno> {
    check_user_ptr_writable(buf, core::mem::size_of::<LinuxStatfs>() as u64)?;
    let (fs, magic, read_only) = match resolve_fd(fd as u32) {
        None => return Err(Errno::EBADF),
        Some(Resolved::File { node, .. }) => (node.fs_stat(), node.fs_magic(), node.is_read_only()),
        _ => (None, None, false),
    };
    write_statfs(buf, fs, magic, read_only)?;
    Ok(0)
}
