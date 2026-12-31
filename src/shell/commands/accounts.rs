//! Идентичность сессии и команды управления пользователями.

use super::{getopt, identity, shell_println, GetoptItem, OptSpec, ShellCtx};
use crate::arch::x86_64::linux::cred::{Creds, GROUPS_CAP};
use alloc::{format, string::String, vec::Vec};

/// `id [user]`: идентичность сессии или запись `/etc/passwd`.
const ID_OPTIONS: &[OptSpec] = &[
    getopt::short('u'),
    getopt::short('g'),
    getopt::short('G'),
    getopt::short('n'),
];

/// `id [-u|-g|-G] [-n] [user]`: идентичность сессии или запись `/etc/passwd`.
pub(in crate::shell) fn cmd_id(_ctx: &mut ShellCtx, args: &[&str]) {
    let mut selectors: Vec<char> = Vec::with_capacity(3);
    let mut names = false;
    let mut user_arg: Option<&str> = None;
    let parsed = match getopt::parse(args, ID_OPTIONS) {
        Ok(parsed) => parsed,
        Err(e) => {
            shell_println(&alloc::format!("id: {}", e));
            shell_println("id: usage: id [-u|-g|-G] [-n] [user]");
            return;
        }
    };
    for item in parsed {
        match item {
            GetoptItem::Opt { spec, .. } => match spec.short {
                Some(ch @ ('u' | 'g' | 'G')) => {
                    if !selectors.contains(&ch) {
                        selectors.push(ch);
                    }
                }
                Some('n') => names = true,
                _ => {}
            },
            GetoptItem::Operand(name) => {
                if user_arg.is_none() {
                    user_arg = Some(name);
                } else {
                    shell_println("id: too many operands");
                    shell_println("id: usage: id [-u|-g|-G] [-n] [user]");
                    return;
                }
            }
        }
    }
    if names && selectors.is_empty() {
        shell_println("id: -n requires -u, -g or -G");
        shell_println("id: usage: id [-u|-g|-G] [-n] [user]");
        return;
    }

    // Идентичность либо запрошенного пользователя, либо сессии.
    let (uid, gid, groups) = match user_arg {
        Some(name) => {
            let Some(user) = identity::lookup_user(name) else {
                shell_println(&alloc::format!("id: '{}': no such user", name));
                return;
            };
            let groups = identity::display_groups_for_user(name).unwrap_or_else(|| {
                let mut v = alloc::vec::Vec::new();
                v.push(user.gid);
                v
            });
            (user.uid, user.gid, groups)
        }
        None => {
            // Для селекторов `-u`/`-g` — effective id, как `id(1)` coreutils;
            let creds = identity::current();
            (creds.euid, creds.egid, identity::session_groups())
        }
    };

    if !selectors.is_empty() {
        for selector in selectors {
            let line = match selector {
                'u' => {
                    if names {
                        identity::user_label(uid)
                    } else {
                        alloc::format!("{}", uid)
                    }
                }
                'g' => {
                    if names {
                        identity::group_label(gid)
                    } else {
                        alloc::format!("{}", gid)
                    }
                }
                // `-G`: все группы через пробел, как coreutils.
                _ => {
                    let mut out = String::new();
                    for (i, gid) in groups.iter().enumerate() {
                        if i > 0 {
                            out.push(' ');
                        }
                        out.push_str(&if names {
                            identity::group_label(*gid)
                        } else {
                            alloc::format!("{}", gid)
                        });
                    }
                    out
                }
            };
            shell_println(&line);
        }
        return;
    }

    // Формат по умолчанию: для пользователя — одна справочная строка;
    if user_arg.is_some() {
        shell_println(&alloc::format!(
            "uid={}({}) gid={}({}) groups={}",
            uid,
            identity::user_label(uid),
            gid,
            identity::group_label(gid),
            identity::format_gids(&groups)
        ));
        return;
    }
    let creds = identity::current();
    let mut line = alloc::format!(
        "uid={}({}) gid={}({})",
        creds.uid,
        identity::user_label(creds.uid),
        creds.gid,
        identity::group_label(creds.gid)
    );
    if creds.euid != creds.uid {
        line.push_str(&alloc::format!(
            " euid={}({})",
            creds.euid,
            identity::user_label(creds.euid)
        ));
    }
    if creds.egid != creds.gid {
        line.push_str(&alloc::format!(
            " egid={}({})",
            creds.egid,
            identity::group_label(creds.egid)
        ));
    }
    line.push_str(&alloc::format!(
        " groups={}",
        identity::format_gids(&groups)
    ));
    shell_println(&line);
}

/// Опции `groups`: своих флагов нет, но `--` и отказ на `-x` — часть
/// getopt-контракта (иначе `groups -x` выглядел бы как имя пользователя).
const GROUPS_OPTIONS: &[OptSpec] = &[];

/// `groups [--] [user]`: имена групп сессии (или пользователя из `/etc/group`).
pub(in crate::shell) fn cmd_groups(_ctx: &mut ShellCtx, args: &[&str]) {
    let mut user_arg: Option<&str> = None;
    let parsed = match getopt::parse(args, GROUPS_OPTIONS) {
        Ok(parsed) => parsed,
        Err(e) => {
            shell_println(&alloc::format!("groups: {}", e));
            shell_println("groups: usage: groups [user]");
            return;
        }
    };
    for item in parsed {
        match item {
            GetoptItem::Operand(name) => {
                if user_arg.is_none() {
                    user_arg = Some(name);
                } else {
                    shell_println("groups: too many operands");
                    shell_println("groups: usage: groups [user]");
                    return;
                }
            }
            GetoptItem::Opt { .. } => {}
        }
    }
    let gids = match user_arg {
        Some(name) => match identity::display_groups_for_user(name) {
            Some(gids) => gids,
            None => {
                shell_println(&alloc::format!("groups: '{}': no such user", name));
                return;
            }
        },
        None => identity::session_groups(),
    };
    let groups = identity::load_groups();
    let mut line = alloc::string::String::new();
    for (i, gid) in gids.iter().enumerate() {
        if i > 0 {
            line.push(' ');
        }
        match crate::shell::identity_db::group_name(&groups, *gid) {
            Some(name) => line.push_str(name),
            None => line.push_str(&alloc::format!("{}", gid)),
        }
    }
    if line.is_empty() {
        line.push_str("(none)");
    }
    shell_println(&line);
}

/// `su [-p] [user]`: сменить сессионную идентичность shell.
pub(in crate::shell) fn cmd_su(_ctx: &mut ShellCtx, args: &[&str]) {
    let Some((target, require_password)) = parse_identity_args("su", args, true) else {
        return;
    };
    switch_session("su", target, require_password);
}

/// `login [-p] <user>`: установить сессионную идентичность пользователя.
pub(in crate::shell) fn cmd_login(_ctx: &mut ShellCtx, args: &[&str]) {
    let Some((target, require_password)) = parse_identity_args("login", args, false) else {
        return;
    };
    switch_session("login", target, require_password);
}

/// `whoami`: имя пользователя по **effective** uid из `/etc/passwd`.
pub(in crate::shell) fn cmd_whoami(_ctx: &mut ShellCtx, args: &[&str]) {
    if !args.is_empty() {
        shell_println("whoami: usage: whoami");
        return;
    }
    let creds = identity::current();
    shell_println(&identity::user_label(creds.euid));
}

/// Разбор аргументов `su`/`login`: `[-p|--password] <user>`.
/// `default_root` — `su` без цели переключает на root; `login` цель обязан
fn parse_identity_args<'a>(
    command: &str,
    args: &'a [&'a str],
    default_root: bool,
) -> Option<(&'a str, bool)> {
    let mut require_password = false;
    let mut target: Option<&'a str> = None;
    for arg in args {
        if *arg == "-p" || *arg == "--password" {
            require_password = true;
        } else if arg.starts_with('-') {
            shell_println(&format!("{}: unknown option '{}'", command, arg));
            print_identity_usage(command, default_root);
            return None;
        } else if target.is_none() {
            target = Some(arg);
        } else {
            print_identity_usage(command, default_root);
            return None;
        }
    }
    match (target, default_root) {
        (Some(target), _) => Some((target, require_password)),
        (None, true) => Some(("root", require_password)),
        (None, false) => {
            print_identity_usage(command, false);
            None
        }
    }
}

fn print_identity_usage(command: &str, default_root: bool) {
    if default_root {
        shell_println(&format!("{}: usage: {} [-p] [user]", command, command));
    } else {
        shell_println(&format!("{}: usage: {} [-p] <user>", command, command));
    }
}

/// Общая часть `su`/`login`: доказать право (если нужно), построить
fn switch_session(command: &str, target: &str, require_password: bool) -> Option<Creds> {
    let current = identity::current();
    let to_root = target == "root" || target == "0";
    let authenticated = require_password || !current.is_root();

    if to_root {
        if authenticated && !authenticate(command, "root") {
            return None;
        }
        identity::set_session(Creds::ROOT);
        if authenticated {
            shell_println(&format!(
                "{}: authenticated as root: session identity is root (uid=0, gid=0, no groups)",
                command
            ));
        } else {
            shell_println(&format!(
                "{}: session identity is root (uid=0, gid=0, no groups)",
                command
            ));
        }
        return Some(Creds::ROOT);
    }

    if authenticated && !authenticate(command, target) {
        return None;
    }
    match identity::login_creds(target) {
        Ok(creds) => {
            identity::set_session(creds);
            let how = if authenticated {
                format!("authenticated as {}", target)
            } else {
                String::from("root session: no password required")
            };
            shell_println(&format!(
                "{}: {}: {} -> {} (uid={} gid={})",
                command,
                how,
                identity::user_label(current.euid),
                target,
                creds.uid,
                creds.gid
            ));
            shell_println(&format!(
                "{}: groups={}",
                command,
                identity::format_gids(&identity::session_groups())
            ));
            shell_println(&format!(
                "{}: 'lxrun' now starts programs with these credentials; shell built-ins still run as kernel/root (phase-1 limitation)",
                command
            ));
            Some(creds)
        }
        Err(identity::LoginError::UnknownUser) => {
            shell_println(&format!(
                "{}: user '{}' does not exist in /etc/passwd",
                command, target
            ));
            None
        }
        Err(identity::LoginError::RootTarget) => {
            shell_println(&format!(
                "{}: '{}' has uid 0; use '{} root' to reset to the root session",
                command, target, command
            ));
            None
        }
        Err(identity::LoginError::GroupDatabase) => {
            shell_println(&format!(
                "{}: '{}': group database (/etc/group) unavailable",
                command, target
            ));
            None
        }
        Err(identity::LoginError::TooManyGroups) => {
            shell_println(&format!(
                "{}: '{}': too many supplementary groups (this kernel supports at most {})",
                command, target, GROUPS_CAP
            ));
            None
        }
    }
}

/// Спросить пароль и проверить его против `/etc/shadow` (fail-closed).
fn authenticate(command: &str, user: &str) -> bool {
    if identity::lookup_user(user).is_none() {
        shell_println(&format!(
            "{}: user '{}' does not exist in /etc/passwd",
            command, user
        ));
        return false;
    }
    if !identity::has_password(user) {
        shell_println(&format!(
            "{}: '{}' has no password set (locked in /etc/shadow); a root session must run 'passwd {}'",
            command, user, user
        ));
        return false;
    }
    let Some(password) = read_secret(&format!("Password for {}: ", user)) else {
        shell_println(&format!("{}: authentication cancelled", command));
        return false;
    };
    if !identity::verify_user_password(user, &password) {
        shell_println(&format!("{}: incorrect password", command));
        return false;
    }
    true
}

/// `passwd [user]`: сменить пароль записи `/etc/shadow`.
/// владение: если хэш уже задан — вводится текущий пароль. Закрытая (`!`/`*`)
/// вывод. Пустой пароль отвергается: `passwd` не должен молча открыть учётку.
pub(in crate::shell) fn cmd_passwd(_ctx: &mut ShellCtx, args: &[&str]) {
    if args.len() > 1 {
        shell_println("passwd: usage: passwd [user]");
        return;
    }
    let current = identity::current();
    let target = match args.first() {
        Some(name) => String::from(*name),
        None => match identity::name_for_uid(current.euid) {
            Some(name) => name,
            None => {
                shell_println(&format!(
                    "passwd: no /etc/passwd entry for uid {}",
                    current.euid
                ));
                return;
            }
        },
    };
    if identity::lookup_user(&target).is_none() {
        shell_println(&format!(
            "passwd: user '{}' does not exist in /etc/passwd",
            target
        ));
        return;
    }
    if !current.is_root() {
        if identity::name_for_uid(current.euid).as_deref() != Some(target.as_str()) {
            shell_println(
                "passwd: permission denied (only a root session may change another user's password)",
            );
            return;
        }
        if identity::has_password(&target) {
            let Some(old) = read_secret("Current password: ") else {
                shell_println("passwd: cancelled");
                return;
            };
            if !identity::verify_user_password(&target, &old) {
                shell_println("passwd: incorrect current password");
                return;
            }
        }
    }
    let Some(new) = read_secret("New password: ") else {
        shell_println("passwd: cancelled");
        return;
    };
    if new.is_empty() {
        shell_println("passwd: empty password is not allowed");
        return;
    }
    let Some(again) = read_secret("Retype new password: ") else {
        shell_println("passwd: cancelled");
        return;
    };
    if new != again {
        shell_println("passwd: the passwords do not match");
        return;
    }
    if identity::set_user_password(&target, &new) {
        shell_println(&format!("passwd: password updated for '{}'", target));
    } else {
        shell_println("passwd: cannot update /etc/shadow");
    }
}

/// Прочитать строку с клавиатуры **без эха** (пароль).
/// `None` — нет клавиатуры (headless-прогон не должен висеть на промпте) или
fn read_secret(prompt: &str) -> Option<String> {
    if !crate::drivers::any_keyboard() {
        shell_println("no keyboard detected; cannot read a password");
        return None;
    }
    crate::kprint!("{}", prompt);
    crate::fb_print!("{}", prompt);
    let mut decoder = crate::shell::keys::Decoder::new();
    let mut line = String::new();
    loop {
        let Some(event) = crate::shell::try_read_key_event(&mut decoder) else {
            crate::arch::cpu::halt();
            continue;
        };
        match Some(event) {
            Some(crate::shell::keys::KeyEvent::Enter) => {
                crate::kprintln!();
                crate::fb_println!();
                return Some(line);
            }
            Some(crate::shell::keys::KeyEvent::Ctrl('c'))
            | Some(crate::shell::keys::KeyEvent::Escape) => {
                // Защёлку ^C, которую ставит декодер, гасим: она предназначена
                let _ = crate::shell::keys::take_ctrl_c_latch();
                crate::kprintln!();
                crate::fb_println!();
                return None;
            }
            Some(crate::shell::keys::KeyEvent::Backspace) => {
                line.pop();
            }
            Some(crate::shell::keys::KeyEvent::Char(c)) => {
                // Верхняя граница — в байтах (`shadow::PASSWORD_MAX`), поэтому
                if line.len() + c.len_utf8() <= crate::shell::shadow::PASSWORD_MAX {
                    line.push(c);
                }
            }
            _ => {}
        }
    }
}
