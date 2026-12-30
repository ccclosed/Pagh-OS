use std::env;
use std::fs::File;
use std::io::{self, IsTerminal, Write};
use std::os::fd::FromRawFd;

use pagh_sh::input::{read_command, Input};
use pagh_sh::shell::{Control, Shell};

const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/mnt/usr/local/bin:/mnt/usr/bin:/mnt/bin";

fn main() {
    std::process::exit(i32::from(run()));
}

fn run() -> u8 {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args.len() == 1 && args[0] == "--help" {
        println!(
            "Usage: pagh-sh [-c COMMAND | --help | --version]\n\
             A separate userspace shell; does not replace the boot console.\n\
             Builtins: cd [DIR], pwd, exit [STATUS], help.\n\
             One foreground command; no pipes, redirections, expansion or job control."
        );
        return 0;
    }
    if args.len() == 1 && args[0] == "--version" {
        println!("pagh-sh {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    let command = match args.as_slice() {
        [] => None,
        [flag, command] if flag == "-c" => match command.to_str() {
            Some(command) => Some(command),
            None => {
                eprintln!("pagh-sh: -c requires a UTF-8 command");
                return 2;
            }
        },
        _ => {
            eprintln!("pagh-sh: usage: pagh-sh [-c COMMAND | --help | --version]");
            return 2;
        }
    };

    // Не затираем ни заданный PATH, ни явно пустой PATH (он означает cwd).
    // Процесс однопоточный, env меняется до первого spawn.
    if env::var_os("PATH").is_none() {
        env::set_var("PATH", DEFAULT_PATH);
    }
    let mut shell = Shell::default();
    if let Some(command) = command {
        return match shell.run_line(command) {
            Control::Continue => shell.last_status(),
            Control::Exit(status) => status,
        };
    }

    let interactive = io::stdin().is_terminal();
    // SAFETY: shell владеет fd 0 на всё время REPL. File не буферизует read;
    // закрывается только при выходе, после ожидания последнего ребёнка.
    let mut input = unsafe { File::from_raw_fd(0) };
    loop {
        if interactive {
            if write!(io::stdout(), "pagh-sh$ ")
                .and_then(|_| io::stdout().flush())
                .is_err()
            {
                return 1;
            }
        }
        match read_command(&mut input) {
            Ok(Input::Eof) => {
                if interactive {
                    println!();
                }
                return shell.last_status();
            }
            Ok(Input::Line(line)) => match shell.run_line(&line) {
                Control::Continue => {}
                Control::Exit(status) => return status,
            },
            Ok(Input::TooLong) => {
                eprintln!(
                    "pagh-sh: command exceeds {} bytes",
                    pagh_sh::parse::MAX_LINE_BYTES
                );
                shell.record_input_error();
            }
            Ok(Input::InvalidUtf8) => {
                eprintln!("pagh-sh: input is not UTF-8");
                shell.record_input_error();
            }
            Err(error) => {
                eprintln!("pagh-sh: stdin: {error}");
                return 1;
            }
        }
    }
}
