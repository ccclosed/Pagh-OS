mod support;

#[test]
fn commands_through_argv0_and_multicall_dispatch() {
    let root = support::scratch(&std::env::temp_dir());
    let suite = support::Suite {
        binary: std::path::PathBuf::from(env!("CARGO_BIN_EXE_pagh-coreutils")),
        shell: None,
        root: root.clone(),
    };
    suite.suite();
    // Only the unique scratch directory created by this test is removed.
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn copy_hardlink_alias_preserves_source_and_touch_preserves_contents() {
    use std::process::Command;
    let root = support::scratch(&std::env::temp_dir().join("."));
    let source = root.join("source");
    std::fs::write(&source, b"do not truncate").unwrap();
    let alias = root.join("alias");
    std::fs::hard_link(&source, &alias).unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_pagh-coreutils"))
        .arg("cp")
        .arg(&source)
        .arg(&alias)
        .output()
        .unwrap();
    assert!(!status.status.success());
    assert_eq!(std::fs::read(&source).unwrap(), b"do not truncate");
    let status = Command::new(env!("CARGO_BIN_EXE_pagh-coreutils"))
        .arg("touch")
        .arg(&source)
        .output()
        .unwrap();
    assert!(status.status.success());
    assert_eq!(std::fs::read(&source).unwrap(), b"do not truncate");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn filenames_do_not_require_utf8() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::process::Command;
    let root = support::scratch(&std::env::temp_dir());
    let name = OsStr::from_bytes(b"raw-\xff");
    let run = |command| {
        Command::new(env!("CARGO_BIN_EXE_pagh-coreutils"))
            .current_dir(&root)
            .arg(command)
            .arg(name)
            .output()
            .unwrap()
    };
    assert!(run("touch").status.success());
    let listed = run("ls");
    assert!(listed.status.success());
    assert_eq!(listed.stdout, b"raw-\xff\n");
    assert!(run("rm").status.success());
    assert!(!root.join(name).exists());
    std::fs::remove_dir_all(root).unwrap();
}
