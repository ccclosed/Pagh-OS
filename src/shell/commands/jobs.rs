//! Запуск Linux-программ, пайплайны и управление заданиями.

use super::{resolve_arg, shell_println, ShellCtx};
use alloc::{format, string::String, vec::Vec};

/// Дождаться foreground-задания, превращая ^C/^Z в SIGINT/SIGTSTP.
fn foreground_wait(pid: u64, pgid: u64, members: &[u64]) {
    use crate::arch::x86_64::linux::signal::send_signal_to_pgid_all;
    use crate::arch::x86_64::linux::signal_frame::{SIGINT, SIGTSTP};

    // Всё состояние — ЭТОЙ консольной сессии: её foreground-группа, её защёлки,
    let session = crate::drivers::session::current();
    crate::shell::keys::clear_ctrl_latches();
    crate::drivers::ps2_kbd::set_ctrl_c(session, false);
    crate::drivers::ps2_kbd::set_ctrl_z(session, false);
    crate::drivers::ps2_kbd::set_fg_pid(session, pid);
    // Задание владеет терминалом, пока выполняется (также ставится `lxrun`
    crate::drivers::tty::set_foreground_pgid_for(session, pgid);
    let mut parked = false;
    // Лидер часто выходит первым (например, printf | bash). Ждём каждую
    // запущенную стадию, но не её произвольных фоновых потомков.
    while !parked
        && members
            .iter()
            .copied()
            .any(crate::task::compat::compat_exists)
    {
        // Клавиатура, которую держит клиент окна, адресована ОКНУ, а не этой
        let foreign_keys = crate::drivers::vtinput::client_active()
            && session == crate::drivers::session_route::BOOT_SESSION;
        if foreign_keys || crate::task::compat::compat_is_raw(pid) {
            let _ = crate::shell::keys::take_ctrl_c_latch();
            let _ = crate::shell::keys::take_ctrl_z_latch();
            let _ = crate::drivers::ps2_kbd::take_ctrl_c(session);
            let _ = crate::drivers::ps2_kbd::take_ctrl_z(session);
            crate::task::scheduler::yield_current();
            continue;
        }
        let stopped =
            crate::shell::keys::take_ctrl_z_latch() | crate::drivers::ps2_kbd::take_ctrl_z(session);
        if stopped {
            // Остановить foreground-группу ТЕРМИНАЛА. Записанный pid — лишь
            let target = crate::drivers::tty::foreground_pgid_for(session);
            match send_signal_to_pgid_all(target, SIGTSTP) {
                Ok(()) => {
                    shell_println("^Z");
                    // `^Z` мог быть набран уже после того, как сигнал от
                    crate::shell::jobs::set_stopped(pid, true);
                    parked = true;
                }
                Err(_) => shell_println("^Z: no live foreground job"),
            }
        }
        let pressed =
            crate::shell::keys::take_ctrl_c_latch() | crate::drivers::ps2_kbd::take_ctrl_c(session);
        if pressed {
            // ^C — тоже сигнал терминала: SIGINT идёт foreground-группе.
            shell_println("^C");
            if send_signal_to_pgid_all(crate::drivers::tty::foreground_pgid_for(session), SIGINT)
                .is_err()
            {
                let _ = crate::arch::x86_64::linux::signal::send_signal(pid, SIGINT);
            }
        }
        crate::task::scheduler::yield_current();
    }
    crate::drivers::ps2_kbd::set_fg_pid(session, 0);
    // Задание закончило с экраном: продолжить shell ниже его последней строки,
    crate::drivers::vt::cursor_to_console();
    if !parked {
        // Задание вышло: забыть его. Припаркованное задание остаётся в таблице
        crate::shell::jobs::remove(pid);
        // CompatState::new публикует статус процессов kernel-shell под ppid 1.
        for &member in members {
            if let Some((_, code)) = crate::task::compat::reap_child(1, member as i64) {
                if members.len() > 1 {
                    crate::info!("[pipeline] pid={} exit={}", member, code);
                }
            }
        }
    }
    // Вернуть терминал shell. Остановленное задание возобновляет `fg`,
    crate::drivers::tty::restore_shell_foreground_for(session);
}

/// `jobs`: перечислить запомненные задания.
pub(in crate::shell) fn cmd_jobs(_ctx: &mut ShellCtx, _args: &[&str]) {
    let jobs = crate::shell::jobs::snapshot();
    if jobs.is_empty() {
        shell_println("jobs: none");
        return;
    }
    for (index, (pid, pgid, command, stopped)) in jobs.iter().enumerate() {
        shell_println(&format!(
            "[{}] {} pid={} pgid={} {}",
            index + 1,
            if *stopped { "Stopped" } else { "Running" },
            pid,
            pgid,
            command
        ));
    }
}

/// `bg`: возобновить самое свежее остановленное задание в фоне.
pub(in crate::shell) fn cmd_bg(_ctx: &mut ShellCtx, _args: &[&str]) {
    // Таблица заданий и терминал — текущей консольной сессии.
    let Some((pid, pgid, command, _)) = crate::shell::jobs::last() else {
        shell_println("bg: no jobs");
        return;
    };
    // Возобновляются все thread groups задания (групповая остановка — на thread
    let _ = crate::arch::x86_64::linux::signal::send_signal_to_pgid_all(
        pgid,
        crate::arch::x86_64::linux::signal_frame::SIGCONT,
    );
    crate::shell::jobs::set_stopped(pid, false);
    shell_println(&format!("bg: [{}] {}", pid, command));
}

/// `fg`: возобновить самое свежее остановленное задание и дождаться его.
pub(in crate::shell) fn cmd_fg(_ctx: &mut ShellCtx, _args: &[&str]) {
    let Some((pid, pgid, command, members)) = crate::shell::jobs::last() else {
        shell_println("fg: no jobs");
        return;
    };
    // Отдать терминал заданию ДО его возобновления: задание, пишущее сразу после
    let session = crate::drivers::session::current();
    crate::drivers::tty::set_foreground_pgid_for(session, pgid);
    let _ = crate::arch::x86_64::linux::signal::send_signal_to_pgid_all(
        pgid,
        crate::arch::x86_64::linux::signal_frame::SIGCONT,
    );
    crate::shell::jobs::set_stopped(pid, false);
    shell_println(&format!("fg: [{}] {}", pid, command));
    foreground_wait(pid, pgid, &members);
}

/// Окружение, с которым `lxrun` запускает Linux-программу.
fn lxrun_env() -> [&'static [u8]; 13] {
    [
        b"TERM=xterm",
        // Terminfo-база Debian (`ncurses-base`) живёт под /mnt, а ncurses ищет
        b"TERMINFO=/mnt/usr/share/terminfo",
        b"PYTHON_BASIC_REPL=1",
        b"PATH=/mnt/usr/bin",
        b"LD_LIBRARY_PATH=/mnt/usr/lib/x86_64-linux-gnu:/mnt/usr/lib:/mnt/usr/lib64:/mnt/lib64",
        b"PYTHONHOME=/mnt/usr",
        b"PYTHONPATH=/mnt/usr/lib/python3.13:/mnt/usr/lib/python3.16",
        b"RUSTUP_HOME=/mnt/usr/lib/rustlib",
        b"HOME=/mnt/home/user",
        // Git находит remote-хелперы (git-remote-https) через GIT_EXEC_PATH;
        b"GIT_EXEC_PATH=/mnt/usr/lib/git-core",
        b"GIT_TEMPLATE_DIR=/mnt/usr/share/git-core/templates",
        b"GIT_TRACE=1",
        // Nvim не может создать ~/.local/state/nvim/log; заглушить спам
        b"NVIM_LOG_FILE=/dev/null",
    ]
}

/// Значение `PATH` из окружения запуска, если оно задано.
fn env_path<'a>(env: &[&'a [u8]]) -> Option<&'a str> {
    for entry in env {
        if let Some(value) = entry.strip_prefix(b"PATH=") {
            return core::str::from_utf8(value).ok();
        }
    }
    None
}

/// Проверить, что `path` — не каталог и начинается с ELF64-заголовка Linux
/// должен тянуть в память весь образ (несколько МиБ), который всё равно
pub(super) fn is_linux_elf(path: &str) -> bool {
    let Ok(node) = crate::vfs::lookup_path_walk(path, true) else {
        return false;
    };
    if node.is_directory() {
        return false;
    }
    let mut header = [0u8; crate::vfs::elf_classify::HEADER_LEN];
    let mut filled = 0usize;
    while filled < header.len() {
        match node.read(filled as u64, &mut header[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => return false,
        }
    }
    crate::vfs::elf_classify::looks_like_linux_elf(&header[..filled])
}

/// Найти Linux ELF по голому имени в каталогах `dirs` — поиск по PATH в
pub(in crate::shell) fn find_path_program(name: &str, dirs: &[&str]) -> Option<String> {
    for candidate in crate::shell::lxpath::candidates(name, dirs) {
        let abs = resolve_arg(&candidate);
        if is_linux_elf(&abs) {
            return Some(abs);
        }
        if abs != "/mnt" && !abs.starts_with("/mnt/") {
            let mapped = alloc::format!("/mnt{}", abs);
            if is_linux_elf(&mapped) {
                return Some(mapped);
            }
        }
    }
    None
}

/// `lxrun [NAME=value ...] [path|program] [args...]`: запустить Linux-бинарник.
pub(in crate::shell) fn cmd_lxrun(_ctx: &mut ShellCtx, args: &[&str]) {
    let (env, args) = crate::shell::lxpath::launch_env(&lxrun_env(), args);
    if args.is_empty() {
        shell_println("usage: lxrun [NAME=value ...] [path|program] [args...]");
        shell_println("  path     absolute/relative path to a Linux ELF, as before");
        shell_println(&alloc::format!(
            "  program  bare name searched in PATH (default {})",
            crate::shell::lxpath::DEFAULT_PATH
        ));
        return;
    }
    let name = args[0];
    let path = if crate::shell::lxpath::is_bare_name(name) {
        let dirs = crate::shell::lxpath::search_dirs(env_path(&env));
        match find_path_program(name, &dirs) {
            Some(path) => path,
            None => {
                shell_println(&alloc::format!(
                    "lxrun: {}: not found in PATH (searched: {})",
                    name,
                    crate::shell::lxpath::display_dirs(&dirs)
                ));
                return;
            }
        }
    } else {
        // Путь (абсолютный/относительный) — прежнее поведение, без PATH-поиска.
        resolve_arg(name)
    };
    run_lxrun_with_env(&path, args, &env);
}

/// Все стадии — внешние ELF, даже если одноимённая встроенная команда
/// печатает прямо на консоль. Сначала разрешаем имена всей цепочки.
pub(in crate::shell) fn run_pipeline(stages: &crate::shell::pipeline::Pipeline) {
    use crate::task::fd::{FdTable, PipeEndpoint};
    use crate::task::{compat, process, scheduler};

    let mut programs = Vec::with_capacity(stages.len());
    let mut names = Vec::new();
    for words in stages {
        let args: Vec<_> = words.iter().map(String::as_str).collect();
        let (env, argv) = match args.strip_prefix(&["lxrun"]) {
            Some(rest) => crate::shell::lxpath::launch_env(&lxrun_env(), rest),
            None => (lxrun_env().to_vec(), args.as_slice()),
        };
        let Some(&name) = argv.first() else {
            shell_println("pipeline: lxrun needs a program");
            return;
        };
        let path = if crate::shell::lxpath::is_bare_name(name) {
            let dirs = crate::shell::lxpath::search_dirs(env_path(&env));
            let Some(path) = find_path_program(name, &dirs) else {
                shell_println(&format!(
                    "pipeline: {}: external program not found in PATH",
                    name
                ));
                return;
            };
            path
        } else {
            resolve_arg(name)
        };
        names.push(name);
        let argv: Vec<_> = argv.iter().map(|s| s.as_bytes()).collect();
        programs.push((path, argv, env));
    }

    let session = crate::drivers::session::current();
    let creds = crate::shell::identity::current();
    crate::drivers::vt::ensure();
    let mut members = Vec::with_capacity(programs.len());
    // Один CPU. До первого тика каждый процесс должен получить свою таблицу,
    // сессию и общий pgid. Ошибка загрузки отменяет ещё не запущенные задачи.
    let result = crate::arch::cpu::without_interrupts(|| {
        let mut input = None;
        for (i, (path, argv, env)) in programs.iter().enumerate() {
            let (next, output) = if i + 1 < programs.len() {
                let (r, w) = PipeEndpoint::pair(false);
                (Some(r), Some(w))
            } else {
                (None, None)
            };
            let fds = FdTable::with_pipes(input, output);
            let pid = match process::run_linux_binary_with_fds(creds, path, argv, env, fds) {
                Ok(pid) => pid,
                Err(e) => {
                    for &pid in &members {
                        crate::drivers::session::unbind(pid);
                        scheduler::request_exit(pid);
                    }
                    return Err((path, e));
                }
            };
            input = next;
            members.push(pid);
            crate::drivers::session::bind(pid, session);
            compat::set_pgid(pid, members[0]);
            compat::mark_tty_job(pid);
        }
        let leader = members[0];
        crate::drivers::tty::set_foreground_pgid_for(session, leader);
        crate::drivers::ps2_kbd::set_fg_pid(session, leader);
        crate::drivers::vt::cursor_from_console();
        Ok(leader)
    });
    match result {
        Ok(leader) => {
            crate::shell::jobs::record(leader, leader, names.join(" | "), members.clone());
            foreground_wait(leader, leader, &members);
        }
        Err((path, e)) => shell_println(&format!("pipeline: {}: {:?}", path, e)),
    }
}

/// Общий запуск Linux-программы для `lxrun` и shell-fallback'а диспетчера.
pub(in crate::shell) fn run_lxrun(path: &str, args: &[&str]) {
    run_lxrun_with_env(path, args, &lxrun_env());
}

fn run_lxrun_with_env(path: &str, args: &[&str], env: &[&[u8]]) {
    // argv[0] — имя программы как набрано; остальные токены следуют.
    let argv: alloc::vec::Vec<&[u8]> = args.iter().map(|s| s.as_bytes()).collect();

    // Убедиться, что VT-эмулятор существует, чтобы ANSI-вывод nvim рендерился
    crate::drivers::vt::ensure();
    // Спавнить И опубликовать терминальное состояние ребёнка внутри ОДНОЙ
    // прерываниях: он берёт локи framebuffer/serial, ни один не берётся дважды и
    let session = crate::drivers::session::current();
    let result = crate::arch::cpu::without_interrupts(|| {
        let r = crate::task::process::run_linux_binary_as(
            crate::shell::identity::current(),
            &path,
            &argv,
            env,
        );
        if let Ok(pid) = r {
            // Консоль ребёнка — консоль сессии, из которой его запустили:
            crate::drivers::session::bind(pid, session);
            let child_pgid = crate::task::compat::pgid_of(pid).unwrap_or(pid);
            crate::task::compat::mark_tty_job(pid);
            // Терминал и вход этого задания — терминал СВОЕЙ сессии; ставим оба
            crate::drivers::tty::set_foreground_pgid_for(session, child_pgid);
            crate::drivers::ps2_kbd::set_fg_pid(session, pid);
            // Вывод задания идёт через VT, shell — через текстовую консоль: оба
            shell_println(&alloc::format!("lxrun: started Compat_Process pid {}", pid));
            crate::drivers::vt::cursor_from_console();
        }
        r
    });
    match result {
        Ok(pid) => {
            // Ожидание foreground: процесс теперь владеет клавиатурой (его stdin
            let command = args.first().copied().unwrap_or("?").into();
            let child_pgid = crate::task::compat::pgid_of(pid).unwrap_or(pid);
            crate::shell::jobs::record(pid, child_pgid, command, alloc::vec![pid]);
            foreground_wait(pid, child_pgid, &[pid]);
        }
        Err(e) => {
            crate::drivers::ps2_kbd::set_fg_pid(session, 0);
            let detail = match e {
                crate::task::process::RunError::ArgsTooLarge => "argument list too large",
                crate::task::process::RunError::NotFound => "file not found or unreadable",
                crate::task::process::RunError::LoadFailed(c) => c,
                crate::task::process::RunError::StackFailed => "initial stack construction failed",
                crate::task::process::RunError::AccessDenied => {
                    "search permission denied on the path"
                }
            };
            shell_println(&alloc::format!("lxrun: {}: {}", path, detail));
        }
    }
}
