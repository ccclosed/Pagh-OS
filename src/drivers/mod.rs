// drivers/mod.rs — Device Manager и трейты драйверов

/// Чистое смешивание акцента выделения с фоном клетки (host-тестируемое):
/// выделение меняет только фон, глиф сохраняет свой цвет.
pub mod cell_wash;
/// Чистая геометрия текстовой сетки консоли (клетки 8×18 на экране), host-тестируемая.
pub mod console_layout;
pub mod cursor;
pub mod e1000;
pub mod earlyfb;
/// Очередь evdev-событий и дублирование PS/2/USB-ввода в `/dev/input/event0`.
pub mod evdev;
/// Чистый ABI `fbdev` (`struct fb_var/fix_screeninfo`), host-тестируемый.
pub mod fb_abi;
/// Чистая арифметика offscreen-поверхности (геометрия, разбиение по страницам),
pub mod fb_surface;
pub mod framebuffer;
/// Единый читатель байтового потока 8042 (IRQ1/IRQ12 + страховочный опрос `inputd`).
pub mod i8042;
/// Чистый кодек `struct input_event` + set-1 → Linux keycodes, host-тестируемый.
pub mod input_event;
/// Чистое кольцо сырого ввода (`inputd`-очередь), host-тестируемое.
pub mod input_ring;
/// `inputd`: kernel-поток диспетчеризации PS/2 + USB-HID в evdev/shell-кольцо.
pub mod inputd;
pub mod memdisk;
pub mod nvme;
pub mod nvme_prp;
/// Пиксельная поверхность offscreen-сессии терминального окна.
pub mod offscreen;
pub mod partition;
pub mod pci;
pub mod ps2_kbd;
pub mod ps2_mouse;
pub mod scrollback;
pub mod serial;
/// Реестр консольных сессий: чья задача владеет каким экземпляром консоли.
pub mod session;
/// Чистая маршрутизация «задача → консольная сессия» (host-тестируемая).
pub mod session_route;
pub mod tty;
pub mod usb_desc;
pub mod usb_hid;
pub mod usb_hid_report;
pub mod usb_msc;
pub mod usb_msc_proto;
pub mod usb_rndis;
pub mod usb_rndis_proto;
pub mod usb_scsi;
pub mod usb_storage;
pub mod usb_uevent;
pub mod usb_uevent_abi;
pub mod virtio;
pub mod vt;
/// Чистый ABI `/dev/vtconsole0` (128-байтный заголовок + 16-байтные клетки).
pub mod vt_abi;
/// Чистый переводчик VT-байтов `/dev/vtinput` в PS/2 set-1.
pub mod vt_keys;
/// Указатель терминальных сессий: `/dev/vtmouse*` → состояние мыши сессии.
pub mod vt_mouse;
/// Чистый ABI `/dev/vtmouse*` (16-байтная запись указателя).
pub mod vt_mouse_abi;
/// Чистый ABI `/dev/vtfb1` (24-байтный `VTFBIOGET_INFO` + план `read`).
pub mod vtfb_abi;
/// `/dev/vtinput`: VT-байты → вход kernel-shell.
pub mod vtinput;
/// Разделяемая VT-поверхность (публикация из shell/VT, mmap/read).
pub mod vtsurface;
pub mod xhci;
mod xhci_hub;

use crate::sync::spinlock::Spinlock;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;

/// Приёмник текстовой консоли (serial, framebuffer, ...). Реализации должны
/// быть безопасны при совместном использовании потоками/IRQ-контекстом (внутренняя изменяемость под локом).
pub trait Console: Send + Sync {
    fn write_str(&self, s: &str);
}

/// Трейт драйверов символьных устройств (клавиатура, serial и т.п.).
pub trait CharacterDevice: Send + Sync {
    fn name(&self) -> &str;
    fn read_char(&self) -> Option<u8>;
}

/// Trait for block-device drivers (disk, etc.).
pub trait BlockDevice: Send + Sync {
    fn name(&self) -> &str;
    fn read_block(&self, block: u64, buf: &mut [u8]) -> Result<usize, ()>;
    fn write_block(&self, block: u64, buf: &[u8]) -> Result<usize, ()>;
    /// Total addressable 512-byte sectors reported by the device.
    /// from capacity (e.g. `ext2::format`) must treat `0` as "no capacity
    fn sector_count(&self) -> u64 {
        0
    }

    /// Flush the device's volatile write cache to stable storage (`NVMe FLUSH`,
    /// (issue #15 — on virtio-blk under QEMU ordering effectively holds because
    fn flush(&self) -> Result<(), ()> {
        Ok(())
    }

    /// Устройство физически исчезло (hot-unplug). `umount2` на мёртвом
    /// устройстве не может сделать clean flush и обязан сообщить `unclean`.
    fn is_dead(&self) -> bool {
        false
    }
}

/// Global device registry.
pub struct DeviceManager {
    chars: BTreeMap<String, Arc<dyn CharacterDevice>>,
    blocks: BTreeMap<String, Arc<dyn BlockDevice>>,
}

static DEVICE_MANAGER: Spinlock<DeviceManager> = Spinlock::new(DeviceManager {
    chars: BTreeMap::new(),
    blocks: BTreeMap::new(),
});

impl DeviceManager {
    pub fn register_char(&mut self, dev: Arc<dyn CharacterDevice>) {
        let name = String::from(dev.name());
        crate::debug!("[DEVMGR] Register char device: {}", name);
        self.chars.insert(name, dev);
    }

    pub fn register_block(&mut self, dev: Arc<dyn BlockDevice>) {
        let name = String::from(dev.name());
        crate::debug!("[DEVMGR] Register block device: {}", name);
        self.blocks.insert(name, dev);
    }
}

/// Called during boot to initialize built-in devices.
pub fn init() {
    crate::debug!("Initializing device manager...");
    ps2_kbd::init();
    framebuffer::init();
    // Shared VT surface для desktop-терминала: страницы аллоцируются один раз
    vtsurface::init();
    // The mouse needs the framebuffer dimensions for cursor clamping, so it is
    let (w, h) = framebuffer::dimensions();
    if w != 0 {
        ps2_mouse::init(w, h);
    }
    crate::info!("Device manager ready");
}

/// One line describing every input device the kernel can see.
pub fn input_summary() -> alloc::string::String {
    use alloc::format;
    use alloc::string::String;
    let usb = xhci::summary();
    let (kbd_reports, mouse_reports, unmapped) = usb_hid::stats();
    let ports = if usb.ccs_mask == 0 {
        String::from("none")
    } else {
        let mut text = String::new();
        for port in 1..=usb.ports {
            if usb.ccs_mask & (1 << (port - 1)) == 0 {
                continue;
            }
            if !text.is_empty() {
                text.push(',');
            }
            text.push_str(&format!("{}", port));
        }
        text
    };
    // `inputd` печатает своё состояние рядом с оборудованием: `pending` должен
    let inputd = inputd::stats();
    format!(
        "usb: {} ctrl, {} ports, device on [{}], {} HID, kbd {} / mouse {} reports{} | ps2: {} | inputd: {} pending, {} dropped",
        usb.controllers,
        usb.ports,
        ports,
        usb.devices,
        kbd_reports,
        mouse_reports,
        if unmapped > 0 {
            format!(", {} unmapped", unmapped)
        } else {
            String::new()
        },
        if ps2_kbd::controller_present() {
            "yes"
        } else {
            "no"
        },
        inputd.pending,
        inputd.dropped
    )
}

/// Whether anything that can produce a keystroke exists: a USB HID device, or an
pub fn any_keyboard() -> bool {
    xhci::summary().devices > 0 || ps2_kbd::controller_present()
}

/// Register a character device in the global manager.
pub fn register_char(dev: Arc<dyn CharacterDevice>) {
    DEVICE_MANAGER.lock().register_char(dev);
}

/// Register a block device in the global manager.
pub fn register_block(dev: Arc<dyn BlockDevice>) {
    DEVICE_MANAGER.lock().register_block(dev);
}

/// Every registered block device as `(name, sector_count)`, name-sorted.
pub fn list_blocks() -> alloc::vec::Vec<(alloc::string::String, u64)> {
    DEVICE_MANAGER
        .lock()
        .blocks
        .iter()
        .map(|(name, dev)| (name.clone(), dev.sector_count()))
        .collect()
}

/// Get a character device by name
pub fn get_char(name: &str) -> Option<Arc<dyn CharacterDevice>> {
    DEVICE_MANAGER.lock().chars.get(name).map(Arc::clone)
}

/// Get a block device by name (mirrors [`get_char`]).
pub fn get_block(name: &str) -> Option<Arc<dyn BlockDevice>> {
    DEVICE_MANAGER.lock().blocks.get(name).map(Arc::clone)
}

/// Снять с регистрации все имена USB-устройства `usbN` и его разделов
/// Граница важна: `usb1` не должен снять `usb10`/`usb11`. Раздел — это ровно
pub fn unregister_usb(prefix: &str) {
    let mut manager = DEVICE_MANAGER.lock();
    manager.blocks.retain(|name, _| {
        if name == prefix {
            return false;
        }
        match name.strip_prefix(prefix) {
            Some(rest) if rest.starts_with('p') => {
                let digits = &rest[1..];
                if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                    return false;
                }
                true
            }
            _ => true,
        }
    });
    crate::debug!("[DEVMGR] Unregistered USB block names for {}", prefix);
}
