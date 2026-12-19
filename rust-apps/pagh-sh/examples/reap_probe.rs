//! Только гостевая приёмка: проверяет wait именно в процессе-родителе.
//! Не добавляет диагностический режим в пользовательский shell.

use std::io;

use pagh_sh::shell::{Control, Shell};

unsafe extern "C" {
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
}

fn main() {
    let mut shell = Shell::default();
    let mut ok = true;
    for _ in 0..8 {
        for (command, expected) in [
            ("/mnt/sh_probe code 0", 0),
            ("/mnt/sh_probe code 7", 7),
            ("/mnt/sh_probe code 127", 127),
            ("/mnt/no-such-sh-command", 127),
            ("/mnt/sh_noexec", 126),
            ("/mnt/sh_badelf", 126),
        ] {
            ok &= shell.run_line(command) == Control::Continue;
            ok &= shell.last_status() == expected;
            let mut status = 0;
            // SAFETY: status — доступный i32. pid=-1 запрашивает только наших
            // детей; WNOHANG=1 не блокирует, даже если spawn/wait сломан.
            let result = unsafe { waitpid(-1, &mut status, 1) };
            let errno = io::Error::last_os_error().raw_os_error();
            if result != -1 || errno != Some(10) {
                eprintln!("SPROBE reap child={result} errno={errno:?} FAIL");
                ok = false;
            }
        }
    }
    println!("SPROBE parent ECHILD {}", if ok { "PASS" } else { "FAIL" });
    std::process::exit(i32::from(!ok));
}
