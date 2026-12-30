use pagh_pkg_core::{
    install::plan_install_meta,
    tar::{TarMeta, TarType},
};
use ppkg::install_fs::StreamingInstall;
use std::{
    fs,
    os::unix::fs::{symlink, MetadataExt},
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "ppkg-install-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn meta(index: usize, path: &str, kind: TarType, target: &str, size: u64) -> TarMeta {
    TarMeta {
        index,
        path: path.into(),
        kind,
        mode: 0o644,
        size,
        link_target: target.into(),
    }
}
#[test]
fn real_links_replacement_and_modes() {
    let root = Scratch::new();
    fs::write(root.0.join("file"), "old longer content").unwrap();
    let entries = [
        meta(0, "file", TarType::Regular, "", 3),
        meta(1, "sym", TarType::Symlink, "file", 0),
        meta(2, "hard", TarType::Hardlink, "file", 0),
    ];
    let mut install = StreamingInstall::prepare(&plan_install_meta(&entries), &root.0).unwrap();
    install.accept_entry(&entries[0]).unwrap();
    install.accept_chunk(b"new").unwrap();
    install.accept_entry(&entries[1]).unwrap();
    install.accept_entry(&entries[2]).unwrap();
    assert_eq!(install.finish().unwrap(), 3);
    assert_eq!(fs::read(root.0.join("file")).unwrap(), b"new");
    assert_eq!(
        fs::metadata(root.0.join("file")).unwrap().mode() & 0o7777,
        0o644
    );
    assert_eq!(
        fs::read_link(root.0.join("sym")).unwrap(),
        PathBuf::from("file")
    );
    assert_eq!(
        fs::metadata(root.0.join("file")).unwrap().ino(),
        fs::metadata(root.0.join("hard")).unwrap().ino()
    );
}
#[test]
fn debian_root_directory_metadata_does_not_reject_or_change_the_root() {
    let root = Scratch::new();
    let mode = fs::metadata(&root.0).unwrap().mode();
    let entries = [
        meta(0, "./", TarType::Directory, "", 0),
        meta(1, "./usr/bin/probe", TarType::Regular, "", 2),
    ];
    let mut install = StreamingInstall::prepare(&plan_install_meta(&entries), &root.0).unwrap();
    install.accept_entry(&entries[0]).unwrap();
    install.accept_entry(&entries[1]).unwrap();
    install.accept_chunk(b"ok").unwrap();
    assert_eq!(install.finish().unwrap(), 1);
    assert_eq!(fs::read(root.0.join("usr/bin/probe")).unwrap(), b"ok");
    assert_eq!(fs::metadata(&root.0).unwrap().mode(), mode);
    let escaped = [meta(0, "../", TarType::Directory, "", 0)];
    assert!(StreamingInstall::prepare(&plan_install_meta(&escaped), &root.0).is_err());
}
#[test]
fn archive_symlink_descendant_is_refused_before_any_write() {
    let root = Scratch::new();
    let entries = [
        meta(0, "first", TarType::Regular, "", 1),
        meta(1, "escape", TarType::Symlink, "../outside", 0),
        meta(2, "escape/payload", TarType::Regular, "", 1),
    ];
    assert!(StreamingInstall::prepare(&plan_install_meta(&entries), &root.0).is_err());
    assert!(!root.0.join("first").exists());
}
#[test]
fn preexisting_redirect_and_hardlink_symlink_alias_are_refused() {
    let root = Scratch::new();
    let outside = Scratch::new();
    symlink(&outside.0, root.0.join("escape")).unwrap();
    let entries = [meta(0, "escape/payload", TarType::Regular, "", 1)];
    assert!(StreamingInstall::prepare(&plan_install_meta(&entries), &root.0).is_err());
    assert!(!outside.0.join("payload").exists());
    let links = [meta(0, "alias", TarType::Hardlink, "escape", 0)];
    assert!(StreamingInstall::prepare(&plan_install_meta(&links), &root.0).is_err());
}
#[test]
fn pinned_parent_does_not_follow_replacement_symlink() {
    let root = Scratch::new();
    let outside = Scratch::new();
    fs::create_dir(root.0.join("dir")).unwrap();
    let entries = [meta(0, "dir/file", TarType::Regular, "", 3)];
    let mut install = StreamingInstall::prepare(&plan_install_meta(&entries), &root.0).unwrap();
    fs::rename(root.0.join("dir"), root.0.join("old-dir")).unwrap();
    symlink(&outside.0, root.0.join("dir")).unwrap();
    assert!(install.accept_entry(&entries[0]).is_err());
    assert!(!outside.0.join("file").exists());
}
#[test]
fn truncated_member_is_removed() {
    let root = Scratch::new();
    let entry = meta(0, "partial", TarType::Regular, "", 10);
    let mut install =
        StreamingInstall::prepare(&plan_install_meta(&[entry.clone()]), &root.0).unwrap();
    install.accept_entry(&entry).unwrap();
    install.accept_chunk(b"short").unwrap();
    assert!(install.finish().is_err());
    assert!(!root.0.join("partial").exists());
}
#[test]
fn aborted_complete_and_empty_members_are_removed() {
    for size in [0, 4] {
        let root = Scratch::new();
        let entry = meta(0, "uncommitted", TarType::Regular, "", size);
        let mut install =
            StreamingInstall::prepare(&plan_install_meta(&[entry.clone()]), &root.0).unwrap();
        install.accept_entry(&entry).unwrap();
        if size > 0 {
            install.accept_chunk(b"done").unwrap();
        }
        drop(install);
        assert!(!root.0.join("uncommitted").exists());
    }
}
#[test]
fn only_documented_lib64_alias_is_allowed() {
    let root = Scratch::new();
    fs::create_dir_all(root.0.join("usr/lib64")).unwrap();
    symlink("usr/lib64", root.0.join("lib64")).unwrap();
    let entry = meta(0, "lib64/file", TarType::Regular, "", 2);
    let mut install =
        StreamingInstall::prepare(&plan_install_meta(&[entry.clone()]), &root.0).unwrap();
    install.accept_entry(&entry).unwrap();
    install.accept_chunk(b"ok").unwrap();
    install.finish().unwrap();
    assert_eq!(fs::read(root.0.join("usr/lib64/file")).unwrap(), b"ok");
}
