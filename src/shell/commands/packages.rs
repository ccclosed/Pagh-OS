//! Запуск ppkg и обработчики reference-сборки.

use super::{jobs::is_linux_elf, run_lxrun, shell_println, ShellCtx};
#[cfg(feature = "kernel_pkg_reference")]
use alloc::string::String;
use alloc::vec::Vec;

/// Сохранённое имя старой команды с подсказкой о переходе на `ppkg`.
pub(in crate::shell) fn cmd_pkg(_ctx: &mut ShellCtx, _args: &[&str]) {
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

/// `ppkg <subcommand> ...`: пакетный менеджер по именам.
pub(in crate::shell) fn cmd_apt(_ctx: &mut ShellCtx, args: &[&str]) {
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
        Ok(n) => crate::shell::render::success_line(&alloc::format!(
            "ppkg: done - {} packages available",
            n
        )),
        Err(e) => crate::shell::render::error_line(&alloc::format!(
            "ppkg: update failed: {}",
            e.message()
        )),
    }
}

/// Parse the `ppkg install` progress flags.
#[cfg(feature = "kernel_pkg_reference")]
fn parse_install_args<'a>(
    args: &'a [&'a str],
) -> Option<(crate::shell::ppkg_progress::ProgressMode, Vec<&'a str>)> {
    use crate::shell::ppkg_progress::ProgressMode;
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
        mode.unwrap_or_else(crate::shell::progress::auto_mode)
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
        let mut progress = crate::shell::progress::ProgressDriver::new(mode);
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
                    crate::shell::render::success_line(&alloc::format!(
                        "ppkg: installed {} package(s): {}",
                        installed.len(),
                        installed.join(" ")
                    ));
                }
            }
            Err(e) => {
                crate::shell::render::error_line(&alloc::format!("ppkg: {}: {}", name, e.message()))
            }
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
