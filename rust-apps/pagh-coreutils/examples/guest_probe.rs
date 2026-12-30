#[path = "../tests/support/mod.rs"]
mod support;

fn main() {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--abort")) {
        std::process::abort();
    }
    // Pagh пока кодирует фатальные сигналы в wait4 как exit(128 + sig).
    let status = std::process::Command::new("/mnt/coreutils_probe")
        .arg("--abort")
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(134));
    println!("COREUTILS musl abort PASS");
    let suite = support::Suite {
        binary: support::binary_path(),
        shell: Some(std::path::PathBuf::from("/mnt/pagh-sh")),
        root: std::path::PathBuf::from("/mnt/coreutils-fixtures"),
    };
    suite.suite();
    println!("COREUTILS suite PASS");
}
