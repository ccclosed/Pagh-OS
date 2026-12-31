//! Обработчики команд (`help`, `clear`, `echo`, ...), построенные на реестре.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::getopt::{self, Item as GetoptItem, OptSpec};
use super::identity;
use super::registry::ShellCtx;

mod files;
pub(super) use files::{
    cmd_cat, cmd_cd, cmd_chmod, cmd_chown, cmd_cp, cmd_fscrash, cmd_ls, cmd_mkdir, cmd_mv, cmd_pwd,
    cmd_rm, cmd_stat, cmd_sync, cmd_touch, cmd_tree, cmd_write,
};
mod accounts;
pub(super) use accounts::{cmd_groups, cmd_id, cmd_login, cmd_passwd, cmd_su, cmd_whoami};
mod network;
pub(super) use network::{cmd_ifconfig, cmd_nc, cmd_ping};
mod jobs;
pub(super) use jobs::{
    cmd_bg, cmd_fg, cmd_jobs, cmd_lxrun, find_path_program, run_lxrun, run_pipeline,
};
mod packages;
pub(super) use packages::{cmd_apt, cmd_pkg};
mod system;
pub(super) use system::{
    cmd_df, cmd_disk, cmd_free, cmd_mount, cmd_pci, cmd_ps, cmd_umount, cmd_usb,
};

/// Напечатать строку в serial и framebuffer, соблюдая двойное соглашение shell
pub(super) fn shell_println(text: &str) {
    crate::kprintln!("{}", text);
    crate::fb_println!("{}", text);
}

/// Напечатать сырые байты как текст в serial и framebuffer. Валидный UTF-8
/// panic-free.
pub(super) fn shell_print_bytes(bytes: &[u8]) {
    let mut start = 0;
    while start < bytes.len() {
        match core::str::from_utf8(&bytes[start..]) {
            Ok(s) => {
                crate::kprint!("{}", s);
                crate::fb_print!("{}", s);
                break;
            }
            Err(e) => {
                let valid = e.valid_up_to();
                if valid > 0 {
                    // SAFETY: bytes[start..start+valid] is validated UTF-8.
                    let s = unsafe { core::str::from_utf8_unchecked(&bytes[start..start + valid]) };
                    crate::kprint!("{}", s);
                    crate::fb_print!("{}", s);
                }
                // На невалидный байт вывести replacement-символ и пропустить его.
                crate::kprint!("\u{FFFD}");
                crate::fb_print!("\u{FFFD}");
                start += valid + 1;
            }
        }
    }
}

/// Разрешить путь пользователя относительно текущего рабочего каталога shell,
pub(super) fn resolve_arg(arg: &str) -> String {
    super::path::resolve(&super::path::cwd(), arg)
}

/// `help` (R6.2/6.3/6.4): без аргумента перечислить все зарегистрированные
pub(super) fn cmd_help(_ctx: &mut ShellCtx, args: &[&str]) {
    if args.is_empty() {
        shell_println("Available commands:");
        for spec in super::registry::COMMANDS {
            shell_println(&alloc::format!("  {:8} - {}", spec.name, spec.description));
        }
    } else {
        let name = args[0];
        match super::registry::lookup(name) {
            Some(spec) => {
                shell_println(&alloc::format!("usage: {}", spec.usage));
                shell_println(spec.description);
            }
            None => {
                shell_println(&alloc::format!("help: no such command '{}'", name));
            }
        }
    }
}

/// `clear` (R9.3): очистить и serial-scrollback, и framebuffer-вид.
pub(super) fn cmd_clear(_ctx: &mut ShellCtx, _args: &[&str]) {
    for _ in 0..50 {
        crate::kprintln!();
    }
    crate::drivers::framebuffer::clear_screen();
}

/// `echo` (R9.4): соединить аргументы одинарными пробелами и напечатать результат.
pub(super) fn cmd_echo(_ctx: &mut ShellCtx, args: &[&str]) {
    if !args.is_empty() {
        let text = args.join(" ");
        crate::kprintln!("{}", text);
        crate::fb_println!("{}", text);
    }
}

/// `uptime`: напечатать счётчик тиков планировщика и примерное значение секунд.
pub(super) fn cmd_uptime(_ctx: &mut ShellCtx, _args: &[&str]) {
    let ticks = crate::task::scheduler::ticks();
    crate::kprintln!(
        "Ticks: {} (~{} sec)",
        ticks,
        ticks / crate::arch::x86_64::apic::TICK_HZ
    );
    crate::fb_println!(
        "Ticks: {} (~{} sec)",
        ticks,
        ticks / crate::arch::x86_64::apic::TICK_HZ
    );
}

/// `date`: напечатать wall-clock CMOS RTC в UTC.
/// UTC (NTP ещё не реализован); машина с локальным временем в RTC покажет его
pub(super) fn cmd_date(_ctx: &mut ShellCtx, _args: &[&str]) {
    let d = crate::arch::x86_64::linux::rtc::read_date();
    let secs = crate::arch::x86_64::linux::timeconv::civil_to_unix(
        d.year, d.month, d.day, d.hour, d.minute, d.second,
    );
    let unix = if secs < 0 { 0 } else { secs as u64 };
    // 1970-01-01 был четвергом, поэтому день эпохи 0 — индекс 4.
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let weekday = WEEKDAYS[((unix / 86_400 + 4) % 7) as usize];
    shell_println(&format!(
        "{} {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC (unix {})",
        weekday, d.year, d.month, d.day, d.hour, d.minute, d.second, unix
    ));
}

/// `exec`: запустить встроенный тестовый пользовательский процесс.
pub(super) fn cmd_exec(_ctx: &mut ShellCtx, _args: &[&str]) {
    // create_user_process программирует TSS RSP0 и ненадолго переключает CR3;
    let result =
        crate::arch::cpu::without_interrupts(crate::task::process::spawn_test_user_process);
    match result {
        Ok(pid) => {
            shell_println(&alloc::format!("exec: started user process pid {}", pid));
        }
        Err(e) => {
            shell_println(&alloc::format!("exec: failed: {}", e));
        }
    }
}

/// `selftest [passes]`: запустить набор self-test ядра (вывод в serial).
/// загрузки должен сообщить то же число процедур, ноль упавших проверок и ту же
pub(super) fn cmd_selftest(_ctx: &mut ShellCtx, args: &[&str]) {
    let passes = args
        .first()
        .and_then(|a| a.parse::<u32>().ok())
        .unwrap_or(1)
        .clamp(1, 10);
    shell_println("Running kernel self-test (output on serial)...");
    let mut results: alloc::vec::Vec<(usize, u32, u32, i64)> = alloc::vec::Vec::new();
    for pass in 1..=passes {
        if passes > 1 {
            shell_println(&alloc::format!(
                "--- self-test pass {}/{} ---",
                pass,
                passes
            ));
        }
        results.push(crate::test::run_all());
    }
    if passes > 1 {
        // Вердикт идемпотентности в ОДНОЙ строке: поздний проход не должен
        let (n0, f0, s0, d0) = results[0];
        let (nl, fl, sl, dl) = *results.last().expect("at least one pass");
        // Первый проход не задаёт допустимую утечку/число падений для остальных:
        // каждый обязан вернуть все кадры и пройти без failed checks. Иначе
        // постоянная утечка (или «прогрев» первого прохода) выглядела бы зелёной.
        let diverged = results
            .iter()
            .any(|(n, f, sk, d)| *n != n0 || *f != 0 || *sk != s0 || *d != 0);
        crate::kprintln!(
            "SELFTEST IDEMPOTENCY: passes={} first={} routines/{} failed/{} skipped/{} frames last={} routines/{} failed/{} skipped/{} frames diverged={}",
            passes,
            n0,
            f0,
            s0,
            d0,
            nl,
            fl,
            sl,
            dl,
            diverged
        );
    }
    shell_println("Self-test complete (see serial log).");
}

/// `exit`: завершить терминальную сессию окна.
pub(super) fn cmd_exit(_ctx: &mut ShellCtx, args: &[&str]) {
    if !args.is_empty() {
        shell_println("exit: usage: exit");
        return;
    }
    let session = crate::drivers::session::current();
    if session == crate::drivers::session_route::BOOT_SESSION {
        shell_println("exit: this is the boot shell; close the terminal window instead");
        return;
    }
    shell_println("logout");
    crate::drivers::session::exit(session);
}

/// `sleep <seconds>`: заблокировать shell на заданное целое число секунд,
pub(super) fn cmd_sleep(_ctx: &mut ShellCtx, args: &[&str]) {
    if args.is_empty() {
        shell_println("sleep: usage: sleep <seconds>");
        return;
    }
    match args[0].parse::<u64>() {
        Ok(secs) => crate::task::scheduler::sleep_ticks(secs * crate::arch::x86_64::apic::TICK_HZ),
        Err(_) => shell_println(&alloc::format!("sleep: invalid number '{}'", args[0])),
    }
}

/// Опции `nano`: единственная — существующая длинная `--settings`.
const NANO_OPTIONS: &[OptSpec] = &[getopt::long("settings")];

fn nano_usage() {
    shell_println("nano: usage: nano [path] | nano --settings [show|reset|set <key> <value>]");
}

/// `nano [path]`, `nano --settings …`: полноэкранный редактор nano+.
pub(super) fn cmd_nano(_ctx: &mut ShellCtx, args: &[&str]) {
    let mut settings = false;
    let mut operands: Vec<&str> = Vec::with_capacity(args.len());
    let parsed = match getopt::parse(args, NANO_OPTIONS) {
        Ok(parsed) => parsed,
        Err(e) => {
            shell_println(&alloc::format!("nano: {}", e));
            nano_usage();
            return;
        }
    };
    for item in parsed {
        match item {
            GetoptItem::Opt { spec, .. } => {
                if spec.long == Some("settings") {
                    settings = true;
                }
            }
            GetoptItem::Operand(operand) => operands.push(operand),
        }
    }
    if settings {
        super::nano_config::command(&operands);
        return;
    }
    if operands.is_empty() {
        nano_usage();
        return;
    }
    if operands.len() > 1 {
        shell_println("nano: only one file is supported");
        nano_usage();
        return;
    }
    super::nano::run(operands[0]);
}

/// Совместимый алиас `rust` для `lxrun`.
pub(super) fn cmd_rust(ctx: &mut ShellCtx, args: &[&str]) {
    if args.is_empty() {
        shell_println("usage: rust <path|program> [args...]");
        return;
    }
    cmd_lxrun(ctx, args);
}

/// `cargo`: запустить установленный `/mnt/usr/bin/cargo` через Linux-слой.
pub(super) fn cmd_cargo(ctx: &mut ShellCtx, args: &[&str]) {
    if crate::vfs::lookup_path("/mnt/usr/bin/cargo").is_ok() {
        runtime_command(ctx, "/mnt/usr/bin/cargo", &[], args);
    } else {
        super::render::error_line("cargo: not installed at /mnt/usr/bin/cargo");
    }
}

fn runtime_command(ctx: &mut ShellCtx, path: &'static str, prefix: &[&'static str], args: &[&str]) {
    let mut argv: alloc::vec::Vec<&str> =
        alloc::vec::Vec::with_capacity(1 + prefix.len() + args.len());
    argv.push(path);
    argv.extend_from_slice(prefix);
    argv.extend_from_slice(args);
    cmd_lxrun(ctx, &argv);
}

pub(super) fn cmd_lua(ctx: &mut ShellCtx, args: &[&str]) {
    runtime_command(ctx, "/mnt/usr/bin/lua", &[], args);
}

/// Найти установленный glibc CPython в /mnt/usr/bin (любое имя python3*),
fn find_python() -> Option<alloc::string::String> {
    let dir = crate::vfs::lookup_path("/mnt/usr/bin").ok()?;
    let entries = dir.readdir().ok()?;
    let mut best: Option<alloc::string::String> = None;
    for e in entries {
        let n = e.name();
        if n.starts_with("python3") && !n.ends_with(".py") {
            let full = alloc::format!("/mnt/usr/bin/{}", n);
            if best.as_ref().map_or(true, |b| full.len() > b.len()) {
                best = Some(full);
            }
        }
    }
    best
}

pub(super) fn cmd_python(ctx: &mut ShellCtx, args: &[&str]) {
    let Some(py) = find_python() else {
        shell_println("python: no python3 in /mnt/usr/bin yet; run 'ppkg install python3' or wait for first-boot provisioning");
        return;
    };
    let mut argv: alloc::vec::Vec<&str> = alloc::vec::Vec::with_capacity(1 + args.len());
    argv.push(py.as_str());
    argv.extend_from_slice(args);
    cmd_lxrun(ctx, &argv);
}

/// `settings`: интерактивная панель настройки терминала.
/// Намеренно модальная — владеет клавиатурой, пока пользователь не выйдет,
pub(super) fn cmd_settings(_ctx: &mut ShellCtx, _args: &[&str]) {
    crate::kprintln!("settings: theme/wallpaper/status/caret");
    crate::kprintln!("settings keys: arrows or hjkl, t=theme w=wallpaper r=reset q=quit");
    super::theme::run_panel();
}

/// `theme`: показать схемы или переключиться на схему по имени / циклически без аргумента.
pub(super) fn cmd_theme(_ctx: &mut ShellCtx, args: &[&str]) {
    use super::theme::{self, THEMES};
    match args.first().copied() {
        None | Some("list") => {
            let current = theme::snapshot().theme().name;
            for t in THEMES {
                let mark = if t.name == current { "*" } else { " " };
                shell_println(&format!("{} {}", mark, t.name));
            }
            shell_println("theme <name> | theme next | settings");
        }
        Some("next") => {
            let name = theme::with(|s| s.next_theme());
            theme::apply();
            theme::repaint();
            shell_println(&format!("theme: {}", name));
        }
        Some(name) => match THEMES.iter().position(|t| t.name == name) {
            Some(i) => {
                theme::with(|s| s.theme = i);
                theme::apply();
                theme::repaint();
                shell_println(&format!("theme: {}", name));
            }
            None => {
                let names: alloc::vec::Vec<&str> = THEMES.iter().map(|t| t.name).collect();
                super::render::error_line(&format!(
                    "theme: unknown '{}' (have: {})",
                    name,
                    names.join(", ")
                ));
            }
        },
    }
}

/// `wallpaper`: задать (или перечислить) фоновый слой за текстом.
pub(super) fn cmd_wallpaper(_ctx: &mut ShellCtx, args: &[&str]) {
    use super::theme::{self, Wallpaper};
    match args.first().copied() {
        None | Some("list") => {
            let current = theme::snapshot().wallpaper;
            for w in Wallpaper::ALL {
                let mark = if w == current { "*" } else { " " };
                shell_println(&format!("{} {}", mark, w.name()));
            }
            shell_println("wallpaper <name> | settings");
        }
        Some(name) => match Wallpaper::from_name(name) {
            Some(w) => {
                theme::with(|s| s.wallpaper = w);
                // `repaint` заново выдаёт сетку, а ручка opaque/transparent
                theme::apply();
                theme::repaint();
                shell_println(&format!("wallpaper: {}", w.name()));
            }
            None => super::render::error_line(&format!("wallpaper: unknown '{}'", name)),
        },
    }
}

pub(super) fn cmd_pythonc(ctx: &mut ShellCtx, args: &[&str]) {
    if args.is_empty() {
        shell_println("usage: pythonc <file.py> [file2.py ...]");
        return;
    }
    let Some(py) = find_python() else {
        shell_println("pythonc: no python3 in /mnt/usr/bin yet; run 'ppkg install python3' first");
        return;
    };
    let mut argv: alloc::vec::Vec<&str> = alloc::vec::Vec::with_capacity(3 + args.len());
    argv.push(py.as_str());
    argv.push("-m");
    argv.push("py_compile");
    argv.extend_from_slice(args);
    cmd_lxrun(ctx, &argv);
}

/// `warn <on|off>`: зеркалирование строк лога ядра `[WARN]` на
pub(super) fn cmd_warn(_ctx: &mut ShellCtx, args: &[&str]) {
    match args.first().copied() {
        Some("on") => {
            crate::log::set_fb_warn_mirror(true);
            shell_println("warn: [WARN] lines will be shown on screen");
        }
        Some("off") => {
            crate::log::set_fb_warn_mirror(false);
            shell_println("warn: [WARN] lines hidden from screen (serial still logs them)");
        }
        _ => {
            shell_println(&alloc::format!(
                "warn: on-screen [WARN] lines are {}",
                if crate::log::fb_warn_mirror() {
                    "ON"
                } else {
                    "OFF"
                }
            ));
            shell_println("usage: warn <on|off>");
        }
    }
}
