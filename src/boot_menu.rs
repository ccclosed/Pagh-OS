//! The boot-time disk menu: the only place a partition may be formatted.
//! SAFETY RULES THIS ENFORCES
//! * `Enter` never formats and never creates a filesystem: on a mountable volume
//!   it mounts, and on anything else it explains what `F` would do. Formatting

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::drivers::framebuffer;
use crate::drivers::partition::PartitionContent;
use crate::drivers::BlockDevice;
use crate::fs::mount_choice::{self, Action as MountAction};
use crate::shell::keys::{Decoder, KeyEvent};

/// What the operator decided.
pub enum Choice {
    /// Continue with whatever the boot path would have done on its own.
    Skip,
    /// Mount this device at `/mnt`. Never formats, even if the mount fails.
    Mount(Arc<dyn BlockDevice>),
    /// Format this device (ext2 + WAL) and mount it. Only ever returned after a
    Format(Arc<dyn BlockDevice>),
}

/// One row of the menu.
struct Row {
    dev: Arc<dyn BlockDevice>,
    label: String,
    size: String,
    content: String,
    /// Formatting this row destroys a filesystem pagh did not create.
    foreign: bool,
    /// Mounting this row would have pagh write inside somebody else's
    mount_warns: bool,
    /// There is no filesystem here to mount: `F` is the only way in.
    needs_format: bool,
}

/// Seconds the menu waits before taking the safe default.
const TIMEOUT_SECS: u64 = 20;

/// Show the menu when there is something to choose **and nobody has answered yet**.
pub fn run(partitions: &[(Arc<dyn BlockDevice>, PartitionContent)]) -> Choice {
    // Only a RECORDED CHOICE skips the menu. Before this, an already-provisioned
    if let Some((device, choice)) = recorded_choice(partitions) {
        crate::info!(
            "fs: mount choice already recorded ({} on {}); boot disk menu skipped",
            choice.action().name(),
            device
        );
        return Choice::Skip;
    }
    let rows = collect(partitions);
    if rows.is_empty() || !framebuffer::is_initialized() {
        return Choice::Skip;
    }

    // Start on the first row that is not somebody else's filesystem. Candidates
    let mut selected = rows.iter().position(|r| !r.foreign).unwrap_or(0);
    let mut decoder = Decoder::new();
    let mut typed: Option<String> = None;
    let mut message: Option<String> = None;
    let mut remaining = TIMEOUT_SECS;

    loop {
        draw(
            &rows,
            selected,
            typed.as_deref(),
            message.as_deref(),
            remaining,
        );

        // One second at a time: the countdown is redrawn between slices, and a
        let events = wait_ms_polling(1000, &mut decoder);
        // The countdown freezes while a device name is being typed: a format
        if typed.is_none() {
            remaining = remaining.saturating_sub(1);
        }

        for event in events {
            match (&mut typed, event) {
                // Confirmation prompt: collect the device name.
                (Some(buffer), KeyEvent::Char(c)) => {
                    if buffer.len() < 32 {
                        buffer.push(c);
                    }
                }
                (Some(buffer), KeyEvent::Backspace) => {
                    buffer.pop();
                }
                (Some(_), KeyEvent::Escape) => {
                    typed = None;
                    message = Some(String::from("format cancelled"));
                }
                (Some(buffer), KeyEvent::Enter) => {
                    let wanted = rows[selected].dev.name();
                    if buffer.trim() == wanted {
                        return Choice::Format(Arc::clone(&rows[selected].dev));
                    }
                    message = Some(format!("name does not match - expected {}", wanted));
                    typed = None;
                }
                (None, KeyEvent::Up) => selected = selected.saturating_sub(1),
                (None, KeyEvent::Down) => {
                    if selected + 1 < rows.len() {
                        selected += 1;
                    }
                }
                (None, KeyEvent::Enter) => {
                    let row = &rows[selected];
                    if row.mount_warns {
                        // Mounting would write inside somebody else's filesystem.
                        message = Some(String::from(
                            "FOREIGN fs - Enter will not mount it; F formats it (destroys it) or Esc",
                        ));
                    } else if row.needs_format {
                        // Nothing to mount here. Enter must not silently create a
                        message = Some(String::from(
                            "nothing to mount here - F formats it (typing its name is required)",
                        ));
                    } else {
                        return Choice::Mount(Arc::clone(&row.dev));
                    }
                }
                (None, KeyEvent::Char(c)) => match c {
                    'f' | 'F' => {
                        typed = Some(String::new());
                        message = Some(if rows[selected].foreign {
                            String::from("WARNING: FOREIGN fs - formatting DESTROYS its contents")
                        } else {
                            String::from("formatting: type the device name and press Enter")
                        });
                    }
                    's' | 'S' => return Choice::Skip,
                    _ => {}
                },
                (None, KeyEvent::Escape) => return Choice::Skip,
                _ => {}
            }
        }

        if remaining == 0 {
            // The safe default: the boot path's own choice, which mounts a pagh
            return Choice::Skip;
        }
    }
}

/// Read one key, driving every input device the kernel has.
fn poll_key(usb: bool) -> Option<u8> {
    if usb {
        crate::drivers::xhci::poll();
        // `xhci::poll` -> `usb_hid` только КЛАДЁТ переведённые скан-коды в
        crate::drivers::inputd::drain();
    }
    if let Some(byte) = crate::drivers::ps2_kbd::take_scancode() {
        return Some(byte);
    }
    use x86_64::instructions::port::Port;
    // SAFETY: ports 0x60/0x64 are the PS/2 controller's data and status ports;
    // both are reads, and the status byte is checked before the data byte.
    unsafe {
        let mut status: Port<u8> = Port::new(0x64);
        if status.read() & 1 == 0 {
            return None;
        }
        let mut data: Port<u8> = Port::new(0x60);
        Some(data.read())
    }
}

/// Busy-wait for `ms` milliseconds using the PIT, polling the keyboard as it
/// invariant of this kernel), and the menu runs with them off — a deadline
fn wait_ms_polling(ms: u32, decoder: &mut Decoder) -> Vec<KeyEvent> {
    use x86_64::instructions::port::Port;

    const PIT_FREQ: u64 = 1_193_182;
    let mut events = Vec::new();
    for _ in 0..ms {
        // One-millisecond one-shot on channel 2 (mode 0, terminal count).
        let count = (PIT_FREQ / 1000) as u16 - 1;
        // SAFETY: standard PIT ports; the speaker is left off and channel 2 is
        // gated on so the counter runs.
        unsafe {
            let mut cmd: Port<u8> = Port::new(0x43);
            let mut ch2: Port<u8> = Port::new(0x42);
            let mut gate: Port<u8> = Port::new(0x61);
            let saved = gate.read();
            gate.write((saved & !0x02) | 0x01);
            cmd.write(0b1011_0000);
            ch2.write((count & 0xFF) as u8);
            ch2.write((count >> 8) as u8);

            let mut spins = 0u32;
            loop {
                // The xHCI poll costs MMIO reads and a report-ring walk, so it is
                let usb = spins % 256 == 0;
                if let Some(byte) = poll_key(usb) {
                    if let Some(event) = decoder.feed(byte) {
                        events.push(event);
                    }
                }
                if gate.read() & 0x20 != 0 {
                    break;
                }
                spins += 1;
                if spins > 2_000_000 {
                    break; // No PIT: fall through rather than hang the boot.
                }
                core::hint::spin_loop();
            }
            gate.write(saved);
        }
    }
    events
}

/// The recorded mount choice, and the device it was written on.
/// this needs no filesystem: it must run before anything is mounted, because
fn recorded_choice(
    partitions: &[(Arc<dyn BlockDevice>, PartitionContent)],
) -> Option<(String, mount_choice::Choice)> {
    for (dev, _) in partitions {
        if let Some(choice) = recorded_on(&**dev) {
            return Some((String::from(dev.name()), choice));
        }
    }
    for name in ["ram0", "virtio-blk0", "nvme0"] {
        if let Some(dev) = crate::drivers::get_block(name) {
            if let Some(choice) = recorded_on(&*dev) {
                return Some((String::from(dev.name()), choice));
            }
        }
    }
    None
}

/// Read and decode the marker off one device.
fn recorded_on(dev: &dyn BlockDevice) -> Option<mount_choice::Choice> {
    let mut sector = [0u8; mount_choice::SECTOR_BYTES];
    dev.read_block(mount_choice::MARKER_SECTOR, &mut sector)
        .ok()?;
    mount_choice::Choice::decode(&sector)
}

/// Persist the operator's answer on the volume the boot path just mounted.
/// Only a live, writable volume with a confirmed pagh ext2 journal may hold it.
/// must not rewrite the history, and a marker that is already there is proof the
pub fn record_choice(dev: &dyn BlockDevice, action: MountAction) -> bool {
    if dev.is_dead() || dev.is_read_only() {
        crate::warn!(
            "fs: refusing to record the mount choice on unavailable or read-only device {}; the disk menu will ask again",
            dev.name()
        );
        return false;
    }
    if !crate::fs::ext2::Ext2Fs::is_pagh_volume(dev) {
        crate::warn!(
            "fs: refusing to record the mount choice on non-pagh volume {}; the disk menu will ask again",
            dev.name()
        );
        return false;
    }

    let mut sector = [0u8; mount_choice::SECTOR_BYTES];
    if dev
        .read_exact(mount_choice::MARKER_SECTOR, &mut sector)
        .is_err()
    {
        crate::warn!(
            "fs: cannot read the mount-choice sector of {}; the disk menu will ask again",
            dev.name()
        );
        return false;
    }
    if mount_choice::Choice::decode(&sector).is_some() {
        return true;
    }
    // The marker sector is LBA 1. On a device that still carries a partition
    if sector[..8] == *b"EFI PART" {
        crate::warn!(
            "fs: {} carries a partition table at LBA 1; refusing to write the mount choice over it",
            dev.name()
        );
        return false;
    }
    let Some(choice) = mount_choice::Choice::new(action, dev.name()) else {
        crate::warn!(
            "fs: device name {:?} cannot be recorded; the disk menu will ask again",
            dev.name()
        );
        return false;
    };
    if !choice.encode(&mut sector)
        || dev
            .write_exact(mount_choice::MARKER_SECTOR, &sector)
            .is_err()
    {
        crate::warn!(
            "fs: writing the mount-choice marker to {} failed; the disk menu will ask again",
            dev.name()
        );
        return false;
    }
    // Best effort: the marker only has to be durable enough to outlive the next
    let _ = dev.flush_checked();
    crate::info!(
        "fs: mount choice recorded on {} ({})",
        dev.name(),
        action.name()
    );
    true
}

/// Every choice the menu offers: the caller's partitions, plus the RAM disk when
fn collect(partitions: &[(Arc<dyn BlockDevice>, PartitionContent)]) -> Vec<Row> {
    let mut rows: Vec<Row> = partitions
        .iter()
        .map(|(dev, content)| row_for(Arc::clone(dev), *content, false))
        .collect();
    if let Some(ram) = crate::drivers::get_block("ram0") {
        let content = crate::drivers::partition::classify(&*ram);
        rows.push(row_for(ram, content, true));
    }
    rows
}

/// Turn one classified device into a menu row.
fn row_for(dev: Arc<dyn BlockDevice>, content: PartitionContent, in_ram: bool) -> Row {
    let sectors = dev.sector_count();
    let (mut text, foreign, mount_warns, needs_format): (String, bool, bool, bool) = match content {
        PartitionContent::PaghVolume => {
            (String::from("pagh volume (ext2+wal)"), false, false, false)
        }
        PartitionContent::ForeignExt2 => (String::from("FOREIGN fs (ext2/ext4)"), true, true, true),
        PartitionContent::Blank => (String::from("empty"), false, false, true),
        PartitionContent::Other => (String::from("unknown data"), true, true, true),
    };
    if in_ram {
        text.push_str(" [RAM]");
    }
    Row {
        label: String::from(dev.name()),
        dev,
        size: format!("{} MiB", sectors * 512 / (1024 * 1024)),
        content: text,
        foreign,
        mount_warns,
        needs_format,
    }
}

/// Paint the whole menu.
fn draw(rows: &[Row], selected: usize, typed: Option<&str>, message: Option<&str>, remaining: u64) {
    let console = framebuffer::console();
    let (fg, _bg) = framebuffer::colors();
    // The accent is the current theme's prompt colour: the menu is drawn before
    let settings = crate::shell::theme::snapshot();
    let accent =
        crate::shell::theme::THEMES[settings.theme % crate::shell::theme::THEMES.len()].prompt;
    let width = console.text_grid().0.min(78);
    let inner = width.saturating_sub(2);

    // EVERY string here is plain ASCII on purpose: the kernel font covers
    console.clear();
    console.set_fg_color(fg);
    crate::fb_println!("+{}+", "-".repeat(inner));
    crate::fb_println!(
        "|{}|",
        center(
            &format!("pagh {} - disk menu", env!("CARGO_PKG_VERSION")),
            inner
        )
    );
    crate::fb_println!("+{}+", "-".repeat(inner));
    crate::fb_println!(
        "|{:<width$}|",
        "  #  device              size       contents",
        width = inner
    );

    for (index, row) in rows.iter().enumerate() {
        // One string per row, printed once: switching the colour between fields
        let text = format!(
            "{}{:>2}  {:<18}{:>9}  {}",
            if index == selected { ">" } else { " " },
            index + 1,
            truncate(&row.label, 18),
            row.size,
            truncate(&row.content, inner.saturating_sub(36)),
        );
        console.set_fg_color(if index == selected { accent } else { fg });
        crate::fb_println!("|{:<width$}|", text, width = inner);
    }
    console.set_fg_color(fg);
    crate::fb_println!("+{}+", "-".repeat(inner));

    match typed {
        Some(buffer) => {
            // The message is the warning here ("formatting DESTROYS ..."), so it
            if let Some(text) = message {
                crate::fb_println!("  {}", text);
            } else {
                crate::fb_println!();
            }
            crate::fb_println!(
                "  CONFIRM: type the device name exactly, then Enter - {}",
                rows[selected].dev.name()
            );
            console.set_fg_color(accent);
            crate::fb_println!("  > {}", buffer);
            console.set_fg_color(fg);
        }
        None => {
            crate::fb_println!(
                "  Up/Down select  Enter mount  F format  Esc skip  (nothing is auto-formatted)"
            );
            if let Some(text) = message {
                crate::fb_println!("  {}", text);
            } else {
                crate::fb_println!();
            }
        }
    }

    // The countdown line exists only when the menu is idle. While the confirmation
    if typed.is_none() {
        let footer = if rows.iter().any(|r| r.content.starts_with("pagh volume")) {
            format!(
                "  no key in {}s: use the pagh volume (no formatting)",
                remaining
            )
        } else {
            format!(
                "  no key in {}s: continue unchanged (no formatting)",
                remaining
            )
        };
        crate::fb_println!("{}", footer);
    }
    // The field report for a machine with no serial port: one line that says
    crate::fb_println!();
    crate::fb_println!("  {}", crate::drivers::input_summary());
    if typed.is_none() && !crate::drivers::any_keyboard() {
        crate::fb_println!(
            "  NO KEYBOARD DETECTED - the menu will continue unchanged when it times out"
        );
    }
    framebuffer::flush();
}

/// Centre `text` in a field of `width` characters.
fn center(text: &str, width: usize) -> String {
    let len = text.chars().count();
    if len >= width {
        return truncate(text, width);
    }
    let pad = (width - len) / 2;
    format!("{}{}", " ".repeat(pad), text)
}

/// Truncate to `width` characters (byte-safe for the ASCII/UTF-8 mix used here).
fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return String::from(text);
    }
    text.chars()
        .take(width.saturating_sub(1))
        .collect::<String>()
        + "…"
}
