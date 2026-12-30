//! Host-регрессии запускают настоящий shell-процесс, не мок spawn/wait.
use std::fs;
use std::io::Write;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

fn shell() -> Command {
    Command::new(env!("CARGO_BIN_EXE_pagh-sh"))
}

fn run_line(line: &str) -> Output {
    shell().args(["-c", line]).output().unwrap()
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "pagh-sh-test-{}-{}",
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

#[test]
fn path_lookup_empty_path_component_and_explicit_relative_path() {
    let scratch = Scratch::new();
    symlink("/bin/sh", scratch.0.join("runme")).unwrap();
    let output = shell()
        .env("PATH", &scratch.0)
        .args(["-c", "runme -c 'exit 23'"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(23));

    for path in ["", ":/no/such/path", "/no/such/path:"] {
        let output = shell()
            .current_dir(&scratch.0)
            .env("PATH", path)
            .args(["-c", "runme -c 'exit 14'"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(14));
    }
    let output = shell()
        .current_dir(&scratch.0)
        .env("PATH", "/no/such/path")
        .args(["-c", "./runme -c 'exit 17'"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(17));
}

#[test]
fn missing_and_nonexecutable_programs_have_distinct_statuses() {
    assert_eq!(
        run_line("/no/such/pagh-sh-command").status.code(),
        Some(127)
    );
    let scratch = Scratch::new();
    let file = scratch.0.join("noexec");
    fs::write(&file, b"not executable\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    let output = shell().arg("-c").arg(file).output().unwrap();
    assert_eq!(output.status.code(), Some(126));
}

#[test]
fn exit_signal_and_inherited_output() {
    assert_eq!(run_line("sh -c 'exit 37'").status.code(), Some(37));
    assert_eq!(run_line("sh -c 'kill -TERM $$'").status.code(), Some(143));
    let output = run_line("sh -c 'printf out; printf err >&2'");
    assert!(output.status.success());
    assert_eq!(output.stdout, b"out");
    assert_eq!(output.stderr, b"err");
}

fn run_input(input: &[u8]) -> Output {
    let mut child = shell()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn repl_does_not_read_ahead_into_the_childs_stdin() {
    let output = run_input(b"sh -c 'read word; echo child:$word'\npayload\nexit\n");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"child:payload\n");
    assert!(output.stderr.is_empty(), "{output:?}");
}

#[test]
fn exec_failure_does_not_create_an_extra_repl_and_next_command_still_runs() {
    let mut input = Vec::new();
    for _ in 0..16 {
        input.extend_from_slice(b"/no/such/pagh-sh-command\n");
        input.extend_from_slice(b"sh -c 'printf waited\\\\n'\n");
    }
    input.extend_from_slice(b"exit\n");
    let output = run_input(&input);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "waited\n".repeat(16)
    );
    assert_eq!(
        String::from_utf8(output.stderr)
            .unwrap()
            .matches("pagh-sh:")
            .count(),
        16
    );
}

#[test]
fn cd_changes_the_parent_cwd_and_is_inherited_by_the_child() {
    let scratch = Scratch::new();
    let input = format!("cd '{}'\nsh -c 'pwd'\nexit\n", scratch.0.display());
    let output = run_input(input.as_bytes());
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        scratch.0.to_str().unwrap()
    );
}

#[test]
fn unsupported_syntax_never_executes_the_prefix() {
    let output = run_line("sh -c 'echo MUST_NOT_RUN' | cat");
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert_eq!(run_line("exit -1").status.code(), Some(255));
}
