//! 8042 (i8042) controller drain — the single reader of the PS/2 byte stream.
//! ПОЧЕМУ ОТДЕЛЬНЫЙ МОДУЛЬ. PS/2-байты приходят в один общий выходной буфер
//! QEMU) переполняется, новые байты отбрасываются, поток пакетов рвётся — и
//! ПОЧЕМУ ПОД СПИНЛОКОМ. Задача (`inputd`) и IRQ-обработчик не должны делить

use x86_64::instructions::port::Port;

use crate::sync::spinlock::Spinlock;

/// Статусный порт 8042 (только чтение).
const STATUS_PORT: u16 = 0x64;
/// Порто данных 8042: байты устройства → хост.
const DATA_PORT: u16 = 0x60;
/// Бит 0 статуса: выходной буфер полон (есть байт для чтения).
const STATUS_OBF: u8 = 0x01;
/// Бит 5 статуса: байт пришёл от AUX-устройства (мыши).
const STATUS_AUX: u8 = 0x20;
/// Предохранитель от зацикливания на сломанном/виртуальном контроллере.
const MAX_BYTES: usize = 64;

/// Сериализует «проверить OBF → прочитать DATA» между IRQ и `inputd`.
static PORT_LOCK: Spinlock<()> = Spinlock::new(());

/// Прочитать статус 8042.
/// SAFETY: чтение порта 0x64 — стандартный доступ к статусу 8042; побочных
/// эффектов у чтения нет (это не команда).
fn status() -> u8 {
    unsafe { Port::<u8>::new(STATUS_PORT).read() }
}

/// Прочитать байт данных 8042.
/// SAFETY: вызывается только когда статус сообщил OBF, то есть байт готов;
/// чтение 0x60 снимает его из выходного буфера.
fn data() -> u8 {
    unsafe { Port::<u8>::new(DATA_PORT).read() }
}

/// Выгрести все готовые байты 8042, не возвращаясь в прерванный код между ними.
fn drain_locked() -> usize {
    let mut read = 0usize;
    while read < MAX_BYTES {
        let st = status();
        if st & STATUS_OBF == 0 {
            break;
        }
        let byte = data();
        read += 1;
        if st & STATUS_AUX != 0 {
            crate::drivers::inputd::push_aux(byte);
        } else {
            // Клавиатурный байт идёт через тот же разбор ^C/^Z, что и раньше:
            crate::drivers::ps2_kbd::handle_byte(byte);
        }
    }
    read
}

/// Выгрести 8042 из IRQ-контекста (IRQ1 или IRQ12).
/// гонку с `inputd::poll` (та маскирует IF на время чтения, поэтому обработчик
pub fn irq_drain() {
    let _serial = PORT_LOCK.lock();
    drain_locked();
}

/// Страховочный опрос из потока `inputd` (обычный контекст задачи).
/// исполняется каждый тик, поэтому этот вызов гарантирует, что порт не стоит
pub fn poll() {
    if status() & STATUS_OBF == 0 {
        return;
    }
    let _serial = PORT_LOCK.lock();
    drain_locked();
}
