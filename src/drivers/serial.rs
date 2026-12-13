// drivers/serial.rs — драйвер COM1 UART (минимальный, без FIFO)

use core::fmt;
use core::sync::atomic::{AtomicBool, Ordering};
use x86_64::instructions::port::Port;

const COM1: u16 = 0x3F8;

/// Отслеживает, завершил ли [`init`] bring-up COM1.
/// ИНВАРИАНТ: UART по фиксированному базовому адресу `COM1` полностью описывается
static SERIAL_INITIALIZED: AtomicBool = AtomicBool::new(false);

pub fn init() {
    // The UART is addressed entirely by the fixed `COM1` base, so the
    port_write(COM1 + 1, 0x00);
    // Enable DLAB (set baud rate divisor)
    port_write(COM1 + 3, 0x80);
    // Set divisor to 1 (lo byte) 115200 baud
    port_write(COM1 + 0, 0x01);
    // (hi byte)
    port_write(COM1 + 1, 0x00);
    // 8 bits, no parity, one stop bit
    port_write(COM1 + 3, 0x03);
    // Enable FIFO, clear them, with 14-byte threshold
    port_write(COM1 + 2, 0xC7);
    // IRQs enabled, RTS/DSR set
    port_write(COM1 + 4, 0x0B);

    // Publish readiness only after the full bring-up sequence has run, so
    SERIAL_INITIALIZED.store(true, Ordering::Relaxed);
}

fn port_write(addr: u16, value: u8) {
    let mut port: Port<u8> = Port::new(addr);
    // SAFETY: `addr` is a COM1 UART register (`COM1 + offset`); writing a u8 to
    // a 16550-class UART register has no memory-safety effect and is the
    // intended hardware access.
    unsafe {
        port.write(value);
    }
}

/// Loop bound for the transmit-holding-empty wait. A healthy 115200-baud UART
const TX_RETRY_LIMIT: u32 = 1_000_000;
/// Set once after a timed-out wait, so the condition is reported a single
static TX_TIMEOUT_WARNED: AtomicBool = AtomicBool::new(false);

fn write_byte(b: u8) {
    // Mirror the previous `Option`-guarded behavior: do nothing until `init`
    if !SERIAL_INITIALIZED.load(Ordering::Relaxed) {
        return;
    }
    // `Port<u8>` is a zero-cost wrapper over the port number; reconstructing it
    let mut data: Port<u8> = Port::new(COM1);
    // SAFETY: COM1 is a fixed, valid UART base. We poll the line-status
    // register until the transmit-holding register is empty (bit 0x20), then
    // write one byte to the data register — the correct 16550 TX protocol,
    // with a retry bound so a dead UART drops the byte instead of hanging.
    unsafe {
        let mut tries = 0u32;
        while (port_read(COM1 + 5) & 0x20) == 0 {
            tries += 1;
            if tries >= TX_RETRY_LIMIT {
                if !TX_TIMEOUT_WARNED.swap(true, Ordering::Relaxed) {
                    crate::warn!("[SERIAL] COM1 TX stuck (LSR never idle); dropping byte");
                }
                return;
            }
            core::hint::spin_loop();
        }
        data.write(b);
    }
}

fn port_read(addr: u16) -> u8 {
    let mut port: Port<u8> = Port::new(addr);
    // SAFETY: `addr` is a COM1 UART register (`COM1 + offset`); reading a u8
    // from a 16550-class UART register has no memory-safety effect.
    unsafe { port.read() }
}

/// Transmit each byte of `bytes` over COM1 verbatim, in order.
pub fn write_bytes(bytes: &[u8]) {
    for &b in bytes {
        write_byte(b);
    }
}

/// Записать одну строку в serial **мимо** фильтра сессии.
pub fn diag_line(text: &str) {
    write_bytes(text.as_bytes());
    write_byte(b'\n');
}

pub fn _kprint(args: fmt::Arguments) {
    // Окно терминала не эхоит в serial. Serial — общий лог ядра (boot shell,
    if crate::drivers::session::current_try() != crate::drivers::session_route::BOOT_SESSION {
        return;
    }
    use core::fmt::Write;
    struct SerialWriter;
    impl fmt::Write for SerialWriter {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            for b in s.bytes() {
                write_byte(b);
            }
            Ok(())
        }
    }
    SerialWriter.write_fmt(args).ok();
}

#[macro_export]
macro_rules! kprint {
    ($($arg:tt)*) => { $crate::drivers::serial::_kprint(format_args!($($arg)*)); };
}

#[macro_export]
macro_rules! kprintln {
    () => { $crate::kprint!("\n") };
    ($($arg:tt)*) => {{
        $crate::drivers::serial::_kprint(format_args!($($arg)*));
        $crate::drivers::serial::_kprint(format_args!("\n"));
    }};
}

/// Zero-sized serial console handle implementing the [`Console`](crate::drivers::Console)
pub struct SerialConsole;

impl crate::drivers::Console for SerialConsole {
    fn write_str(&self, s: &str) {
        // `write_byte` is private to this module but reachable here since the
        for b in s.bytes() {
            write_byte(b);
        }
    }
}

/// The process-wide serial console handle.
pub static SERIAL_CONSOLE: SerialConsole = SerialConsole;

/// Accessor returning the static serial [`Console`](crate::drivers::Console)
pub fn console() -> &'static SerialConsole {
    &SERIAL_CONSOLE
}
