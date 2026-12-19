#[path = "../tests/support/mod.rs"]
mod support;

fn main() {
    let suite = support::Suite {
        binary: support::binary_path(),
        shell: Some(std::path::PathBuf::from("/mnt/pagh-sh")),
        root: std::path::PathBuf::from("/mnt/coreutils-fixtures"),
    };
    suite.suite();
    println!("COREUTILS suite PASS");
}
