//! Обработчики команд (`help`, `clear`, `echo`, ...), построенные на реестре.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::getopt::{self, Item as GetoptItem, OptSpec};
use super::identity;
use super::registry::ShellCtx;
use crate::arch::x86_64::linux::cred::{Creds, GROUPS_CAP};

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

/// Разбить абсолютный путь на `(parent_path, leaf_name)`.
fn split_path(path: &str) -> Option<(&str, &str)> {
    let trimmed = path.trim_end_matches('/');
    let idx = trimmed.rfind('/')?;
    let leaf = &trimmed[idx + 1..];
    if leaf.is_empty() {
        return None;
    }
    let parent = if idx == 0 { "/" } else { &trimmed[..idx] };
    Some((parent, leaf))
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

/// `pwd` (R4.2): напечатать абсолютный текущий рабочий каталог.
pub(super) fn cmd_pwd(_ctx: &mut ShellCtx, _args: &[&str]) {
    shell_println(&super::path::cwd());
}

/// `cd [path]`: сменить текущий рабочий каталог shell.
pub(super) fn cmd_cd(_ctx: &mut ShellCtx, args: &[&str]) {
    if args.is_empty() {
        // Нет аргумента: сбросить в домашний дефолт `/` (R4.4).
        super::path::set_cwd("/");
        return;
    }

    let target = super::path::resolve(&super::path::cwd(), args[0]);
    match crate::vfs::lookup_path(&target) {
        Ok(node) => {
            if node.is_directory() {
                super::path::set_cwd(&target);
            } else {
                super::render::error_line(&alloc::format!("cd: {}: not a directory", args[0]));
            }
        }
        Err(_) => {
            super::render::error_line(&alloc::format!("cd: {}: not found", args[0]));
        }
    }
}

/// Опции `ls`: `-l` длинная форма, `-a` совместимость.
const LS_OPTIONS: &[OptSpec] = &[getopt::short('l'), getopt::short('a')];

/// `ls [-l] [-a] [path]`: перечислить записи каталога (каталоги с завершающим
/// `-l` — режим, ссылки, владелец/группа, размер, имя. `-a` принимается ради
pub(super) fn cmd_ls(_ctx: &mut ShellCtx, args: &[&str]) {
    let mut long = false;
    let mut path_arg: Option<&str> = None;
    let parsed = match getopt::parse(args, LS_OPTIONS) {
        Ok(parsed) => parsed,
        Err(e) => {
            shell_println(&alloc::format!("ls: {}", e));
            shell_println("ls: usage: ls [-l] [-a] [path]");
            return;
        }
    };
    for item in parsed {
        match item {
            GetoptItem::Opt { spec, .. } => match spec.short {
                Some('l') => long = true,
                // `-a`: единственный режим листинга — «все записи»; см. doc выше.
                Some('a') => {}
                _ => {}
            },
            GetoptItem::Operand(p) => {
                if path_arg.is_none() {
                    path_arg = Some(p);
                } else {
                    shell_println("ls: too many operands");
                    shell_println("ls: usage: ls [-l] [-a] [path]");
                    return;
                }
            }
        }
    }
    let path = match path_arg {
        Some(p) => resolve_arg(p),
        None => super::path::cwd(),
    };
    match crate::vfs::lookup_path(&path) {
        Ok(node) => {
            if node.is_directory() {
                match node.readdir() {
                    Ok(children) => {
                        for child in children.iter() {
                            if long {
                                shell_println(&ls_long_line(&**child));
                            } else if child.is_directory() {
                                shell_println(&alloc::format!("{}/", child.name()));
                            } else {
                                shell_println(child.name());
                            }
                        }
                    }
                    Err(_) => {
                        shell_println(&alloc::format!("ls: {}: cannot read directory", path));
                    }
                }
            } else if long {
                // `ls -l file`: та же строка, что показал бы листинг каталога.
                shell_println(&ls_long_line(&*node));
            } else {
                // Не каталог: напечатать только имя, как `ls file`.
                shell_println(node.name());
            }
        }
        Err(_) => {
            shell_println(&alloc::format!("ls: {}: not found", path));
        }
    }
}

/// Слово режима в стиле `-rw-r--r--` для `ls -l`: буква типа, девять бит прав и
fn ls_mode_string(node: &dyn crate::vfs::VfsNode) -> alloc::string::String {
    let mode = node.mode();
    let type_char = if node.is_directory() {
        'd'
    } else if node.is_symlink() {
        'l'
    } else {
        '-'
    };
    let mut out = alloc::string::String::with_capacity(10);
    out.push(type_char);
    // (бит чтения, бит записи, бит execute, спецбит, спецбит-если-execute, спецбит-если-не)
    let triplets = [
        (0o400u32, 0o200, 0o100, 0o4000u32, 's', 'S'), // user + setuid
        (0o040, 0o020, 0o010, 0o2000u32, 's', 'S'),    // group + setgid
        (0o004, 0o002, 0o001, 0o1000u32, 't', 'T'),    // other + sticky
    ];
    for (r, w, x, special_bit, special_x, special_no_x) in triplets {
        out.push(if mode & r != 0 { 'r' } else { '-' });
        out.push(if mode & w != 0 { 'w' } else { '-' });
        let special = mode & special_bit != 0;
        out.push(if special && mode & x != 0 {
            special_x
        } else if special {
            special_no_x
        } else if mode & x != 0 {
            'x'
        } else {
            '-'
        });
    }
    out
}

/// Одна строка `ls -l`: режим, число ссылок, владелец, группа, размер, имя (плюс
fn ls_long_line(node: &dyn crate::vfs::VfsNode) -> alloc::string::String {
    let (uid, gid) = node.owner();
    let mut line = alloc::format!(
        "{} {:>3} {:>5} {:>5} {:>9} {}",
        ls_mode_string(node),
        node.nlink(),
        uid,
        gid,
        node.size(),
        node.name()
    );
    if node.is_symlink() {
        if let Some(target) = node.read_link() {
            line.push_str(" -> ");
            line.push_str(&target);
        }
    }
    line
}

/// `tree [-L N] [path]`: рекурсивный листинг каталога.
pub(super) fn cmd_tree(_ctx: &mut ShellCtx, args: &[&str]) {
    let mut limit = 4usize;
    let mut path_arg: Option<&str> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        if a == "-L" {
            i += 1;
            let Some(n) = args.get(i).and_then(|s| s.parse::<usize>().ok()) else {
                shell_println("tree: usage: tree [-L DEPTH] [PATH]");
                return;
            };
            limit = n;
        } else if a.starts_with('-') && a.len() > 1 {
            shell_println(&alloc::format!("tree: unknown option: {}", a));
            return;
        } else if path_arg.is_none() {
            path_arg = Some(a);
        } else {
            shell_println("tree: too many operands");
            return;
        }
        i += 1;
    }
    let path = match path_arg {
        Some(p) => resolve_arg(p),
        None => super::path::cwd(),
    };
    match crate::vfs::lookup_path(&path) {
        Ok(node) => {
            if node.is_directory() {
                let (mut dirs, mut files) = (0usize, 0usize);
                shell_println(&path);
                tree_walk(&*node, "", 0, limit, &mut dirs, &mut files);
                shell_println(&alloc::format!("{} directories, {} files", dirs, files));
            } else {
                shell_println(node.name());
            }
        }
        Err(_) => shell_println(&alloc::format!("tree: {}: not found", path)),
    }
}

/// Depth-first половина [`cmd_tree`]: напечатать детей `node` по имени, затем
fn tree_walk(
    node: &dyn crate::vfs::VfsNode,
    prefix: &str,
    depth: usize,
    limit: usize,
    dirs: &mut usize,
    files: &mut usize,
) {
    if depth >= limit {
        return;
    }
    let Ok(children) = node.readdir() else {
        return;
    };
    let mut items: alloc::vec::Vec<&alloc::sync::Arc<dyn crate::vfs::VfsNode>> =
        children.iter().collect();
    items.sort_by(|a, b| a.name().cmp(b.name()));
    for child in items {
        let is_dir = child.is_directory();
        if is_dir {
            *dirs += 1;
            shell_println(&alloc::format!("{}{}/", prefix, child.name()));
        } else {
            *files += 1;
            shell_println(&alloc::format!("{}{}", prefix, child.name()));
        }
        if is_dir {
            let next = alloc::format!("{}  ", prefix);
            tree_walk(&**child, &next, depth + 1, limit, dirs, files);
        }
    }
}

/// `cat <path>`: напечатать содержимое файла, ограничив суммарно прочитанные
pub(super) fn cmd_cat(_ctx: &mut ShellCtx, args: &[&str]) {
    if args.is_empty() {
        shell_println("cat: missing operand");
        return;
    }
    let path = resolve_arg(args[0]);
    match crate::vfs::lookup_path(&path) {
        Ok(node) => {
            if node.is_directory() {
                shell_println(&alloc::format!("cat: {}: is a directory", path));
            } else {
                // Правила streaming/переводов строк живут в `shell::cat`, чтобы
                let out = super::cat::stream(
                    |offset, buf| node.read(offset, buf).map_err(|_| ()),
                    shell_print_bytes,
                );
                if out.read_failed {
                    shell_println(&alloc::format!("cat: {}: read error", path));
                }
            }
        }
        Err(_) => {
            shell_println(&alloc::format!("cat: {}: not found", path));
        }
    }
}

/// `mkdir <path>`: создать каталог под существующим родителем.
pub(super) fn cmd_mkdir(_ctx: &mut ShellCtx, args: &[&str]) {
    if args.is_empty() {
        shell_println("mkdir: missing operand");
        return;
    }
    let path = resolve_arg(args[0]);
    match split_path(&path) {
        Some((parent, leaf)) => match crate::vfs::lookup_path(parent) {
            Ok(dir) => match dir.create_dir(leaf) {
                Ok(_) => {}
                Err(e) => shell_println(&alloc::format!("mkdir: {}: {:?}", path, e)),
            },
            Err(_) => shell_println(&alloc::format!("mkdir: {}: parent not found", path)),
        },
        None => shell_println(&alloc::format!("mkdir: {}: invalid path", path)),
    }
}

/// `touch <path>`: создать пустой файл (no-op, если он уже есть).
pub(super) fn cmd_touch(_ctx: &mut ShellCtx, args: &[&str]) {
    if args.is_empty() {
        shell_println("touch: missing operand");
        return;
    }
    let path = resolve_arg(args[0]);
    match split_path(&path) {
        Some((parent, leaf)) => match crate::vfs::lookup_path(parent) {
            Ok(dir) => match dir.create_file(leaf) {
                Ok(_) => {}
                Err(crate::vfs::VfsError::AlreadyExists) => {}
                Err(e) => shell_println(&alloc::format!("touch: {}: {:?}", path, e)),
            },
            Err(_) => shell_println(&alloc::format!("touch: {}: parent not found", path)),
        },
        None => shell_println(&alloc::format!("touch: {}: invalid path", path)),
    }
}

/// `write <path> <text>`: записать текст в файл, создав его при необходимости.
pub(super) fn cmd_write(_ctx: &mut ShellCtx, args: &[&str]) {
    if args.len() < 2 {
        shell_println("write: usage: write <path> <text>");
        return;
    }
    let path = resolve_arg(args[0]);
    let text = args[1..].join(" ");
    // Открыть файл, если он есть, иначе создать (в его родителе).
    let file = match crate::vfs::lookup_path(&path) {
        Ok(node) => Ok(node),
        Err(_) => match split_path(&path) {
            Some((parent, leaf)) => match crate::vfs::lookup_path(parent) {
                Ok(dir) => dir.create_file(leaf),
                Err(_) => Err(crate::vfs::VfsError::NotFound),
            },
            None => Err(crate::vfs::VfsError::InvalidArgument),
        },
    };
    match file {
        Ok(node) => {
            if node.is_directory() {
                shell_println(&alloc::format!("write: {}: is a directory", path));
            } else {
                // Заменять, а не перезаписывать на месте: более короткий текст не
                // должен оставлять хвост прошлого файла (см. `vfs::replace_contents`).
                match crate::vfs::replace_contents(&node, text.as_bytes()) {
                    Ok(n) => {
                        node.sync();
                        shell_println(&alloc::format!("write: wrote {} bytes to {}", n, path));
                    }
                    Err(e) => shell_println(&alloc::format!("write: {}: {:?}", path, e)),
                }
            }
        }
        Err(e) => shell_println(&alloc::format!("write: {}: {:?}", path, e)),
    }
}

/// `rm <path>`: удалить файл или пустой каталог.
pub(super) fn cmd_rm(_ctx: &mut ShellCtx, args: &[&str]) {
    let mut recursive = false;
    let mut targets: alloc::vec::Vec<&str> = alloc::vec::Vec::new();
    for a in args {
        match *a {
            "-r" | "-R" | "-rf" | "-fr" | "--recursive" => recursive = true,
            x if x.starts_with('-') && x.len() > 1 => { /* other flags (-f) are no-ops here */ }
            _ => targets.push(a),
        }
    }
    if targets.is_empty() {
        shell_println("rm: missing operand");
        return;
    }
    for t in targets {
        let path = resolve_arg(t);
        if let Err(msg) = rm_path(&path, recursive, 0) {
            shell_println(&alloc::format!("rm: {}: {}", path, msg));
        }
    }
}

/// Удалить один операнд. Каталоги требуют `-r`; удаление post-order (сначала
fn rm_path(path: &str, recursive: bool, depth: u8) -> Result<(), &'static str> {
    if depth > 24 {
        return Err("tree too deep");
    }
    let node = crate::vfs::lookup_path(path).map_err(|_| "not found")?;
    if node.is_directory() && !recursive {
        return Err("is a directory (use -r)");
    }
    if node.is_directory() {
        for child in node.readdir().map_err(|_| "readdir failed")? {
            let child_path = if path.ends_with('/') {
                alloc::format!("{}{}", path, child.name())
            } else {
                alloc::format!("{}/{}", path, child.name())
            };
            rm_path(&child_path, recursive, depth + 1)?;
        }
    }
    let (parent, leaf) = split_path(path).ok_or("invalid path")?;
    if leaf.is_empty() {
        return Err("cannot remove that");
    }
    let dir = crate::vfs::lookup_path(parent).map_err(|_| "parent not found")?;
    dir.remove(leaf).map_err(|e| match e {
        crate::vfs::VfsError::AlreadyExists => "directory not empty",
        crate::vfs::VfsError::NotSupported => "not supported there",
        _ => "remove failed",
    })
}

/// `sync`: сбросить смонтированную файловую систему.
pub(super) fn cmd_sync(_ctx: &mut ShellCtx, _args: &[&str]) {
    // Сбросить смонтированную ФС. Каждая мутация уже журналируется на коммите,
    match crate::vfs::lookup_path("/mnt") {
        Ok(node) => {
            node.sync();
            shell_println("sync: ok");
        }
        Err(_) => shell_println("sync: /mnt not mounted"),
    }
}

/// `fscrash`: показать replay журнала + персистентность на реальном диске.
pub(super) fn cmd_fscrash(_ctx: &mut ShellCtx, _args: &[&str]) {
    fscrash_demo();
}

/// `pci`: перечислить и показать PCI-устройства.
pub(super) fn cmd_pci(_ctx: &mut ShellCtx, _args: &[&str]) {
    let devices = crate::drivers::pci::enumerate();
    if devices.is_empty() {
        shell_println("pci: no devices found");
    } else {
        for dev in devices.iter() {
            let a = dev.address;
            let tag = if dev.is_virtio() { " [virtio]" } else { "" };
            shell_println(&alloc::format!(
                "{:02x}:{:02x}.{} {:04x}:{:04x} {:02x}:{:02x}{}",
                a.bus,
                a.device,
                a.function,
                dev.vendor_id,
                dev.device_id,
                dev.class,
                dev.subclass,
                tag
            ));
        }
    }
}

/// `id [user]`: идентичность сессии или запись `/etc/passwd`.
const ID_OPTIONS: &[OptSpec] = &[
    getopt::short('u'),
    getopt::short('g'),
    getopt::short('G'),
    getopt::short('n'),
];

/// `id [-u|-g|-G] [-n] [user]`: идентичность сессии или запись `/etc/passwd`.
pub(super) fn cmd_id(_ctx: &mut ShellCtx, args: &[&str]) {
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
pub(super) fn cmd_groups(_ctx: &mut ShellCtx, args: &[&str]) {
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
pub(super) fn cmd_su(_ctx: &mut ShellCtx, args: &[&str]) {
    let Some((target, require_password)) = parse_identity_args("su", args, true) else {
        return;
    };
    switch_session("su", target, require_password);
}

/// `login [-p] <user>`: установить сессионную идентичность пользователя.
pub(super) fn cmd_login(_ctx: &mut ShellCtx, args: &[&str]) {
    let Some((target, require_password)) = parse_identity_args("login", args, false) else {
        return;
    };
    switch_session("login", target, require_password);
}

/// `whoami`: имя пользователя по **effective** uid из `/etc/passwd`.
pub(super) fn cmd_whoami(_ctx: &mut ShellCtx, args: &[&str]) {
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
pub(super) fn cmd_passwd(_ctx: &mut ShellCtx, args: &[&str]) {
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
    let mut decoder = super::keys::Decoder::new();
    let mut line = String::new();
    loop {
        let Some(event) = super::try_read_key_event(&mut decoder) else {
            crate::arch::cpu::halt();
            continue;
        };
        match Some(event) {
            Some(super::keys::KeyEvent::Enter) => {
                crate::kprintln!();
                crate::fb_println!();
                return Some(line);
            }
            Some(super::keys::KeyEvent::Ctrl('c')) | Some(super::keys::KeyEvent::Escape) => {
                // Защёлку ^C, которую ставит декодер, гасим: она предназначена
                let _ = super::keys::take_ctrl_c_latch();
                crate::kprintln!();
                crate::fb_println!();
                return None;
            }
            Some(super::keys::KeyEvent::Backspace) => {
                line.pop();
            }
            Some(super::keys::KeyEvent::Char(c)) => {
                // Верхняя граница — в байтах (`shadow::PASSWORD_MAX`), поэтому
                if line.len() + c.len_utf8() <= super::shadow::PASSWORD_MAX {
                    line.push(c);
                }
            }
            _ => {}
        }
    }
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

/// `ifconfig`: показать конфигурацию сетевого интерфейса.
pub(super) fn cmd_ifconfig(_ctx: &mut ShellCtx, _args: &[&str]) {
    match crate::net::ip_config() {
        Some(cfg) => {
            let m = cfg.mac.0;
            shell_println(&alloc::format!("eth0  inet {}", cfg.addr));
            shell_println(&alloc::format!("      gateway {}", cfg.gateway));
            if let Some(v6) = crate::net::ip6_config() {
                shell_println(&alloc::format!("      inet6 {}", v6.addr));
            }
            if let Some(gw6) = crate::net::ip6_gateway() {
                shell_println(&alloc::format!("      gateway6 {} (link-local)", gw6));
            }
            shell_println(&alloc::format!(
                "      ether {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                m[0],
                m[1],
                m[2],
                m[3],
                m[4],
                m[5]
            ));
        }
        None => shell_println("ifconfig: no interface"),
    }
}

/// `ping <ip>`: послать один ICMP echo-запрос (v4 или v6) и напечатать RTT.
pub(super) fn cmd_ping(_ctx: &mut ShellCtx, args: &[&str]) {
    if args.is_empty() {
        shell_println("usage: ping <ip|ipv6>");
        return;
    }
    let ip = match crate::net::wire::parse_ip_literal(args[0]) {
        Some(ip) => ip,
        None => {
            shell_println("ping: invalid IP address");
            return;
        }
    };
    shell_println(&alloc::format!("ping: sending echo request to {} ...", ip));
    match crate::net::ping(ip) {
        Some(rtt_ticks) => {
            let ms = rtt_ticks * 1000 / crate::arch::x86_64::apic::TICK_HZ as u64;
            shell_println(&alloc::format!("ping: reply from {} in {} ms", ip, ms));
        }
        None => shell_println("ping: no reply (timeout)"),
    }
}

/// `nc <ip> <port> [text]` (R15.2, R15.3): открыть TCP-соединение с endpoint и
pub(super) fn cmd_nc(_ctx: &mut ShellCtx, args: &[&str]) {
    if args.len() < 2 {
        shell_println("usage: nc <ip> <port> [text]");
        return;
    }

    let ip = match crate::net::wire::parse_ip_literal(args[0]) {
        Some(ip) => ip,
        None => {
            shell_println("nc: invalid IP address");
            return;
        }
    };
    let port: u16 = match args[1].parse() {
        Ok(p) => p,
        Err(_) => {
            shell_println("nc: invalid port");
            return;
        }
    };

    // Payload: остальные аргументы, соединённые, или тестовая строка по умолчанию.
    let payload: String = if args.len() > 2 {
        args[2..].join(" ")
    } else {
        String::from("pagh-nc-test")
    };

    let remote = crate::net::IpEndpoint::new(ip, port);

    shell_println(&alloc::format!(
        "nc: connecting to {}:{} ...",
        args[0],
        port
    ));

    match crate::net::nc_echo(remote, payload.as_bytes()) {
        crate::net::NcResult::Echoed(bytes) => {
            if bytes.is_empty() {
                shell_println("nc: connected, no data echoed back");
            } else {
                shell_println(&alloc::format!("nc: echoed {} bytes:", bytes.len()));
                shell_print_bytes(&bytes);
                crate::kprintln!();
                crate::fb_println!();
            }
        }
        crate::net::NcResult::Failed => {
            shell_println("nc: connection failed");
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

/// `fscrash` demo: показать replay журнала + персистентность на реальном диске
fn fscrash_demo() {
    use crate::fs::ext2::Ext2Fs;

    const CONTENT: &[u8] = b"pagh-fscrash-journal-replay-consistency-OK";

    let blk = match crate::drivers::get_block("virtio-blk0") {
        Some(b) => b,
        None => {
            shell_println("fscrash: no virtio-blk device");
            return;
        }
    };

    // 1. Смонтировать и записать тестовый файл через журналируемый путь.
    let root = match Ext2Fs::mount(blk.clone()) {
        Ok(r) => r,
        Err(e) => {
            shell_println(&alloc::format!("fscrash: mount failed: {:?}", e));
            return;
        }
    };
    let file = match root.create_file("crashtest.txt") {
        Ok(f) => f,
        Err(crate::vfs::VfsError::AlreadyExists) => match root.lookup("crashtest.txt") {
            Ok(f) => f,
            Err(e) => {
                shell_println(&alloc::format!("fscrash: open failed: {:?}", e));
                return;
            }
        },
        Err(e) => {
            shell_println(&alloc::format!("fscrash: create failed: {:?}", e));
            return;
        }
    };
    if let Err(e) = file.write(0, CONTENT) {
        shell_println(&alloc::format!("fscrash: write failed: {:?}", e));
        return;
    }
    shell_println("fscrash: wrote /mnt/crashtest.txt (committed via journal)");

    // 2. Принудительно перемонтировать заново; это запускает journal recover()
    shell_println("fscrash: remounting (triggers journal recover)...");
    let root2 = match Ext2Fs::mount(blk) {
        Ok(r) => r,
        Err(e) => {
            shell_println(&alloc::format!("fscrash: remount failed: {:?}", e));
            return;
        }
    };

    // 3. Прочитать файл обратно и проверить, что содержимое сохранилось.
    let node = match root2.lookup("crashtest.txt") {
        Ok(n) => n,
        Err(e) => {
            shell_println(&alloc::format!(
                "fscrash: FAIL — file missing after remount: {:?}",
                e
            ));
            return;
        }
    };
    let mut buf = [0u8; 64];
    match node.read(0, &mut buf) {
        Ok(n) if &buf[..n] == CONTENT => {
            shell_println(&alloc::format!(
                "fscrash: PASS — content survived remount/replay ({} bytes), filesystem consistent",
                n
            ));
        }
        Ok(n) => {
            shell_println(&alloc::format!(
                "fscrash: FAIL — content mismatch after remount ({} bytes)",
                n
            ));
        }
        Err(e) => shell_println(&alloc::format!("fscrash: FAIL — read-back error: {:?}", e)),
    }
}

/// Скопировать все байты из `src` в `dst` чанками, ограничив суммарный объём,
fn copy_bytes(
    src: &alloc::sync::Arc<dyn crate::vfs::VfsNode>,
    dst: &alloc::sync::Arc<dyn crate::vfs::VfsNode>,
) -> Result<u64, crate::vfs::VfsError> {
    const MAX_BYTES: u64 = 16 * 1024 * 1024;
    // `cp` заменяет назначение: копирование более короткого файла поверх длинного
    dst.truncate(0)?;
    let mut buf = [0u8; 512];
    let mut offset: u64 = 0;
    loop {
        if offset >= MAX_BYTES {
            break;
        }
        let n = src.read(offset, &mut buf)?;
        if n == 0 {
            break;
        }
        dst.write(offset, &buf[..n])?;
        offset += n as u64;
    }
    dst.sync();
    Ok(offset)
}

/// `cp <src> <dst>`: скопировать файл. Если `dst` — существующий каталог,
pub(super) fn cmd_cp(_ctx: &mut ShellCtx, args: &[&str]) {
    if args.len() < 2 {
        shell_println("cp: usage: cp <src> <dst>");
        return;
    }
    let src = resolve_arg(args[0]);
    let dst = resolve_arg(args[1]);

    let src_node = match crate::vfs::lookup_path(&src) {
        Ok(n) => n,
        Err(_) => {
            shell_println(&alloc::format!("cp: {}: not found", src));
            return;
        }
    };
    if src_node.is_directory() {
        shell_println(&alloc::format!("cp: {}: is a directory (not copied)", src));
        return;
    }

    // Разрешить назначение: в каталог (сохранить leaf-имя источника) или в явный
    let dst_node = match crate::vfs::lookup_path(&dst) {
        Ok(node) if node.is_directory() => {
            let leaf = match split_path(&src) {
                Some((_, l)) => l,
                None => {
                    shell_println("cp: invalid source path");
                    return;
                }
            };
            match node.create_file(leaf) {
                Ok(n) => n,
                Err(crate::vfs::VfsError::AlreadyExists) => match node.lookup(leaf) {
                    Ok(n) => n,
                    Err(e) => {
                        shell_println(&alloc::format!("cp: {}: {:?}", dst, e));
                        return;
                    }
                },
                Err(e) => {
                    shell_println(&alloc::format!("cp: {}: {:?}", dst, e));
                    return;
                }
            }
        }
        Ok(node) => node, // overwrite existing file
        Err(_) => match split_path(&dst) {
            Some((parent, leaf)) => match crate::vfs::lookup_path(parent) {
                Ok(dir) => match dir.create_file(leaf) {
                    Ok(n) => n,
                    Err(e) => {
                        shell_println(&alloc::format!("cp: {}: {:?}", dst, e));
                        return;
                    }
                },
                Err(_) => {
                    shell_println(&alloc::format!("cp: {}: parent not found", dst));
                    return;
                }
            },
            None => {
                shell_println(&alloc::format!("cp: {}: invalid path", dst));
                return;
            }
        },
    };

    match copy_bytes(&src_node, &dst_node) {
        Ok(n) => shell_println(&alloc::format!("cp: copied {} bytes", n)),
        Err(e) => shell_println(&alloc::format!("cp: copy failed: {:?}", e)),
    }
}

/// `mv <src> <dst>`: переместить/переименовать файл (копировать, затем удалить источник).
pub(super) fn cmd_mv(_ctx: &mut ShellCtx, args: &[&str]) {
    if args.len() < 2 {
        shell_println("mv: usage: mv <src> <dst>");
        return;
    }
    let src = resolve_arg(args[0]);

    let src_node = match crate::vfs::lookup_path(&src) {
        Ok(n) => n,
        Err(_) => {
            shell_println(&alloc::format!("mv: {}: not found", src));
            return;
        }
    };
    if src_node.is_directory() {
        shell_println(&alloc::format!("mv: {}: is a directory (not moved)", src));
        return;
    }

    // Переиспользовать cp для копирования, затем unlink источника.
    cmd_cp(_ctx, args);

    match split_path(&src) {
        Some((parent, leaf)) => match crate::vfs::lookup_path(parent) {
            Ok(dir) => {
                if let Err(e) = dir.remove(leaf) {
                    shell_println(&alloc::format!("mv: remove {}: {:?}", src, e));
                }
            }
            Err(_) => shell_println(&alloc::format!("mv: {}: parent not found", src)),
        },
        None => shell_println(&alloc::format!("mv: {}: invalid path", src)),
    }
}

/// `stat <path>`: напечатать имя, тип и размер файла/каталога.
pub(super) fn cmd_stat(_ctx: &mut ShellCtx, args: &[&str]) {
    if args.is_empty() {
        shell_println("stat: missing operand");
        return;
    }
    let path = resolve_arg(args[0]);
    match crate::vfs::lookup_path(&path) {
        Ok(node) => {
            let kind = if node.is_directory() {
                "directory"
            } else {
                "file"
            };
            shell_println(&alloc::format!("  path: {}", path));
            shell_println(&alloc::format!("  name: {}", node.name()));
            shell_println(&alloc::format!("  type: {}", kind));
            shell_println(&alloc::format!("  size: {} bytes", node.size()));
            if node.is_directory() {
                if let Ok(children) = node.readdir() {
                    shell_println(&alloc::format!("  entries: {}", children.len()));
                }
            }
        }
        Err(_) => shell_println(&alloc::format!("stat: {}: not found", path)),
    }
}

/// `chmod <octal-mode> <path>…`: сменить биты прав.
/// `chmod(2)` (контракт `set_mode` VFS), поэтому восьмеричный аргумент
pub(super) fn cmd_chmod(_ctx: &mut ShellCtx, args: &[&str]) {
    if args.len() < 2 {
        shell_println("chmod: usage: chmod OCTAL-MODE PATH...");
        return;
    }
    let Ok(mode) = u32::from_str_radix(args[0], 8) else {
        shell_println(&alloc::format!("chmod: invalid mode: '{}'", args[0]));
        return;
    };
    if mode & !0o7777 != 0 {
        shell_println(&alloc::format!(
            "chmod: invalid mode: '{}' (only permission bits, e.g. 755)",
            args[0]
        ));
        return;
    }
    for raw in &args[1..] {
        let path = resolve_arg(raw);
        match crate::vfs::lookup_path(&path) {
            Ok(node) => match node.set_mode(mode) {
                Ok(()) => {}
                Err(crate::vfs::VfsError::NotSupported) => {
                    shell_println(&alloc::format!(
                        "chmod: {}: operation not supported (no on-disk mode)",
                        path
                    ));
                }
                Err(e) => shell_println(&alloc::format!("chmod: {}: {:?}", path, e)),
            },
            Err(_) => shell_println(&alloc::format!("chmod: {}: not found", path)),
        }
    }
}

/// `chown <uid>[:<gid>] <path>…`: сменить владельца и/или группу узла.
/// группу, `:1000` сохраняет владельца. Принимаются только числовые id — в ядре
pub(super) fn cmd_chown(_ctx: &mut ShellCtx, args: &[&str]) {
    if args.len() < 2 {
        shell_println("chown: usage: chown UID[:GID] PATH...");
        return;
    }
    let spec = args[0];
    let (uid_part, gid_part) = match spec.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (spec, None),
    };
    let uid = if uid_part.is_empty() {
        None
    } else {
        match uid_part.parse::<u32>() {
            Ok(v) => Some(v),
            Err(_) => {
                shell_println(&alloc::format!(
                    "chown: invalid user: '{}' (numeric uid expected)",
                    uid_part
                ));
                return;
            }
        }
    };
    let gid = match gid_part {
        None => None,
        Some("") => None,
        Some(g) => match g.parse::<u32>() {
            Ok(v) => Some(v),
            Err(_) => {
                shell_println(&alloc::format!(
                    "chown: invalid group: '{}' (numeric gid expected)",
                    g
                ));
                return;
            }
        },
    };
    if uid.is_none() && gid.is_none() {
        shell_println("chown: usage: chown UID[:GID] PATH...");
        return;
    }
    for raw in &args[1..] {
        let path = resolve_arg(raw);
        match crate::vfs::lookup_path(&path) {
            Ok(node) => {
                let (cur_uid, cur_gid) = node.owner();
                let new_uid = uid.unwrap_or(cur_uid);
                let new_gid = gid.unwrap_or(cur_gid);
                match node.set_owner(new_uid, new_gid) {
                    Ok(()) => {}
                    Err(crate::vfs::VfsError::NotSupported) => {
                        shell_println(&alloc::format!(
                            "chown: {}: operation not supported (no on-disk owner)",
                            path
                        ));
                    }
                    Err(e) => shell_println(&alloc::format!("chown: {}: {:?}", path, e)),
                }
            }
            Err(_) => shell_println(&alloc::format!("chown: {}: not found", path)),
        }
    }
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

/// `pkg <host> <path> [port]`: скачать `.deb` по HTTP и установить его файлы на
pub(super) fn cmd_pkg(_ctx: &mut ShellCtx, _args: &[&str]) {
    shell_println(
        "pkg: direct unsigned package installation has been retired; use ppkg install <name>",
    );
}

#[cfg(feature = "kernel_pkg_reference")]
fn cmd_pkg_reference(_ctx: &mut ShellCtx, args: &[&str]) {
    if args.len() < 2 {
        shell_println("usage: pkg <host> <path> [port]");
        shell_println("  downloads a .deb over HTTP and installs it under /mnt");
        shell_println("  note: only gzip-compressed .deb data is supported (not xz/zstd)");
        shell_println("  tip: for name-based installs with dependency resolution, use `ppkg`");
        return;
    }
    let host = args[0];
    let path = args[1];
    let port: u16 = if args.len() >= 3 {
        match args[2].parse() {
            Ok(p) => p,
            Err(_) => {
                shell_println(&alloc::format!("pkg: invalid port '{}'", args[2]));
                return;
            }
        }
    } else {
        80
    };

    shell_println(&alloc::format!(
        "pkg: downloading http://{}:{}{} ...",
        host,
        port,
        path
    ));
    let bytes = match crate::net::http_fetch::fetch_deb(host, port, path) {
        Ok(b) => b.0,
        Err(e) => {
            shell_println(&alloc::format!("pkg: download failed: {:?}", e));
            return;
        }
    };
    shell_println(&alloc::format!("pkg: downloaded {} bytes", bytes.len()));

    // Разобрать `ar`-контейнер .deb и найти его члены.
    let members = match crate::pkg::deb::parse_ar(&bytes) {
        Ok(m) => m,
        Err(e) => {
            shell_println(&alloc::format!("pkg: not a valid .deb: {:?}", e));
            return;
        }
    };
    let deb = match crate::pkg::deb::locate_members(&members) {
        Ok(d) => d,
        Err(e) => {
            shell_println(&alloc::format!("pkg: malformed .deb: {:?}", e));
            return;
        }
    };

    // Распаковать член data.tar (gzip, xz или zstd).
    let comp = match crate::pkg::deb::compression_of(deb.data.name) {
        Ok(c) => c,
        Err(e) => {
            shell_println(&alloc::format!("pkg: {:?}", e));
            return;
        }
    };
    let tar = match crate::pkg::deb::decompress_data(&deb.data, comp) {
        Ok(t) => t,
        Err(e) => {
            shell_println(&alloc::format!(
                "pkg: cannot decompress {} ({:?}); supported: gzip/xz/zstd .deb",
                deb.data.name,
                e
            ));
            return;
        }
    };

    // Перечислить и установить regular files на ext2 под /mnt.
    let entries = match crate::pkg::tar::read_tar(&tar) {
        Ok(e) => e,
        Err(e) => {
            shell_println(&alloc::format!("pkg: bad data.tar: {:?}", e));
            return;
        }
    };
    match crate::pkg::install_fs::install_data_tar(&entries, "/mnt") {
        Ok(n) => {
            shell_println(&alloc::format!("pkg: installed {} files under /mnt", n));
            if let Ok(node) = crate::vfs::lookup_path("/mnt") {
                node.sync();
            }
            shell_println("pkg: done. Run an installed binary with: lxrun /mnt/<path>");
        }
        // `Display` называет отвергнутый путь и причину; installer уже выдал
        Err(e) => shell_println(&alloc::format!("pkg: install failed: {}", e)),
    }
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
pub(super) fn cmd_jobs(_ctx: &mut ShellCtx, _args: &[&str]) {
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
pub(super) fn cmd_bg(_ctx: &mut ShellCtx, _args: &[&str]) {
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
pub(super) fn cmd_fg(_ctx: &mut ShellCtx, _args: &[&str]) {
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
fn is_linux_elf(path: &str) -> bool {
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
pub(super) fn find_path_program(name: &str, dirs: &[&str]) -> Option<String> {
    for candidate in super::lxpath::candidates(name, dirs) {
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
pub(super) fn cmd_lxrun(_ctx: &mut ShellCtx, args: &[&str]) {
    let (env, args) = super::lxpath::launch_env(&lxrun_env(), args);
    if args.is_empty() {
        shell_println("usage: lxrun [NAME=value ...] [path|program] [args...]");
        shell_println("  path     absolute/relative path to a Linux ELF, as before");
        shell_println(&alloc::format!(
            "  program  bare name searched in PATH (default {})",
            super::lxpath::DEFAULT_PATH
        ));
        return;
    }
    let name = args[0];
    let path = if super::lxpath::is_bare_name(name) {
        let dirs = super::lxpath::search_dirs(env_path(&env));
        match find_path_program(name, &dirs) {
            Some(path) => path,
            None => {
                shell_println(&alloc::format!(
                    "lxrun: {}: not found in PATH (searched: {})",
                    name,
                    super::lxpath::display_dirs(&dirs)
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
pub(super) fn run_pipeline(stages: &super::pipeline::Pipeline) {
    use crate::task::fd::{FdTable, PipeEndpoint};
    use crate::task::{compat, process, scheduler};

    let mut programs = Vec::with_capacity(stages.len());
    let mut names = Vec::new();
    for words in stages {
        let args: Vec<_> = words.iter().map(String::as_str).collect();
        let (env, argv) = match args.strip_prefix(&["lxrun"]) {
            Some(rest) => super::lxpath::launch_env(&lxrun_env(), rest),
            None => (lxrun_env().to_vec(), args.as_slice()),
        };
        let Some(&name) = argv.first() else {
            shell_println("pipeline: lxrun needs a program");
            return;
        };
        let path = if super::lxpath::is_bare_name(name) {
            let dirs = super::lxpath::search_dirs(env_path(&env));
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
            super::jobs::record(leader, leader, names.join(" | "), members.clone());
            foreground_wait(leader, leader, &members);
        }
        Err((path, e)) => shell_println(&format!("pipeline: {}: {:?}", path, e)),
    }
}

/// Общий запуск Linux-программы для `lxrun` и shell-fallback'а диспетчера.
pub(super) fn run_lxrun(path: &str, args: &[&str]) {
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

/// `ppkg <subcommand> ...`: пакетный менеджер по именам.
pub(super) fn cmd_apt(_ctx: &mut ShellCtx, args: &[&str]) {
    if !cfg!(feature = "network_packages")
        && args
            .first()
            .is_some_and(|cmd| matches!(*cmd, "update" | "install"))
    {
        shell_println("ppkg: network package installation is disabled in this build");
        return;
    }
    const PROGRAM: &str = "/mnt/usr/bin/ppkg";
    if !is_linux_elf(PROGRAM) {
        shell_println("ppkg: userspace executable missing: /mnt/usr/bin/ppkg");
        shell_println("build with python3 tools/build-ppkg.py and include it in the system image");
        return;
    }
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(PROGRAM);
    argv.extend_from_slice(args);
    run_lxrun(PROGRAM, &argv);
}

#[cfg(feature = "kernel_pkg_reference")]
fn cmd_apt_reference(_ctx: &mut ShellCtx, args: &[&str]) {
    if args.is_empty() {
        apt_usage();
        return;
    }
    match args[0] {
        "update" => cmd_apt_update(),
        "install" => cmd_apt_install(&args[1..]),
        "show" => cmd_apt_show(&args[1..]),
        "list" => cmd_apt_list(&args[1..]),
        "setmirror" => cmd_apt_setmirror(&args[1..]),
        other => {
            shell_println(&alloc::format!("ppkg: unknown subcommand '{}'", other));
            apt_usage();
        }
    }
}

/// Напечатать сводку usage `ppkg`.
#[cfg(feature = "kernel_pkg_reference")]
fn apt_usage() {
    shell_println("usage: ppkg <command> [args]");
    shell_println("  update                  download & parse the package index");
    shell_println("  install [--quiet] [--progress=ansi|cr|plain] <name> [name...]");
    shell_println("                          install package(s) by name + deps, with progress");
    shell_println("  show <name>             show a package's metadata");
    shell_println("  list [substr]           list available package names");
    shell_println("  setmirror [scheme://]<host> [base]  set the mirror");
    shell_println("                          e.g. setmirror https://deb.debian.org /debian");
    shell_println("  transport: network downloads enabled in the development build");
    shell_println(
        "             https: server certificate verified (chain/SAN/expiry/CertificateVerify)",
    );
    shell_println(
        "             metadata: InRelease/Release.gpg verified against the pinned Debian keys",
    );
    shell_println(
        "                       (subkey binding, expiry/revocation, 2025 clock gate); Packages and",
    );
    shell_println(
        "                       each .deb are checked against the signed SHA-256 before use",
    );
    shell_println("             an unsigned mirror is REFUSED; there is no 'continue anyway' flag");
}

/// `ppkg update`: обновить in-RAM индекс пакетов.
#[cfg(feature = "kernel_pkg_reference")]
fn cmd_apt_update() {
    let cfg = crate::pkg::apt::config();
    if cfg.tls {
        shell_println(
            "ppkg: HTTPS transport: server certificate verified against the committed CA bundle",
        );
    } else {
        shell_println("ppkg: HTTP transport: the mirror is NOT authenticated (cleartext)");
    }
    shell_println(
        "ppkg: metadata will be verified against the pinned Debian archive keys (InRelease/Release.gpg)",
    );
    shell_println(&alloc::format!(
        "ppkg: updating from {}://{}:{}{} ({}/{}/{})",
        cfg.scheme(),
        cfg.host,
        cfg.port,
        cfg.base,
        cfg.suite,
        cfg.component,
        cfg.arch
    ));
    match crate::pkg::apt::update() {
        Ok(n) => {
            super::render::success_line(&alloc::format!("ppkg: done - {} packages available", n))
        }
        Err(e) => {
            super::render::error_line(&alloc::format!("ppkg: update failed: {}", e.message()))
        }
    }
}

/// Parse the `ppkg install` progress flags.
#[cfg(feature = "kernel_pkg_reference")]
fn parse_install_args<'a>(
    args: &'a [&'a str],
) -> Option<(super::ppkg_progress::ProgressMode, Vec<&'a str>)> {
    use super::ppkg_progress::ProgressMode;
    let mut mode: Option<ProgressMode> = None;
    let mut quiet = false;
    let mut names: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        if arg == "--quiet" || arg == "-q" {
            quiet = true;
        } else if arg == "--progress" {
            i += 1;
            let value = args.get(i)?;
            mode = Some(ProgressMode::parse(value)?);
        } else if let Some(value) = arg.strip_prefix("--progress=") {
            mode = Some(ProgressMode::parse(value)?);
        } else if arg.starts_with("--") {
            return None;
        } else {
            names.push(arg);
        }
        i += 1;
    }
    let mode = if quiet {
        ProgressMode::Plain
    } else {
        mode.unwrap_or_else(super::progress::auto_mode)
    };
    Some((mode, names))
}

/// `ppkg install [--quiet] [--progress=ansi|cr|plain] <name> [name2 …]`: разрешить
#[cfg(feature = "kernel_pkg_reference")]
fn cmd_apt_install(args: &[&str]) {
    let Some((mode, names)) = parse_install_args(args) else {
        shell_println(
            "usage: ppkg install [--quiet] [--progress=ansi|cr|plain] <name> [name2 ...]",
        );
        return;
    };
    if names.is_empty() {
        shell_println(
            "usage: ppkg install [--quiet] [--progress=ansi|cr|plain] <name> [name2 ...]",
        );
        return;
    }
    let mut any_installed = false;
    for name in names {
        shell_println(&alloc::format!("ppkg: resolving {} ...", name));
        let mut progress = super::progress::ProgressDriver::new(mode);
        let result = crate::pkg::apt::install_observed(name, &mut progress);
        progress.finish();
        match result {
            Ok(installed) => {
                if installed.is_empty() {
                    shell_println(&alloc::format!(
                        "ppkg: {} is already installed (nothing to do)",
                        name
                    ));
                } else {
                    any_installed = true;
                    super::render::success_line(&alloc::format!(
                        "ppkg: installed {} package(s): {}",
                        installed.len(),
                        installed.join(" ")
                    ));
                }
            }
            Err(e) => super::render::error_line(&alloc::format!("ppkg: {}: {}", name, e.message())),
        }
    }
    if any_installed {
        shell_println("ppkg: run an installed static binary with: lxrun /mnt/<path>");
    }
}

/// `ppkg show <name>`: напечатать метаданные пакета из индекса.
#[cfg(feature = "kernel_pkg_reference")]
fn cmd_apt_show(args: &[&str]) {
    if args.is_empty() {
        shell_println("usage: ppkg show <name>");
        return;
    }
    let name = args[0];
    match crate::pkg::apt::show(name) {
        Some(s) => {
            shell_println(&alloc::format!("Package: {}", s.package));
            shell_println(&alloc::format!("Version: {}", s.version));
            shell_println(&alloc::format!("Architecture: {}", s.arch));
            shell_println(&alloc::format!("Filename: {}", s.filename));
            let depends = if s.depends.is_empty() {
                String::from("(none)")
            } else {
                s.depends.join(", ")
            };
            shell_println(&alloc::format!("Depends: {}", depends));
            shell_println(&alloc::format!("Size: {} bytes", s.size));
        }
        None => {
            if crate::pkg::apt::has_index() {
                shell_println(&alloc::format!("ppkg: no such package '{}'", name));
            } else {
                shell_println("ppkg: no package index - run `ppkg update` first");
            }
        }
    }
}

/// `ppkg list [substr]`: перечислить (подходящие) имена доступных пакетов с ограничением.
#[cfg(feature = "kernel_pkg_reference")]
fn cmd_apt_list(args: &[&str]) {
    let filter = args.first().copied();
    if !crate::pkg::apt::has_index() {
        shell_println("ppkg: no package index - run `ppkg update` first");
        return;
    }
    let names = crate::pkg::apt::list(filter);
    if names.is_empty() {
        shell_println("ppkg: no matching packages");
        return;
    }
    // Ограничить вывод, чтобы полный индекс не залил консоль.
    const MAX_LINES: usize = 100;
    for name in names.iter().take(MAX_LINES) {
        shell_println(name);
    }
    if names.len() > MAX_LINES {
        shell_println(&alloc::format!(
            "... ({} more; narrow with `ppkg list <substr>`)",
            names.len() - MAX_LINES
        ));
    }
}

/// `ppkg setmirror <host> [basepath]`: сменить активное зеркало.
#[cfg(feature = "kernel_pkg_reference")]
fn cmd_apt_setmirror(args: &[&str]) {
    if args.is_empty() {
        shell_println("usage: ppkg setmirror <host> [basepath]");
        return;
    }
    let host = args[0];
    let base = args.get(1).copied();
    crate::pkg::apt::set_mirror(host, base);
    let cfg = crate::pkg::apt::config();
    shell_println(&alloc::format!(
        "ppkg: mirror set to {}://{}:{}{}",
        cfg.scheme(),
        cfg.host,
        cfg.port,
        cfg.base
    ));
    if cfg.tls {
        shell_println(
            "ppkg: transport is HTTPS (TLS 1.3) with fail-closed certificate verification",
        );
        shell_println("ppkg: NOTE: only hosts chaining to the committed CA bundle are accepted (ISRG X1/X2, GTS R1/R4)");
    } else {
        shell_println(
            "ppkg: transport is HTTP (cleartext) -- the mirror and the index are NOT authenticated",
        );
    }
}

/// `df`: ёмкость файловых систем из реестра монтирований VFS.
pub(super) fn cmd_usb(_ctx: &mut ShellCtx, _args: &[&str]) {
    let summary = crate::drivers::xhci::summary();
    let (kb_reports, mouse_reports, unmapped) = crate::drivers::usb_hid::stats();
    if summary.controllers == 0 {
        shell_println("usb: no xHCI controller on the PCI bus");
        shell_println("usb: the kernel drives xHCI only; a PS/2 keyboard needs no driver");
        return;
    }
    if summary.ports == 0 {
        shell_println(&alloc::format!(
            "usb: {} controller(s) found, none could be started (see the boot log)",
            summary.controllers
        ));
        return;
    }
    shell_println(&alloc::format!(
        "usb: {} controller(s), active one {} ports, {} HID device(s), {} report(s)",
        summary.controllers,
        summary.ports,
        summary.devices,
        summary.reports
    ));
    shell_println(&alloc::format!(
        "usb: key reports {}, mouse reports {}, unmapped usages {}",
        kb_reports,
        mouse_reports,
        unmapped
    ));
    // Восстановление endpoint: ненулевой счётчик сбросов — доказательство, что
    shell_println(&alloc::format!(
        "usb: HID endpoint reset(s) {}, bad report(s) {}",
        summary.hid_recoveries,
        summary.hid_bad_reports
    ));
    shell_println("  PORT  PORTSC      CONNECT  ENABLED  POWER  SPEED  LINK");
    for (port, sc) in crate::drivers::xhci::port_status() {
        let (ccs, ped, pp, speed, pls) = crate::drivers::xhci::decode_portsc(sc);
        let speed_text = match speed {
            1 => "full",
            2 => "low",
            3 => "high",
            4 => "super",
            _ => "-",
        };
        shell_println(&alloc::format!(
            "  {:>4}  {:#010x}  {:>7}  {:>7}  {:>5}  {:>5}  {}",
            port,
            sc,
            ccs,
            ped,
            pp,
            speed_text,
            match pls {
                0 => "U0",
                3 => "U3",
                5 => "RxDetect",
                _ => "poll",
            }
        ));
    }
    shell_println("usb: a keyboard shows as `ccs=true` on its port, then `HID device on port N`");
}

/// `disk`: блочные устройства и осознанный путь к отформатированному `/mnt`.
pub(super) fn cmd_disk(_ctx: &mut ShellCtx, args: &[&str]) {
    crate::shell::disk::cmd(args);
}

/// `mount …`: честная заглушка — shell не монтирует, и это не «нет mount(2)».
///
/// `mount(2)` (nr 165) и `umount2(2)` (nr 166) в ядре есть, но это root-only
/// контракт для USB pagh-томов (`usbNpM` → `/usbNpM`), и вызывает их
/// root-композитор после `ADD` из `/dev/uevent`, а не shell: произвольную ФС
/// ядро не монтирует (только pagh-ext2 с WAL), а у shell нет отдельной
/// пользовательской идентичности. Блочные устройства обслуживает `disk`
/// (`list`/`setup`/`mount <n>`/`format <n>`), поэтому заглушка не изображает
/// операцию, а называет рабочую альтернативу и не трогает VFS.

pub(super) fn cmd_mount(_ctx: &mut ShellCtx, _args: &[&str]) {
    shell_println(
        "mount: the shell command is not implemented; mount(2) (nr 165) exists for USB pagh volumes",
    );
    shell_println(
        "mount: the root compositor mounts usbNpM at /usbNpM after an ADD from /dev/uevent",
    );
    shell_println("mount: use `disk list` / `disk mount <n>` for block devices");
}

/// `umount …`: та же заглушка, что [`cmd_mount`] — `umount2(2)` (nr 166) зовёт
/// root-композитор, не shell; `MNT_FORCE` допустим только для dead-устройства.
pub(super) fn cmd_umount(_ctx: &mut ShellCtx, _args: &[&str]) {
    shell_println(
        "umount: the shell command is not implemented; umount2(2) (nr 166) is called by the root compositor",
    );
    shell_println("umount: use `disk` to inspect the mounted ext2 volume");
}

/// Опции `df`: `-h` — двоичные единицы (KiB/MiB/…), `-H` — SI (KB/MB/…).
const DF_OPTIONS: &[OptSpec] = &[getopt::short('h'), getopt::short('H')];

/// Единицы `df`: блоки 1K (по умолчанию), двоичные `-h`, десятичные `-H`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DfUnits {
    Blocks,
    Human1024,
    Human1000,
}

pub(super) fn cmd_df(_ctx: &mut ShellCtx, args: &[&str]) {
    let mut units = DfUnits::Blocks;
    let parsed = match getopt::parse(args, DF_OPTIONS) {
        Ok(parsed) => parsed,
        Err(e) => {
            shell_println(&alloc::format!("df: {}", e));
            shell_println("df: usage: df [-h] [-H]");
            return;
        }
    };
    for item in parsed {
        match item {
            GetoptItem::Opt { spec, .. } => match spec.short {
                // Как coreutils: последний из -h/-H задаёт единицы.
                Some('h') => units = DfUnits::Human1024,
                Some('H') => units = DfUnits::Human1000,
                _ => {}
            },
            GetoptItem::Operand(extra) => {
                shell_println(&alloc::format!("df: unexpected operand: {}", extra));
                shell_println("df: usage: df [-h] [-H]");
                return;
            }
        }
    }
    let human = units != DfUnits::Blocks;
    if human {
        shell_println("Filesystem       Size   Used  Avail Use% Mounted on");
    } else {
        shell_println("Filesystem     1K-blocks  Used Available Use% Mounted on");
    }
    let size_cell = |bytes: u64| -> alloc::string::String {
        match units {
            DfUnits::Blocks => alloc::format!("{}", bytes),
            DfUnits::Human1024 => human_size(bytes.saturating_mul(1024)),
            DfUnits::Human1000 => si_size(bytes.saturating_mul(1024)),
        }
    };
    // Байты для строк без fs_stat (ramfs/rootfs `Used`): те же единицы, что у
    let human_cell = |bytes: u64| -> alloc::string::String {
        match units {
            DfUnits::Human1000 => si_size(bytes),
            _ => human_size(bytes),
        }
    };
    for mount in crate::vfs::mount_snapshot() {
        let fs = mount.fs;
        let point = &mount.point;
        let stats = crate::vfs::lookup_path(point)
            .ok()
            .and_then(|node| node.fs_stat());
        match stats {
            Some(s) if s.block_size > 0 => {
                let block_kb = (s.block_size / 1024).max(1);
                let total = s.blocks_total.saturating_mul(block_kb);
                let free = s.blocks_free.saturating_mul(block_kb);
                let used = total.saturating_sub(free);
                let pct = if total == 0 {
                    0
                } else {
                    used.saturating_mul(100) / total
                };
                if human {
                    shell_println(&format!(
                        "{:<12} {:>11} {:>9} {:>11} {:>3}% {}",
                        fs,
                        size_cell(total),
                        size_cell(used),
                        size_cell(free),
                        pct,
                        point
                    ));
                } else {
                    shell_println(&format!(
                        "{:<12} {:>9} {:>5} {:>9} {:>3}% {}",
                        fs, total, used, free, pct, point
                    ));
                }
            }
            // Ёмкости для отчёта нет (контракт VFS: `fs_stat() == None`). Ramfs
            _ => {
                let used = crate::vfs::lookup_path(point)
                    .ok()
                    .map(|node| tree_bytes(&node, 0))
                    .unwrap_or(0);
                if matches!(fs, "ramfs" | "rootfs") && used > 0 {
                    if human {
                        shell_println(&format!(
                            "{:<12} {:>11} {:>9} {:>11} {:>3}% {}",
                            fs,
                            "-",
                            human_cell(used),
                            "-",
                            "-",
                            point
                        ));
                    } else {
                        shell_println(&format!(
                            "{:<12} {:>9} {:>5} {:>9} {:>3}% {}",
                            fs,
                            "-",
                            used.div_ceil(1024),
                            "-",
                            "-",
                            point
                        ));
                    }
                } else if human {
                    shell_println(&format!(
                        "{:<12} {:>11} {:>9} {:>11} {:>3}% {}",
                        fs, "-", "-", "-", "-", point
                    ));
                } else {
                    shell_println(&format!(
                        "{:<12} {:>9} {:>5} {:>9} {:>3}% {}",
                        fs, "-", "-", "-", "-", point
                    ));
                }
            }
        }
    }
}

/// Байты, удерживаемые `node` и всем под ним, в ramfs-дереве.
/// Используется `df` для ФС без учёта ёмкости (см. контракт VFS `fs_stat`): они
fn tree_bytes(node: &alloc::sync::Arc<dyn crate::vfs::VfsNode>, depth: usize) -> u64 {
    const MAX_DEPTH: usize = 8;
    if depth > MAX_DEPTH {
        return 0;
    }
    if !node.is_directory() {
        return node.size();
    }
    let Ok(children) = node.readdir() else {
        return 0;
    };
    children
        .iter()
        .map(|child| tree_bytes(child, depth + 1))
        .fold(0u64, |acc, n| acc.saturating_add(n))
}

/// Форматировать число байт как `-h`: двоичные единицы, один знак после точки
pub(crate) fn human_size(bytes: u64) -> alloc::string::String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return alloc::format!("{} B", bytes);
    }
    let mut scale: u64 = 1024;
    let mut unit = 0usize;
    while unit + 1 < UNITS.len() && bytes / scale >= 1024 {
        scale *= 1024;
        unit += 1;
    }
    let whole = bytes / scale;
    let remainder = bytes % scale;
    // Округлить до десятых, чтобы 1023.96 MiB печаталось как 1024.0 MiB, а не 1023.9.
    let tenths = (remainder * 10 + scale / 2) / scale;
    if tenths >= 10 {
        alloc::format!("{}.0 {}", whole + 1, UNITS[unit])
    } else {
        alloc::format!("{}.{} {}", whole, tenths, UNITS[unit])
    }
}

/// Форматировать число байт как `-H` (`df --si`): десятичные единицы
pub(crate) fn si_size(bytes: u64) -> alloc::string::String {
    const UNITS: [&str; 5] = ["K", "M", "G", "T", "P"];
    if bytes < 1000 {
        return alloc::format!("{} B", bytes);
    }
    let mut scale: u64 = 1000;
    let mut unit = 0usize;
    while unit + 1 < UNITS.len() && bytes / scale >= 1000 {
        scale *= 1000;
        unit += 1;
    }
    let whole = bytes / scale;
    let remainder = bytes % scale;
    let tenths = (remainder * 10 + scale / 2) / scale;
    if tenths >= 10 {
        alloc::format!("{}.0 {}", whole + 1, UNITS[unit])
    } else {
        alloc::format!("{}.{} {}", whole, tenths, UNITS[unit])
    }
}

/// `free`: использование физической памяти и кучи ядра.
pub(super) fn cmd_free(_ctx: &mut ShellCtx, args: &[&str]) {
    let mut human = false;
    for a in args {
        if *a == "-h" {
            human = true;
        } else {
            shell_println(&alloc::format!("free: unknown option: {}", a));
            shell_println("free: usage: free [-h]");
            return;
        }
    }
    const PAGE_SIZE: usize = 4096;
    let total = crate::memory::pmm::total_frames().saturating_mul(PAGE_SIZE) as u64;
    let free = crate::memory::pmm::free_frames().saturating_mul(PAGE_SIZE) as u64;
    let used = total.saturating_sub(free);
    let (heap_size, heap_used, heap_free) = crate::memory::heap::stats();
    let (heap_size, heap_used, heap_free) = (heap_size as u64, heap_used as u64, heap_free as u64);

    // Заголовок форматируется теми же ширинами, что строки, чтобы колонки не
    shell_println(&format!(
        "{:<6} {:>13} {:>12} {:>12} {:>12} {:>12}",
        "", "total", "used", "free", "shared", "buffers"
    ));
    let cell = |v: u64| -> alloc::string::String {
        if human {
            human_size(v)
        } else {
            alloc::format!("{}", v / 1024)
        }
    };
    shell_println(&format!(
        "{:<6} {:>13} {:>12} {:>12} {:>12} {:>12}",
        "Mem:",
        cell(total),
        cell(used),
        cell(free),
        cell(0),
        cell(0)
    ));
    shell_println(&format!(
        "{:<6} {:>13} {:>12} {:>12}",
        "Swap:",
        cell(0),
        cell(0),
        cell(0)
    ));
    shell_println(&format!(
        "{:<6} {:>13} {:>12} {:>12}",
        "Heap:",
        cell(heap_size),
        cell(heap_used),
        cell(heap_free)
    ));
}

/// `ps`: живая таблица compat-процессов, отрисованная из `/proc/<pid>/*`.
const PS_OPTIONS: &[OptSpec] = &[getopt::short('e'), getopt::short('f')];

/// Прочитать effective uid процесса из `/proc/<pid>/status` (`Uid:` — четыре
fn proc_effective_uid(pid: u64) -> Option<u32> {
    let mut buf = [0u8; 512];
    let len = crate::vfs::lookup_path(&format!("/proc/{pid}/status"))
        .ok()
        .and_then(|node| node.read(0, &mut buf).ok())
        .unwrap_or(0);
    let text = core::str::from_utf8(&buf[..len]).ok()?;
    let line = text.lines().find(|line| line.starts_with("Uid:"))?;
    line.split_whitespace().nth(2)?.parse().ok()
}

/// `ps [-e] [-f]`: процессы compat и потоки ядра.
pub(super) fn cmd_ps(_ctx: &mut ShellCtx, args: &[&str]) {
    let mut full = false;
    let parsed = match getopt::parse(args, PS_OPTIONS) {
        Ok(parsed) => parsed,
        Err(e) => {
            shell_println(&alloc::format!("ps: {}", e));
            shell_println("ps: usage: ps [-e] [-f]");
            return;
        }
    };
    for item in parsed {
        match item {
            GetoptItem::Opt { spec, .. } => match spec.short {
                // `-e` — «все процессы»: это и есть единственный режим.
                Some('e') => {}
                Some('f') => full = true,
                _ => {}
            },
            GetoptItem::Operand(extra) => {
                shell_println(&alloc::format!("ps: unexpected operand: {}", extra));
                shell_println("ps: usage: ps [-e] [-f]");
                return;
            }
        }
    }
    if full {
        shell_println("  UID   PID  PPID STAT COMMAND");
    } else {
        shell_println("  PID  PPID STAT COMMAND");
    }
    // Потоки ядра (сам shell, диспетчер ввода `inputd`, сетевой насос `netd`,
    let kernel_tasks = crate::task::scheduler::task_names_snapshot();
    let mut pids = crate::task::compat::compat_pid_tgid_snapshot();
    pids.sort_by_key(|(pid, _tgid)| *pid);
    let compat_pids: alloc::collections::BTreeSet<u64> = pids.iter().map(|(p, _)| *p).collect();
    for (pid, _tgid) in pids.iter().copied() {
        let mut stat_buf = [0u8; 512];
        let stat_len = crate::vfs::lookup_path(&format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|node| node.read(0, &mut stat_buf).ok())
            .unwrap_or(0);
        let stat = core::str::from_utf8(&stat_buf[..stat_len]).unwrap_or("");
        let (comm, state, ppid) =
            if let (Some(open), Some(close)) = (stat.find('('), stat.rfind(')')) {
                let comm = &stat[open + 1..close];
                let mut fields = stat[close + 1..].trim_start().split(' ');
                (
                    comm,
                    fields.next().unwrap_or("?"),
                    fields.next().unwrap_or("0"),
                )
            } else {
                ("?", "?", "0")
            };
        let mut cmdline = [0u8; 256];
        let cmd_len = crate::vfs::lookup_path(&format!("/proc/{pid}/cmdline"))
            .ok()
            .and_then(|node| node.read(0, &mut cmdline).ok())
            .unwrap_or(0);
        let tokens = || {
            cmdline[..cmd_len]
                .split(|b| *b == 0)
                .filter(|token| !token.is_empty())
        };
        let argv0 = tokens().next().unwrap_or(&[]);
        let command = if argv0.is_empty() {
            format!("[{comm}]")
        } else if full {
            // `-f`: вся командная строка, а не только имя программы.
            let mut joined = String::new();
            for (i, token) in tokens().enumerate() {
                if i > 0 {
                    joined.push(' ');
                }
                joined.push_str(core::str::from_utf8(token).unwrap_or("?"));
            }
            joined
        } else {
            let text = core::str::from_utf8(argv0).unwrap_or(comm);
            String::from(text.rsplit('/').next().unwrap_or(text))
        };
        if full {
            let uid = proc_effective_uid(pid)
                .map(|uid| alloc::format!("{}", uid))
                .unwrap_or_else(|| String::from("-"));
            shell_println(&format!(
                "{:>5} {:>5} {:>5} {:>4} {}",
                uid, pid, ppid, state, command
            ));
        } else {
            shell_println(&format!("{:>5} {:>5} {:>4} {}", pid, ppid, state, command));
        }
    }
    for (pid, name) in kernel_tasks {
        if compat_pids.contains(&pid) {
            continue; // a thread with compat state was already rendered from /proc
        }
        // `T` — остановленное состояние, точно как в /proc/<pid>/stat; всё
        let state = if crate::task::scheduler::is_stopped(pid) {
            "T"
        } else {
            "R"
        };
        if full {
            // У kernel-потока нет записи в /proc: uid честно неизвестен.
            shell_println(&format!(
                "{:>5} {:>5} {:>5} {:>4} [{}]",
                "-", pid, 0, state, name
            ));
        } else {
            shell_println(&format!("{:>5} {:>5} {:>4} [{}]", pid, 0, state, name));
        }
    }
}
