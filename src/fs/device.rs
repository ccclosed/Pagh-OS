//! Помощники уровня устройства, общие для boot-пути и shell-меню `disk`.

/// Наибольшее смещение в байтах, которое осматривает зонд.
/// Один MiB — минимальное окно, вмещающее всё, что должен распознать
const PROBE_LIMIT: u64 = 1024 * 1024;

/// Шаг зонда в байтах: один блок ФС (8 секторов устройства).
const PROBE_CHUNK: u64 = 4096;

/// Классифицирует первый MiB `dev` для [`crate::fs::format_policy`].
pub fn probe_boot_area(dev: &dyn crate::drivers::BlockDevice) -> crate::fs::format_policy::Probe {
    use crate::fs::format_policy::Probe;

    const SECTORS_PER_CHUNK: u64 = PROBE_CHUNK / 512;
    let mut buf = alloc::vec![0u8; PROBE_CHUNK as usize];
    let mut probe = match dev.read_block(0, &mut buf) {
        Ok(_) => Probe::new(&buf),
        Err(()) => return Probe::unreadable(),
    };
    let mut sector = SECTORS_PER_CHUNK;
    while !probe.is_decided() && sector * 512 < PROBE_LIMIT {
        match dev.read_block(sector, &mut buf) {
            Ok(_) => probe.feed(&buf),
            Err(()) => return Probe::unreadable(),
        }
        sector += SECTORS_PER_CHUNK;
    }
    probe
}
