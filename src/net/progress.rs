//! Однострочный прогресс-бар загрузки на месте для загрузчиков пакетов.

#![allow(dead_code)]

use alloc::format;
use alloc::string::String;
use core::sync::atomic::{AtomicBool, Ordering};

/// Видимая ширина в клетках бара `[####    ]`.
const BAR_WIDTH: usize = 28;

/// Нарисована ли сейчас строка прогресса (чтобы [`finish`] знал, что её надо
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Форматировать число байт как короткую строку `B`/`KiB`/`MiB` с одним знаком
/// после точки. Только целые числа, panic-free. Локальная копия (держится
fn human(n: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if n >= MIB {
        format!("{}.{} MiB", n / MIB, (n % MIB) * 10 / MIB)
    } else if n >= KIB {
        format!("{}.{} KiB", n / KIB, (n % KIB) * 10 / KIB)
    } else {
        format!("{} B", n)
    }
}

/// Построить строку прогресса для `received` байт из необязательного `total`
pub fn line(received: u64, total: Option<u64>) -> String {
    match total {
        Some(total) if total > 0 => {
            let recv = received.min(total);
            let filled = (BAR_WIDTH as u64 * recv / total) as usize;
            let pct = 100 * recv / total;
            let mut bar = String::with_capacity(BAR_WIDTH);
            for i in 0..BAR_WIDTH {
                bar.push(if i < filled { '#' } else { ' ' });
            }
            format!(
                "  [{}] {:>3}%  {} / {}    ",
                bar,
                pct,
                human(recv),
                human(total)
            )
        }
        _ => format!("  downloading {} ...    ", human(received)),
    }
}

/// Перерисовать прогресс `text` на месте (ведущий `\r`, без newline) в serial и
pub fn show(text: &str) {
    ACTIVE.store(true, Ordering::Relaxed);
    crate::kprint!("\r{}", text);
    // Пока зеркало лога framebuffer на паузе (фоновый provisioning), бар
    if !crate::log::fb_mirror_paused() {
        crate::fb_print!("\r{}", text);
    }
}

/// Завершить текущую строку прогресса newline, если она рисовалась. Иначе no-op,
pub fn finish() {
    if ACTIVE.swap(false, Ordering::Relaxed) {
        crate::kprintln!("");
        if !crate::log::fb_mirror_paused() {
            crate::fb_println!("");
        }
    }
}
