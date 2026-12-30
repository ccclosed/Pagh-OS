use ppkg::{
    fs::Dir,
    manager::{self, Config, Lock, Result},
    progress,
    progress_model::ProgressMode,
};
use std::path::PathBuf;

fn run() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut root = PathBuf::from("/mnt");
    let mut suite = None;
    while args
        .first()
        .is_some_and(|a| a == "--root" || a == "--suite")
    {
        if args.len() < 2 {
            return Err("option requires an argument".into());
        }
        let flag = args.remove(0);
        let value = args.remove(0);
        if flag == "--root" {
            root = value.into();
        } else {
            suite = Some(value);
        }
    }
    if args.is_empty() || args[0] == "--help" || args[0] == "help" {
        println!(
            "usage: ppkg [--root PATH] [--suite SUITE] <update|install|show|list|setmirror> [args]"
        );
        println!("  install [--quiet] [--progress=ansi|cr|plain] PACKAGE...");
        println!("  setmirror [https://]HOST[:PORT] [BASE]");
        return Ok(());
    }
    let directory = Dir::open(&root)?;
    let state = manager::state_dir(&directory)?;
    let _lock =
        Lock::acquire(&state).map_err(|e| format!("cannot acquire ppkg transaction lock: {e}"))?;
    let mut config = Config::load(&state)?;
    if let Some(suite) = suite {
        if suite != config.suite {
            config.suite = suite;
            config.save(&state)?;
            manager::invalidate(&state)?;
        }
    }
    match args[0].as_str() {
        "setmirror" if (2..=3).contains(&args.len()) => {
            config.set_mirror(&args[1], args.get(2).map(String::as_str))?;
            manager::invalidate(&state)?;
            config.save(&state)?;
            println!(
                "ppkg: mirror set to {}://{}:{}{}",
                if config.tls { "https" } else { "http" },
                config.host,
                config.port,
                config.base
            );
        }
        "update" if args.len() == 1 => {
            let count = manager::update(&config, &state)?;
            println!("ppkg: done - {count} packages available");
        }
        "install" => {
            let mut quiet = false;
            let mut mode = progress::auto_mode();
            let mut names = Vec::new();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--quiet" | "-q" => quiet = true,
                    "--progress" => {
                        i += 1;
                        mode = args
                            .get(i)
                            .and_then(|s| ProgressMode::parse(s))
                            .ok_or("invalid progress mode")?;
                    }
                    s if s.starts_with("--progress=") => {
                        mode = ProgressMode::parse(&s[11..]).ok_or("invalid progress mode")?;
                    }
                    s if s.starts_with('-') => return Err(format!("unknown option {s}").into()),
                    name => names.push(name.to_owned()),
                }
                i += 1;
            }
            if names.is_empty() {
                return Err("install requires a package name".into());
            }
            manager::install(&config, &state, &directory, &names, quiet, mode)?;
        }
        "show" if args.len() == 2 => {
            let index = manager::load_index(&config, &state)?;
            let record = index
                .get(&args[1])
                .or_else(|| index.get_provider(&args[1]))
                .ok_or("package not found")?;
            println!(
                "Package: {}\nVersion: {}\nArchitecture: {}\nFilename: {}\nSize: {} bytes",
                record.package(),
                record.version(),
                record.arch(),
                record.filename(),
                record.size()
            );
        }
        "list" if args.len() <= 2 => {
            let index = manager::load_index(&config, &state)?;
            for name in index
                .names()
                .filter(|s| args.get(1).is_none_or(|f| s.contains(f)))
            {
                println!("{name}");
            }
        }
        _ => return Err("invalid command or arguments; run ppkg --help".into()),
    }
    Ok(())
}
fn main() {
    if let Err(error) = run() {
        eprintln!("ppkg: {error}");
        std::process::exit(1);
    }
}
