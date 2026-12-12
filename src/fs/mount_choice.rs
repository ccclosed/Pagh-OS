//! Записанный выбор монтирования: маркер, который делает boot-меню диска вопросом
//! ПОЧЕМУ СЫРОЙ СЕКТОР, А НЕ ФАЙЛ В `/mnt/etc`. Решение принимается ДО
//! обрезанная запись, мусор, чужой заголовок — ОБЯЗАНА читаться как «маркера

/// Размер адресуемой единицы маркера: один сектор устройства (не блок ФС).
pub const SECTOR_BYTES: usize = 512;

/// Сектор устройства, в котором живёт маркер: второй килобайт ext2 boot block.
pub const MARKER_SECTOR: u64 = 1;

/// Магия записи. Совпадение обязательно с нулевого байта сектора.
const MAGIC: &[u8; 16] = b"PAGH-MNT-CHOICE\0";

/// Версия формата. Меняется только вместе с раскладкой полей ниже.
const VERSION: u8 = 1;

/// Смещение байта версии.
const VERSION_OFF: usize = 16;
/// Смещение байта действия.
const ACTION_OFF: usize = 17;
/// Смещение `u16` длины имени (LE).
const NAME_LEN_OFF: usize = 18;
/// Смещение имени устройства.
const NAME_OFF: usize = 20;

/// Максимальная длина имени устройства в маркере. Имена драйверов короче
pub const NAME_MAX: usize = 32;

/// Смещение контрольной суммы.
const CHECKSUM_OFF: usize = NAME_OFF + NAME_MAX;
/// Длина значащей части записи; остаток сектора обязан быть нулевым.
const RECORD_LEN: usize = CHECKSUM_OFF + 4;

/// Действие, которым оператор ответил на вопрос меню.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    /// Смонтировать выбранный том в `/mnt`.
    Mount = 1,
    /// Отформатировать выбранное устройство (ext2 + WAL) и смонтировать его.
    Format = 2,
}

impl Action {
    /// Байт, которым действие лежит в маркере.
    pub fn as_byte(self) -> u8 {
        self as u8
    }

    /// Разбор байта из маркера: неизвестное значение — порча, а не догадка.
    pub fn from_byte(byte: u8) -> Option<Action> {
        match byte {
            1 => Some(Action::Mount),
            2 => Some(Action::Format),
            _ => None,
        }
    }

    /// Имя для логов и для человекочитаемого зеркала в `/mnt/etc`.
    pub fn name(self) -> &'static str {
        match self {
            Action::Mount => "mount",
            Action::Format => "format",
        }
    }
}

/// Записанный ответ: действие плюс устройство, которого оно касается.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Choice {
    action: Action,
    name: [u8; NAME_MAX],
    name_len: usize,
}

impl Choice {
    /// Запись для устройства `device`, если имя вообще помещается в маркер.
    pub fn new(action: Action, device: &str) -> Option<Choice> {
        let bytes = device.as_bytes();
        if bytes.is_empty() || bytes.len() > NAME_MAX || !bytes.iter().all(|&b| valid_name_byte(b))
        {
            return None;
        }
        let mut name = [0u8; NAME_MAX];
        name[..bytes.len()].copy_from_slice(bytes);
        Some(Choice {
            action,
            name,
            name_len: bytes.len(),
        })
    }

    /// Действие, которым ответил оператор.
    pub fn action(&self) -> Action {
        self.action
    }

    /// Имя устройства, к которому относится выбор.
    pub fn device(&self) -> &str {
        // Байты проверены `valid_name_byte` (ASCII) при записи и при чтении.
        core::str::from_utf8(&self.name[..self.name_len]).unwrap_or("")
    }

    /// Собрать сектор маркера. Буфер целиком переписывается (хвост — нули).
    /// содержимое не тронуто, и вызывающий обязан оставить устройство без
    pub fn encode(&self, sector: &mut [u8]) -> bool {
        if sector.len() < SECTOR_BYTES || self.name_len == 0 || self.name_len > NAME_MAX {
            return false;
        }
        for byte in sector[..SECTOR_BYTES].iter_mut() {
            *byte = 0;
        }
        sector[..MAGIC.len()].copy_from_slice(MAGIC);
        sector[VERSION_OFF] = VERSION;
        sector[ACTION_OFF] = self.action.as_byte();
        sector[NAME_LEN_OFF..NAME_LEN_OFF + 2]
            .copy_from_slice(&(self.name_len as u16).to_le_bytes());
        sector[NAME_OFF..NAME_OFF + NAME_MAX].copy_from_slice(&self.name);
        let checksum = checksum(&sector[..CHECKSUM_OFF]);
        sector[CHECKSUM_OFF..RECORD_LEN].copy_from_slice(&checksum.to_le_bytes());
        true
    }

    /// Разобрать сектор маркера. `None` — маркера нет (или он повреждён).
    /// Строгость намеренная: сомнительный сектор обязан означать «выбора нет».
    pub fn decode(sector: &[u8]) -> Option<Choice> {
        if sector.len() < SECTOR_BYTES || &sector[..MAGIC.len()] != MAGIC {
            return None;
        }
        if sector[VERSION_OFF] != VERSION {
            return None;
        }
        let action = Action::from_byte(sector[ACTION_OFF])?;
        let name_len =
            u16::from_le_bytes([sector[NAME_LEN_OFF], sector[NAME_LEN_OFF + 1]]) as usize;
        if name_len == 0 || name_len > NAME_MAX {
            return None;
        }
        let stored = u32::from_le_bytes([
            sector[CHECKSUM_OFF],
            sector[CHECKSUM_OFF + 1],
            sector[CHECKSUM_OFF + 2],
            sector[CHECKSUM_OFF + 3],
        ]);
        if stored != checksum(&sector[..CHECKSUM_OFF]) {
            return None;
        }
        let mut name = [0u8; NAME_MAX];
        name.copy_from_slice(&sector[NAME_OFF..NAME_OFF + NAME_MAX]);
        if !name[..name_len].iter().all(|&b| valid_name_byte(b)) {
            return None;
        }
        // Хвост сектора — только нули: маркер пишет сектор целиком, поэтому
        if sector[RECORD_LEN..SECTOR_BYTES].iter().any(|&b| b != 0) {
            return None;
        }
        Some(Choice {
            action,
            name,
            name_len,
        })
    }
}

/// Нужно ли спрашивать оператора: меню показывается **ровно тогда**, когда
pub fn menu_required(recorded: Option<&Choice>) -> bool {
    recorded.is_none()
}

/// Символы, допустимые в имени устройства внутри маркера.
fn valid_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
}

/// FNV-1a 32: ловит недописанный или перетёртый маркер, не претендуя на роль
fn checksum(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for &byte in bytes {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_survives_and_reports_the_choice() {
        let mut sector = [0u8; SECTOR_BYTES];
        let choice = Choice::new(Action::Format, "virtio-blk0p1").expect("valid device name");
        assert!(choice.encode(&mut sector));
        let read = Choice::decode(&sector).expect("recorded marker decodes");
        assert_eq!(read.action(), Action::Format);
        assert_eq!(read.device(), "virtio-blk0p1");
        assert!(!menu_required(Some(&read)));
    }

    #[test]
    fn a_zeroed_sector_is_not_a_recorded_choice() {
        assert!(Choice::decode(&[0u8; SECTOR_BYTES]).is_none());
        assert!(menu_required(None));
    }

    #[test]
    fn a_torn_or_foreign_sector_is_not_a_recorded_choice() {
        let mut sector = [0u8; SECTOR_BYTES];
        let choice = Choice::new(Action::Mount, "nvme0p1").expect("valid device name");
        assert!(choice.encode(&mut sector));
        // Порча контрольной суммы: недописанное имя.
        sector[NAME_OFF] ^= 0xFF;
        assert!(Choice::decode(&sector).is_none());
        // Чужой заголовок таблицы разделов в этом секторе — тоже «нет маркера».
        sector[..8].copy_from_slice(b"EFI PART");
        assert!(Choice::decode(&sector).is_none());
    }

    #[test]
    fn invalid_device_names_are_refused_instead_of_written() {
        assert!(Choice::new(Action::Mount, "").is_none());
        assert!(Choice::new(Action::Mount, "name with spaces").is_none());
        assert!(Choice::new(Action::Mount, &"x".repeat(NAME_MAX + 1)).is_none());
        assert!(Choice::new(Action::Mount, &"x".repeat(NAME_MAX)).is_some());
    }
}
