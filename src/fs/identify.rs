//! Опознание ФС только для USB discovery и явно запрошенного USB mount.
//!
//! Не подключать этот классификатор к boot-политике `/mnt`: новые форматы
//! никогда не выбираются для WAL, boot marker, форматирования или seed.

use crate::drivers::BlockDevice;

use super::mount::Filesystem;

/// Распознать один из USB-форматов, поддерживаемых только для чтения.
pub fn readonly_filesystem(dev: &dyn BlockDevice) -> Option<Filesystem> {
    if super::fat32::probe(dev) {
        Some(Filesystem::Fat32)
    } else if super::iso9660::probe(dev) {
        Some(Filesystem::Iso9660)
    } else if super::exfat::probe(dev) {
        Some(Filesystem::Exfat)
    } else {
        None
    }
}

/// Проверить, что запрошенный read-only-драйвер совпадает с содержимым тома.
pub fn matches_readonly(dev: &dyn BlockDevice, filesystem: Filesystem) -> bool {
    match filesystem {
        Filesystem::Fat32 => super::fat32::probe(dev),
        Filesystem::Iso9660 => super::iso9660::probe(dev),
        Filesystem::Exfat => super::exfat::probe(dev),
        Filesystem::Ext2 => false,
    }
}
