//! Обход каталогов, чтение и изменение содержимого и метаданных файлов.

use super::{getopt, resolve_arg, shell_print_bytes, shell_println, GetoptItem, OptSpec, ShellCtx};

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

/// `pwd` (R4.2): напечатать абсолютный текущий рабочий каталог.
pub(in crate::shell) fn cmd_pwd(_ctx: &mut ShellCtx, _args: &[&str]) {
    shell_println(&crate::shell::path::cwd());
}

/// `cd [path]`: сменить текущий рабочий каталог shell.
pub(in crate::shell) fn cmd_cd(_ctx: &mut ShellCtx, args: &[&str]) {
    if args.is_empty() {
        // Нет аргумента: сбросить в домашний дефолт `/` (R4.4).
        crate::shell::path::set_cwd("/");
        return;
    }

    let target = crate::shell::path::resolve(&crate::shell::path::cwd(), args[0]);
    match crate::vfs::lookup_path(&target) {
        Ok(node) => {
            if node.is_directory() {
                crate::shell::path::set_cwd(&target);
            } else {
                crate::shell::render::error_line(&alloc::format!(
                    "cd: {}: not a directory",
                    args[0]
                ));
            }
        }
        Err(_) => {
            crate::shell::render::error_line(&alloc::format!("cd: {}: not found", args[0]));
        }
    }
}

/// Опции `ls`: `-l` длинная форма, `-a` совместимость.
const LS_OPTIONS: &[OptSpec] = &[getopt::short('l'), getopt::short('a')];

/// `ls [-l] [-a] [path]`: перечислить записи каталога (каталоги с завершающим
/// `-l` — режим, ссылки, владелец/группа, размер, имя. `-a` принимается ради
pub(in crate::shell) fn cmd_ls(_ctx: &mut ShellCtx, args: &[&str]) {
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
        None => crate::shell::path::cwd(),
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
pub(in crate::shell) fn cmd_tree(_ctx: &mut ShellCtx, args: &[&str]) {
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
        None => crate::shell::path::cwd(),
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
pub(in crate::shell) fn cmd_cat(_ctx: &mut ShellCtx, args: &[&str]) {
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
                let out = crate::shell::cat::stream(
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
pub(in crate::shell) fn cmd_mkdir(_ctx: &mut ShellCtx, args: &[&str]) {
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
pub(in crate::shell) fn cmd_touch(_ctx: &mut ShellCtx, args: &[&str]) {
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
pub(in crate::shell) fn cmd_write(_ctx: &mut ShellCtx, args: &[&str]) {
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
pub(in crate::shell) fn cmd_rm(_ctx: &mut ShellCtx, args: &[&str]) {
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
pub(in crate::shell) fn cmd_sync(_ctx: &mut ShellCtx, _args: &[&str]) {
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
pub(in crate::shell) fn cmd_fscrash(_ctx: &mut ShellCtx, _args: &[&str]) {
    fscrash_demo();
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
pub(in crate::shell) fn cmd_cp(_ctx: &mut ShellCtx, args: &[&str]) {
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
pub(in crate::shell) fn cmd_mv(_ctx: &mut ShellCtx, args: &[&str]) {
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
pub(in crate::shell) fn cmd_stat(_ctx: &mut ShellCtx, args: &[&str]) {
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
pub(in crate::shell) fn cmd_chmod(_ctx: &mut ShellCtx, args: &[&str]) {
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
pub(in crate::shell) fn cmd_chown(_ctx: &mut ShellCtx, args: &[&str]) {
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
