extern crate alloc;

#[path = "../../src/fs/mount.rs"]
mod mount_policy;

use mount_policy::{select, valid_usb_mount_path, Filesystem, PolicyError, MS_RDONLY};

#[test]
fn usb_names_and_targets_are_exact() {
    for (source, target) in [
        ("usb0", "/usb0"),
        ("usb999999", "/usb999999"),
        ("usb0p1", "/usb0p1"),
        ("usb12p256", "/usb12p256"),
    ] {
        assert!(valid_usb_mount_path(source, target), "{source} -> {target}");
    }

    for (source, target) in [
        ("usb", "/usb"),
        ("usb00", "/usb00"),
        ("usb1000000", "/usb1000000"),
        ("usb0p0", "/usb0p0"),
        ("usb0p1", "/usb0p1/"),
        ("usb0p1", "/other"),
        ("usb0p1p2", "/usb0p1p2"),
        ("nvme0p1", "/nvme0p1"),
    ] {
        assert!(
            !valid_usb_mount_path(source, target),
            "accepted {source} -> {target}"
        );
    }
}

#[test]
fn ext2_preserves_rw_contract_and_accepts_no_flags_only() {
    assert_eq!(
        select("usb3p1", "/usb3p1", "ext2", 0),
        Ok(mount_policy::MountPlan {
            filesystem: Filesystem::Ext2,
            fs_name: "ext2",
            read_only: false,
        })
    );
    assert_eq!(
        select("usb3p1", "/usb3p1", "ext2", MS_RDONLY),
        Err(PolicyError::Invalid)
    );
}

#[test]
fn readonly_filesystems_require_exactly_ms_rdonly() {
    for (fstype, expected, reported) in [
        ("vfat", Filesystem::Fat32, "vfat"),
        ("fat32", Filesystem::Fat32, "vfat"),
        ("iso9660", Filesystem::Iso9660, "iso9660"),
        ("exfat", Filesystem::Exfat, "exfat"),
    ] {
        assert_eq!(
            select("usb1", "/usb1", fstype, MS_RDONLY),
            Ok(mount_policy::MountPlan {
                filesystem: expected,
                fs_name: reported,
                read_only: true,
            })
        );
        assert_eq!(
            select("usb1", "/usb1", fstype, 0),
            Err(PolicyError::ReadOnly)
        );
        assert_eq!(
            select("usb1", "/usb1", fstype, MS_RDONLY | 2),
            Err(PolicyError::Invalid)
        );
    }
}

#[test]
fn unsupported_type_and_foreign_paths_fail_closed() {
    assert_eq!(
        select("usb0", "/usb0", "ext4", 0),
        Err(PolicyError::Invalid)
    );
    assert_eq!(
        select("nvme0p1", "/nvme0p1", "iso9660", MS_RDONLY),
        Err(PolicyError::Invalid)
    );
}
