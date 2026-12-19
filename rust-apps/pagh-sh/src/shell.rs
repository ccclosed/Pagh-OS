//! Только foreground-команда: spawn через std, затем обязательный wait.
//!
//! Здесь нет ручного fork и Rust-кода между fork/exec; этот контракт принадлежит
//! реализации `std::process::Command`. Стандартные fd, окружение, cwd и credentials
//! наследуются обычным способом. Пайпы, фоновые jobs и смена process group — не MVP.

use std::env;
use std::io::{self, Write};
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitStatus, Stdio};

use crate::parse;

#[derive(Debug, Eq, PartialEq)]
pub enum Control {
    Continue,
    Exit(u8),
}

#[derive(Default)]
pub struct Shell {
    last_status: u8,
}

impl Shell {
    pub fn last_status(&self) -> u8 {
        self.last_status
    }

    pub fn record_input_error(&mut self) {
        self.last_status = 2;
    }

    pub fn run_line(&mut self, line: &str) -> Control {
        let args = match parse::parse(line) {
            Ok(args) => args,
            Err(error) => {
                eprintln!("pagh-sh: {error}");
                self.last_status = 2;
                return Control::Continue;
            }
        };
        let Some(command) = args.first() else {
            return Control::Continue;
        };
        self.last_status = match command.as_str() {
            "exit" => return self.exit(&args[1..]),
            "cd" => cd(&args[1..]),
            "pwd" => pwd(&args[1..]),
            "help" => {
                if args.len() != 1 {
                    eprintln!("pagh-sh: usage: help");
                    2
                } else {
                    let _ = writeln!(
                        io::stdout(),
                        "pagh-sh: cd [DIR], pwd, exit [STATUS], help\n\
                         Other commands run through PATH, one foreground process at a time.\n\
                         No pipes, redirections, expansion or job control in this MVP."
                    );
                    0
                }
            }
            _ => match spawn_and_wait(&args) {
                Ok(status) => status,
                Err(()) => return Control::Exit(125),
            },
        };
        Control::Continue
    }

    /// Некорректный exit не создаёт дочерний процесс; статус как у shell — modulo 256.
    fn exit(&mut self, args: &[String]) -> Control {
        if args.len() > 1 {
            eprintln!("pagh-sh: exit: too many arguments");
            self.last_status = 2;
            return Control::Continue;
        }
        let status = match args.first() {
            None => self.last_status,
            Some(value) => match value.parse::<i64>() {
                Ok(value) => value.rem_euclid(256) as u8,
                Err(_) => {
                    eprintln!("pagh-sh: exit: numeric status required");
                    2
                }
            },
        };
        Control::Exit(status)
    }
}

fn cd(args: &[String]) -> u8 {
    if args.len() > 1 || args.first().is_some_and(|s| s == "-") {
        eprintln!("pagh-sh: usage: cd [DIR] (cd - is not supported)");
        return 2;
    }
    let target = match args.first() {
        Some(path) => path.into(),
        None => match env::var_os("HOME") {
            Some(home) => home,
            None => {
                eprintln!("pagh-sh: cd: HOME is not set");
                return 1;
            }
        },
    };
    match env::set_current_dir(&target) {
        Ok(()) => {
            // Shell однопоточный; окружение меняется только между spawn/wait.
            if let Ok(cwd) = env::current_dir() {
                env::set_var("PWD", cwd);
            } else {
                env::remove_var("PWD");
            }
            0
        }
        Err(error) => {
            eprintln!("pagh-sh: cd: {}: {error}", target.to_string_lossy());
            1
        }
    }
}

fn pwd(args: &[String]) -> u8 {
    if !args.is_empty() {
        eprintln!("pagh-sh: usage: pwd");
        return 2;
    }
    match env::current_dir() {
        Ok(cwd) => u8::from(writeln!(io::stdout(), "{}", cwd.display()).is_err()),
        Err(error) => {
            eprintln!("pagh-sh: pwd: {error}");
            1
        }
    }
}

/// Command различает отказ exec и успешный запуск программы с exit(127).
/// В обоих случаях возвращаемся только в родительский shell, не в копию REPL.
fn spawn_and_wait(args: &[String]) -> Result<u8, ()> {
    let mut child = match Command::new(&args[0])
        .args(&args[1..])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            eprintln!("pagh-sh: {}: {error}", args[0]);
            return Ok(if error.kind() == io::ErrorKind::NotFound {
                127
            } else {
                126
            });
        }
    };
    loop {
        match child.wait() {
            Ok(status) => return Ok(exit_status(status)),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                // Нельзя продолжать новые spawn, потеряв учёт живого ребёнка.
                eprintln!("pagh-sh: wait for {}: {error}", child.id());
                return Err(());
            }
        }
    }
}

fn exit_status(status: ExitStatus) -> u8 {
    match status.code() {
        Some(code) => code.rem_euclid(256) as u8,
        None => (128 + status.signal().unwrap_or(0)).min(255) as u8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_lines_keep_last_status_and_parse_errors_set_two() {
        let mut shell = Shell::default();
        assert_eq!(shell.run_line("bad | command"), Control::Continue);
        assert_eq!(shell.last_status(), 2);
        assert_eq!(shell.run_line("# comment"), Control::Continue);
        assert_eq!(shell.last_status(), 2);
        assert_eq!(shell.run_line("exit"), Control::Exit(2));
    }

    #[test]
    fn exit_codes_wrap_and_extra_arguments_do_not_exit() {
        let mut shell = Shell::default();
        assert_eq!(shell.run_line("exit -1"), Control::Exit(255));
        assert_eq!(shell.run_line("exit 256"), Control::Exit(0));
        assert_eq!(shell.run_line("exit bad"), Control::Exit(2));
        assert_eq!(shell.run_line("exit 0 1"), Control::Continue);
        assert_eq!(shell.last_status(), 2);
    }

    #[test]
    fn every_spawn_and_exec_failure_leaves_no_child_to_reap() {
        unsafe extern "C" {
            fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
        }
        // Остальные unit-тесты этого процесса детей не запускают; интеграционные
        // тесты cargo исполняет отдельным процессом. Проверяем именно родителя.
        let mut shell = Shell::default();
        for _ in 0..8 {
            for (line, expected) in [
                ("/bin/sh -c 'exit 7'", 7),
                ("/no/such/pagh-sh-command", 127),
                ("/", 126),
            ] {
                assert_eq!(shell.run_line(line), Control::Continue);
                assert_eq!(shell.last_status(), expected);
                let mut status = 0;
                // SAFETY: status — живой i32; WNOHANG=1 не блокирует. pid=-1
                // спрашивает детей текущего процесса, не чужой shell из теста.
                assert_eq!(unsafe { waitpid(-1, &mut status, 1) }, -1);
                // Linux ECHILD = 10, а не просто отсутствие готового zombie (0).
                assert_eq!(io::Error::last_os_error().raw_os_error(), Some(10));
            }
        }
    }
}
