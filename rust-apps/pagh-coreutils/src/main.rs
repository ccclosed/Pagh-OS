use std::ffi::{OsStr, OsString};
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const COMMANDS: &[&str] = &["ls", "cat", "echo", "mkdir", "touch", "rm", "cp", "mv"];

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

// Только перечисленные опции; неизвестная опция — ошибка до изменения файлов.
// `--` позволяет обращаться к именам с начальным дефисом, без преобразования UTF-8.
fn operands<'a>(args: &'a [OsString], allowed: Option<&str>) -> io::Result<(bool, Vec<&'a OsStr>)> {
    let mut enabled = false;
    let mut options = true;
    let mut paths = Vec::new();
    for arg in args {
        if options && arg == "--" {
            options = false;
        } else if options && allowed.is_some_and(|flag| arg == flag) {
            enabled = true;
        } else if options && arg.as_bytes().starts_with(b"-") && arg != "-" {
            return Err(invalid(format!(
                "unsupported option: {}",
                arg.to_string_lossy()
            )));
        } else {
            options = false;
            paths.push(arg.as_os_str());
        }
    }
    Ok((enabled, paths))
}

fn report(command: &str, path: &OsStr, error: io::Error) {
    eprintln!("{command}: {}: {error}", path.to_string_lossy());
}

fn stream(input: &mut impl Read, output: &mut impl Write) -> io::Result<()> {
    let mut buffer = [0u8; 8192];
    loop {
        let len = match input.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if len == 0 {
            return Ok(());
        }
        output.write_all(&buffer[..len])?;
    }
}

fn each(paths: &[&OsStr], mut action: impl FnMut(&Path) -> io::Result<()>, name: &str) -> i32 {
    let mut status = 0;
    for path in paths {
        if let Err(error) = action(Path::new(path)) {
            report(name, path, error);
            status = 1;
        }
    }
    status
}

fn list(path: &Path, all: bool, out: &mut impl Write) -> io::Result<()> {
    if !fs::metadata(path)?.is_dir() {
        out.write_all(path.as_os_str().as_bytes())?;
        return out.write_all(b"\n");
    }
    let mut names = fs::read_dir(path)?
        .map(|entry| entry.map(|e| e.file_name()))
        .collect::<io::Result<Vec<_>>>()?;
    // Байтовый порядок не зависит от locale; выводим по одному имени на строку.
    names.sort();
    if all {
        writeln!(out, ".\n..")?;
    }
    for name in names {
        if all || !name.as_bytes().starts_with(b".") {
            out.write_all(name.as_bytes())?;
            out.write_all(b"\n")?;
        }
    }
    Ok(())
}

fn destination(source: &Path, target: &Path) -> io::Result<PathBuf> {
    // is_dir() разворачивает последнюю ссылку: проверяем сам операнд до
    // добавления basename, иначе ссылка на каталог обходит наш MVP-контракт.
    match fs::symlink_metadata(target) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(invalid("destination must not be a symlink"));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let target = if target.is_dir() {
        target.join(
            source
                .file_name()
                .ok_or_else(|| invalid("invalid source name"))?,
        )
    } else {
        target.to_path_buf()
    };
    let source_meta = fs::symlink_metadata(source)?;
    if !source_meta.is_file() {
        return Err(invalid(
            "only regular source files are supported (no directories/symlinks)",
        ));
    }
    match fs::symlink_metadata(&target) {
        Ok(meta) => {
            if !meta.is_file() {
                return Err(invalid("destination must be a regular file (no symlinks)"));
            }
            if source_meta.dev() == meta.dev() && source_meta.ino() == meta.ino() {
                return Err(invalid("source and destination are the same file"));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(target)
}

fn copy(source: &Path, target: &Path) -> io::Result<()> {
    // Не fs::copy: его оптимизированный путь может требовать copy_file_range.
    // Проверяем inode открытых fd ДО truncate: alias/hardlink не уничтожит источник.
    let mut input = OpenOptions::new()
        .read(true)
        .custom_flags(0x20000 /* O_NOFOLLOW */)
        .open(source)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(0x20000 /* O_NOFOLLOW */)
        .open(target)?;
    let src = input.metadata()?;
    let dst = output.metadata()?;
    if !src.is_file() || !dst.is_file() || (src.dev() == dst.dev() && src.ino() == dst.ino()) {
        return Err(invalid("copy requires two distinct regular files"));
    }
    output.set_len(0)?;
    // Ограниченная память, обычные read/write: работает и без SIMD/syscall fast paths.
    stream(&mut input, &mut output)?;
    output.flush()
}

fn run(name: &str, args: &[OsString]) -> io::Result<i32> {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    if name == "echo" {
        let no_newline = args.first().is_some_and(|arg| arg == "-n");
        for (i, arg) in args[usize::from(no_newline)..].iter().enumerate() {
            if i != 0 {
                out.write_all(b" ")?;
            }
            out.write_all(arg.as_bytes())?;
        }
        if !no_newline {
            out.write_all(b"\n")?;
        }
        out.flush()?;
        return Ok(0);
    }
    let flag = match name {
        "ls" => Some("-a"),
        "mkdir" => Some("-p"),
        "rm" => Some("-f"),
        _ => None,
    };
    let (flag, mut paths) = operands(args, flag)?;
    if name == "ls" && paths.is_empty() {
        paths.push(OsStr::new("."));
    }
    if name == "cat" && paths.is_empty() {
        paths.push(OsStr::new("-"));
    }
    if paths.is_empty() && !(name == "rm" && flag) {
        return Err(invalid("missing operand"));
    }
    let status = match name {
        "ls" => each(&paths, |p| list(p, flag, &mut out), name),
        "cat" => each(
            &paths,
            |p| {
                if p == Path::new("-") {
                    stream(&mut io::stdin().lock(), &mut out)?;
                } else {
                    stream(&mut File::open(p)?, &mut out)?;
                }
                Ok(())
            },
            name,
        ),
        "mkdir" => each(
            &paths,
            |p| {
                if flag {
                    fs::create_dir_all(p)
                } else {
                    fs::create_dir(p)
                }
            },
            name,
        ),
        "touch" => each(
            &paths,
            |p| {
                // Создание работает без timestamp-сисколла. Существующий файл
                // требует futimens/utimensat: ENOSYS не скрывается как успех.
                match OpenOptions::new().write(true).create_new(true).open(p) {
                    Ok(_) => Ok(()),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        let now = SystemTime::now();
                        OpenOptions::new()
                            .write(true)
                            .open(p)?
                            .set_times(FileTimes::new().set_accessed(now).set_modified(now))
                    }
                    Err(e) => Err(e),
                }
            },
            name,
        ),
        "rm" => each(
            &paths,
            |p| match fs::remove_file(p) {
                Err(e) if flag && e.kind() == io::ErrorKind::NotFound => Ok(()),
                result => result,
            },
            name,
        ),
        "cp" | "mv" => {
            if paths.len() != 2 {
                return Err(invalid("expected SOURCE DEST (exactly two operands)"));
            }
            let source = Path::new(paths[0]);
            let target = destination(source, Path::new(paths[1]))?;
            if name == "cp" {
                copy(source, &target)?;
            } else {
                // EXDEV — честная ошибка; небезопасного copy+unlink fallback нет.
                fs::rename(source, target)?;
            }
            0
        }
        _ => return Err(invalid("unknown command")),
    };
    out.flush()?;
    Ok(status)
}

fn main() {
    let mut args: Vec<OsString> = std::env::args_os().collect();
    let invoked = Path::new(&args[0]).file_name().and_then(OsStr::to_str);
    let name = if invoked.is_some_and(|name| COMMANDS.contains(&name)) {
        invoked.unwrap().to_owned()
    } else if args.len() >= 2 {
        args.remove(1).to_string_lossy().into_owned()
    } else {
        eprintln!(
            "usage: pagh-coreutils COMMAND [ARG…]\ncommands: {}",
            COMMANDS.join(" ")
        );
        std::process::exit(2);
    };
    if !COMMANDS.contains(&name.as_str()) {
        eprintln!("pagh-coreutils: unknown command: {name}");
        std::process::exit(2);
    }
    let status = match run(&name, &args[1..]) {
        Ok(status) => status,
        Err(error) => {
            let status = if error.kind() == io::ErrorKind::InvalidInput {
                2
            } else {
                1
            };
            eprintln!("{name}: {error}");
            status
        }
    };
    std::process::exit(status);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_stop_at_double_dash_or_first_operand() {
        for words in [["-f", "--", "-other"], ["-f", "file", "-other"]] {
            let args = words.map(OsString::from);
            let (flag, paths) = operands(&args, Some("-f")).unwrap();
            assert!(flag);
            assert_eq!(paths.last(), Some(&OsStr::new("-other")));
        }
        let args = [OsString::from("-")];
        assert_eq!(operands(&args, None).unwrap().1, [OsStr::new("-")]);
    }

    #[test]
    fn unknown_options_are_rejected_before_returning_any_operands() {
        let args = ["-f", "-r", "file"].map(OsString::from);
        assert_eq!(
            operands(&args, Some("-f")).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn stream_retries_interrupted_reads_and_handles_short_writes() {
        struct InterruptedOnce<'a> {
            data: &'a [u8],
            interrupted: bool,
        }
        impl Read for InterruptedOnce<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if !self.interrupted {
                    self.interrupted = true;
                    return Err(io::ErrorKind::Interrupted.into());
                }
                self.data.read(buf)
            }
        }
        struct ShortWriter(Vec<u8>);
        impl Write for ShortWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let len = buf.len().min(3);
                self.0.extend_from_slice(&buf[..len]);
                Ok(len)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let data: Vec<_> = (0..20_000).map(|i| (i % 256) as u8).collect();
        let mut input = InterruptedOnce {
            data: &data,
            interrupted: false,
        };
        let mut output = ShortWriter(Vec::new());
        stream(&mut input, &mut output).unwrap();
        assert_eq!(output.0, data);
    }

    #[test]
    fn stream_does_not_swallow_output_failures() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        assert_eq!(
            stream(&mut &b"data"[..], &mut Broken).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }
}
