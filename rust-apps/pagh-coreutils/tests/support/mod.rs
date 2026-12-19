use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

pub const COMMANDS: &[&str] = &["ls", "cat", "echo", "mkdir", "touch", "rm", "cp", "mv"];

pub struct Suite {
    pub binary: PathBuf,
    pub shell: Option<PathBuf>,
    pub root: PathBuf,
}

impl Suite {
    pub fn prepare(&self) {
        fs::create_dir(self.root.join("work")).unwrap();
        // В госте symlink(2) ещё нет: ссылки заранее создаёт debugfs на
        // приватном тестовом диске. Проверяем те же ссылки, не копии ELF.
        if self.shell.is_none() {
            fs::create_dir(self.root.join("bin")).unwrap();
            for command in COMMANDS {
                symlink(&self.binary, self.root.join("bin").join(command)).unwrap();
            }
            symlink("work/original", self.root.join("alias")).unwrap();
            symlink("work/dir", self.root.join("alias-dir")).unwrap();
            symlink("work/absent", self.root.join("dangling")).unwrap();
        }
        for command in COMMANDS {
            assert!(fs::symlink_metadata(self.root.join("bin").join(command))
                .unwrap()
                .file_type()
                .is_symlink());
        }
    }

    pub fn run(&self, name: &str, args: &[&str], stdin: Option<&[u8]>) -> Output {
        let mut command = if let Some(shell) = &self.shell {
            let mut command = Command::new(shell);
            let quoted: Vec<_> = std::iter::once(name)
                .chain(args.iter().copied())
                .map(|word| format!("'{}'", word.replace('\'', "'\\''")))
                .collect();
            command.args(["-c", &quoted.join(" ")]);
            command
        } else {
            let mut command = Command::new(self.root.join("bin").join(name));
            command.args(args);
            command
        };
        command
            .current_dir(self.root.join("work"))
            .env("PATH", self.root.join("bin"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        if let Some(input) = stdin {
            child.stdin.take().unwrap().write_all(input).unwrap();
        } else {
            drop(child.stdin.take());
        }
        child.wait_with_output().unwrap()
    }

    pub fn expect(&self, name: &str, args: &[&str], code: i32, output: Option<&[u8]>) {
        let result = self.run(name, args, None);
        assert_eq!(
            result.status.code(),
            Some(code),
            "{name} {args:?}: stdout={:?} stderr={:?}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        if let Some(output) = output {
            assert_eq!(result.stdout, output, "{name} {args:?}");
        }
        if code == 0 {
            assert!(result.stderr.is_empty(), "{name}: {:?}", result.stderr);
        } else {
            assert!(
                !result.stderr.is_empty(),
                "{name}: error must have a diagnostic"
            );
        }
    }

    pub fn suite(&self) {
        self.prepare();
        let work = self.root.join("work");
        self.expect(
            "echo",
            &["hello world", "", "кириллица"],
            0,
            Some("hello world  кириллица\n".as_bytes()),
        );
        self.expect("echo", &["-n", "a", "b"], 0, Some(b"a b"));
        self.expect("echo", &["-e", "a\\nb"], 0, Some(b"-e a\\nb\n"));
        let input = b"stdin\0binary\xff\n";
        let cat = self.run("cat", &[], Some(input));
        assert!(cat.status.success());
        assert_eq!(cat.stdout, input);
        assert!(cat.stderr.is_empty());
        self.expect("mkdir", &["-p", "dir/nested", "space dir"], 0, Some(b""));
        assert!(work.join("dir/nested").is_dir());
        self.expect("mkdir", &["space dir"], 1, None);
        self.expect("touch", &["empty"], 0, Some(b""));
        assert_eq!(fs::read(work.join("empty")).unwrap(), b"");
        fs::write(work.join(".hidden"), b"secret").unwrap();
        fs::write(work.join("original"), input).unwrap();
        if self.shell.is_some() {
            // Pagh пока не реализует utimensat/futimesat. Не ослабляем тест до
            // произвольного отказа: именно ENOSYS, без ложного статуса успеха.
            let result = self.run("touch", &["original"], None);
            assert_eq!(result.status.code(), Some(1));
            assert!(result.stdout.is_empty());
            assert!(String::from_utf8_lossy(&result.stderr).contains("(os error 38)"));
            println!("COREUTILS touch-existing ENOSYS PASS");
        } else {
            let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(3600);
            fs::File::open(work.join("original"))
                .unwrap()
                .set_times(fs::FileTimes::new().set_accessed(old).set_modified(old))
                .unwrap();
            self.expect("touch", &["original"], 0, Some(b""));
            let metadata = fs::metadata(work.join("original")).unwrap();
            assert!(metadata.accessed().unwrap() > old);
            assert!(metadata.modified().unwrap() > old);
        }
        assert_eq!(fs::read(work.join("original")).unwrap(), input);
        self.expect("cat", &["missing", "original"], 1, Some(input));
        self.expect("cat", &["original", "original"], 0, Some(&input.repeat(2)));
        self.expect("cp", &["original", "copied"], 0, Some(b""));
        assert_eq!(fs::read(work.join("copied")).unwrap(), input);
        fs::write(work.join("copied"), vec![42; 9000]).unwrap();
        self.expect("cp", &["original", "copied"], 0, Some(b""));
        assert_eq!(fs::read(work.join("copied")).unwrap(), input);
        // Same path and a spelling alias must not truncate the source.
        self.expect("cp", &["original", "./original"], 2, None);
        assert_eq!(fs::read(work.join("original")).unwrap(), input);
        self.expect("cp", &["original", "dir"], 0, Some(b""));
        assert_eq!(fs::read(work.join("dir/original")).unwrap(), input);
        // More than one copy buffer, not just small text files.
        let large: Vec<u8> = (0..20_000).map(|i| (i % 251) as u8).collect();
        fs::write(work.join("large"), &large).unwrap();
        self.expect("cp", &["large", "large-copy"], 0, Some(b""));
        assert_eq!(fs::read(work.join("large-copy")).unwrap(), large);
        self.expect("mv", &["copied", "renamed"], 0, Some(b""));
        assert!(!work.join("copied").exists());
        assert_eq!(fs::read(work.join("renamed")).unwrap(), input);
        self.expect("mv", &["renamed", "space dir"], 0, Some(b""));
        assert_eq!(fs::read(work.join("space dir/renamed")).unwrap(), input);
        let listing = self.run("ls", &[], None);
        assert!(listing.status.success());
        assert!(listing.stderr.is_empty());
        assert!(!listing.stdout.windows(7).any(|w| w == b".hidden"));
        assert!(listing.stdout.windows(9).any(|w| w == b"original\n"));
        let listing = self.run("ls", &["-a"], None);
        assert!(listing.status.success());
        assert!(listing.stdout.starts_with(b".\n..\n"));
        assert!(listing.stdout.windows(8).any(|w| w == b".hidden\n"));
        self.expect("rm", &["space dir"], 1, None);
        assert!(work.join("space dir").is_dir());
        self.expect("rm", &["missing", "empty"], 1, None);
        assert!(!work.join("empty").exists());
        self.expect("rm", &["-f", "missing"], 0, Some(b""));
        self.expect("mkdir", &["-r", "must-not-exist"], 2, None);
        assert!(!work.join("must-not-exist").exists());
        self.expect("touch", &["--", "-dash"], 0, Some(b""));
        self.expect("rm", &["--", "-dash"], 0, Some(b""));
        self.expect("cp", &["original"], 2, None);
        self.expect("cp", &["dir", "not-copied"], 2, None);
        assert!(!work.join("not-copied").exists());
        self.expect("cat", &["dir"], 1, None);
        // Ссылки никогда не превращают cp в запись по неожиданной цели.
        self.expect("cp", &["original", "../alias"], 2, None);
        self.expect("cp", &["../alias", "no-alias-copy"], 2, None);
        for command in ["cp", "mv"] {
            self.expect(command, &["original", "../alias-dir"], 2, None);
            self.expect(command, &["original", "../dangling"], 2, None);
            self.expect(command, &["../alias", "no-alias-copy"], 2, None);
        }
        assert!(!work.join("no-alias-copy").exists());
        assert!(!work.join("absent").exists());
        assert_eq!(fs::read(work.join("original")).unwrap(), input);
        self.expect("rm", &["../alias"], 0, Some(b""));
        assert!(work.join("original").exists());
        self.expect("mv", &["original", "./original"], 2, None);
        assert_eq!(fs::read(work.join("original")).unwrap(), input);
        self.expect("cp", &["original", "absent/target"], 1, None);
        self.expect("rm", &[], 2, None);
        self.expect("rm", &["-f"], 0, Some(b""));
        self.expect("ls", &["-z"], 2, None);
        self.expect("cat", &["-"], 0, Some(b""));
        let direct = Command::new(&self.binary)
            .args(["echo", "direct"])
            .output()
            .unwrap();
        assert!(direct.status.success());
        assert_eq!(direct.stdout, b"direct\n");
    }
}

#[allow(dead_code)] // Host-only: the guest uses fixtures on a private image.
pub fn scratch(parent: &Path) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    // create_dir, не create_dir_all: коллизия или чужой путь не перезаписывается.
    let path = parent.join(format!(
        "pagh-coreutils-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    fs::create_dir(&path).unwrap();
    path
}

#[allow(dead_code)] // Used by the guest example, not the host integration test.
pub fn binary_path() -> PathBuf {
    std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.file_name() == Some(OsStr::new("pagh-coreutils")))
        .expect("pass absolute path to pagh-coreutils")
}
