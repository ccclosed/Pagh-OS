//! USB storage: потоки подключения/отключения MSC-устройств.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::drivers::partition::{self, PartitionContent};
use crate::drivers::usb_msc::{self, MscDevice, ScsiError};
use crate::drivers::usb_scsi;
use crate::drivers::usb_uevent;
use crate::drivers::usb_uevent_abi::{error, fs_class, kind};
use crate::drivers::BlockDevice;
use crate::drivers::{self, xhci};

/// Следующий `usbN`. Монотонный и не переиспользуемый в пределах загрузки.
static NEXT_USB_INDEX: AtomicU32 = AtomicU32::new(0);

/// Снимок одного перечисленного тома для uevent и диагностики. Поля те же,
#[derive(Clone)]
pub struct DeviceRecord {
    pub dev: String,
    pub mount: String,
    pub sectors: u64,
    pub sector_size: u32,
    pub vendor: [u8; 16],
    pub product: [u8; 32],
    pub label: [u8; 16],
    pub uuid: [u8; 16],
    pub fs_class: u8,
    /// Последняя ошибка тома (ABI `error`); `push_state` может передать более
    pub error: u8,
    pub removable: bool,
    pub read_only: bool,
    pub mounted: bool,
    pub in_use: bool,
    pub safe_to_remove: bool,
    pub surprise: bool,
    pub unclean: bool,
    pub detached: bool,
    /// `usbN` устройства (не имя раздела) — нужен, чтобы снять все имена.
    pub usb_index: u32,
    /// Прямая ссылка на устройство: после unregister `get_block` его уже не
    /// найдёт, а `umount2` обязан видеть dead-флаг.
    pub block: Option<Arc<dyn drivers::BlockDevice>>,
}

/// Все известные тома в порядке подключения. Читается snapshot'ом uevent.
static DEVICES: crate::sync::spinlock::Spinlock<alloc::vec::Vec<DeviceRecord>> =
    crate::sync::spinlock::Spinlock::new(alloc::vec::Vec::new());

/// Сериализует короткие публикации состояния относительно hot-unplug. Никакой
/// блокирующий I/O не выполняется под этим локом.
static STATE_TRANSITION: crate::sync::spinlock::Spinlock<()> =
    crate::sync::spinlock::Spinlock::new(());

/// Выдать следующий `usbN`; `None` после исчерпания разумного диапазона.
fn next_index() -> Option<u32> {
    let idx = NEXT_USB_INDEX.fetch_add(1, Ordering::SeqCst);
    if idx > 999_999 {
        crate::warn!("usb-storage: usb index space exhausted; device not registered");
        None
    } else {
        Some(idx)
    }
}

/// Опубликовать `ERROR`-запись для имени, которое не стало `BlockDevice`
fn emit_error(name: &str, vendor: [u8; 16], product: [u8; 32], fs: u8, err: u8, removable: bool) {
    let record = DeviceRecord {
        dev: String::from(name),
        mount: String::new(),
        sectors: 0,
        sector_size: 512,
        vendor,
        product,
        label: [0u8; 16],
        uuid: [0u8; 16],
        fs_class: fs,
        error: err,
        removable,
        read_only: false,
        mounted: false,
        in_use: false,
        safe_to_remove: false,
        surprise: false,
        unclean: false,
        detached: false,
        usb_index: 0,
        block: None,
    };
    usb_uevent::push_state(&record, kind::ERROR, err);
}

fn fs_class_of(content: PartitionContent) -> u8 {
    match content {
        PartitionContent::PaghVolume => fs_class::PAGH_EXT2,
        PartitionContent::ForeignExt2 => fs_class::FOREIGN_EXT2,
        PartitionContent::Blank => fs_class::BLANK,
        PartitionContent::Other => fs_class::OTHER_FS,
    }
}

/// Дополнительное распознавание только для USB-устройств: boot-классификатор
/// намеренно не меняется, а иностранные ФС не попадают в WAL-путь.
fn usb_filesystem_class(dev: &dyn BlockDevice, content: PartitionContent) -> (u8, bool) {
    if content != PartitionContent::Other {
        return (fs_class_of(content), false);
    }
    match crate::fs::identify::readonly_filesystem(dev) {
        Some(crate::fs::mount::Filesystem::Fat32) => (fs_class::FAT32, true),
        Some(crate::fs::mount::Filesystem::Iso9660) => (fs_class::ISO9660, true),
        Some(crate::fs::mount::Filesystem::Exfat) => (fs_class::EXFAT, true),
        Some(crate::fs::mount::Filesystem::Ext2) | None => (fs_class::OTHER_FS, false),
    }
}

fn fs_class_matches_mount(fs_class: u8, filesystem: crate::fs::mount::Filesystem) -> bool {
    match filesystem {
        crate::fs::mount::Filesystem::Ext2 => fs_class == fs_class::PAGH_EXT2,
        crate::fs::mount::Filesystem::Fat32 => fs_class == fs_class::FAT32,
        crate::fs::mount::Filesystem::Iso9660 => fs_class == fs_class::ISO9660,
        crate::fs::mount::Filesystem::Exfat => fs_class == fs_class::EXFAT,
    }
}

/// `usb0p1` с префиксом `usb0` → индекс записи GPT 0 (0-based).
fn partition_index(name: &str, prefix: &str) -> Option<usize> {
    let rest = name.strip_prefix(prefix)?.strip_prefix('p')?;
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    rest.parse::<usize>().ok().and_then(|n| n.checked_sub(1))
}

fn is_partition_of(name: &str, prefix: &str) -> bool {
    partition_index(name, prefix).is_some()
}

/// Прочитать устройство и зарегистрировать его блочные имена.
fn bring_up(slot_id: u8) -> bool {
    let Some(index) = next_index() else {
        return false;
    };
    let name = format!("usb{}", index);
    let info = match usb_msc::probe(slot_id) {
        Ok(info) => info,
        Err(e) => {
            let (err, fs) = if e == ScsiError::NoMedia {
                (error::NO_MEDIA, fs_class::NO_MEDIA)
            } else {
                (error::IO, fs_class::UNKNOWN)
            };
            crate::warn!("usb-msc: slot {}: probe failed: {:?}", slot_id, e);
            emit_error(&name, [0; 16], [0; 32], fs, err, false);
            return false;
        }
    };
    let vendor = copy_field(&info.inquiry.vendor);
    let product = copy_field(&info.inquiry.product);
    crate::info!(
        "usb-msc: inquiry vendor=\"{}\" product=\"{}\" rev=\"{}\" pdt={} removable={}",
        sanitize(&info.inquiry.vendor),
        sanitize(&info.inquiry.product),
        sanitize(&info.inquiry.revision),
        info.inquiry.pdt,
        info.inquiry.removable as u8
    );
    if info.inquiry.pdt != 0 {
        // PDT != direct access — CD-ROM/tape/vendor. Честный отказ: Phase 1
        crate::warn!(
            "usb-msc: {}: peripheral device type {:#x} is not direct-access; not a disk",
            name,
            info.inquiry.pdt
        );
        emit_error(
            &name,
            vendor,
            product,
            fs_class::OTHER_FS,
            error::UNSUPPORTED_FS,
            info.inquiry.removable,
        );
        return false;
    }
    match info.problem {
        Some(usb_scsi::CapacityProblem::UnsupportedBlock(block)) => {
            crate::warn!(
                "usb-msc: {}: unsupported block size {} (only 512); device not registered",
                name,
                block
            );
            emit_error(
                &name,
                vendor,
                product,
                fs_class::UNKNOWN,
                error::UNSUPPORTED_BLOCK,
                info.inquiry.removable,
            );
            return false;
        }
        Some(usb_scsi::CapacityProblem::Overflow) => {
            crate::warn!(
                "usb-msc: {}: capacity overflow; READ CAPACITY(16) required; device not registered",
                name
            );
            emit_error(
                &name,
                vendor,
                product,
                fs_class::UNKNOWN,
                error::CAPACITY_OVERFLOW,
                info.inquiry.removable,
            );
            return false;
        }
        None => {}
    }
    let Some(dead) = xhci::msc_dead_flag(slot_id) else {
        crate::warn!("usb-msc: {}: slot {} vanished during probe", name, slot_id);
        return false;
    };
    let dev = Arc::new(MscDevice::new(name.clone(), slot_id, info, dead));
    crate::info!(
        "usb-msc: dev={} last_lba={} block={} sectors={}",
        name,
        info.capacity.last_lba,
        info.capacity.block_length,
        info.capacity.last_lba as u64 + 1
    );
    drivers::register_block(dev.clone() as Arc<dyn drivers::BlockDevice>);
    xhci::msc_set_usb_index(slot_id, index);
    let block: Arc<dyn drivers::BlockDevice> = dev.clone();
    let count = partition::register_partitions(&block);

    // Имена, которые видны пользователю: разделы, а если таблицы нет —
    let mut names: Vec<String> = Vec::new();
    if count == 0 {
        let content = partition::classify(&*dev);
        let (class, _) = usb_filesystem_class(&*dev, content);
        crate::info!(
            "usb-msc: {}: no partition table; whole-device fs_class={}",
            name,
            fs_class_name(class)
        );
        names.push(name.clone());
    } else {
        for (candidate, _sectors) in drivers::list_blocks() {
            if is_partition_of(&candidate, &name) {
                names.push(candidate);
            }
        }
    }

    for node_name in names {
        let Some(node) = drivers::get_block(&node_name) else {
            continue;
        };
        let content = partition::classify(&*node);
        let (fs, read_only) = usb_filesystem_class(&*node, content);
        let mut uuid = [0u8; 16];
        let mut label = [0u8; 16];
        if matches!(
            content,
            PartitionContent::PaghVolume | PartitionContent::ForeignExt2
        ) {
            if let Some((u, l)) = crate::fs::ext2::Ext2Fs::volume_identity(&*node) {
                uuid = u;
                label = l;
            }
        }
        // pagh `format` пишет нулевой s_uuid; в этом случае идентичность GPT
        if uuid == [0u8; 16] && count > 0 {
            if let Some(part) = partition_index(&node_name, &name) {
                if let Some(guid) = partition::gpt_unique_guid(&*block, part) {
                    uuid = guid;
                }
            }
        }
        let record = DeviceRecord {
            dev: node_name,
            mount: String::new(),
            sectors: node.sector_count(),
            sector_size: 512,
            vendor,
            product,
            label,
            uuid,
            fs_class: fs,
            error: error::NONE,
            removable: info.inquiry.removable,
            read_only,
            mounted: false,
            in_use: false,
            safe_to_remove: false,
            surprise: false,
            unclean: false,
            detached: false,
            usb_index: index,
            block: Some(Arc::clone(&node)),
        };
        let publish = {
            let _transition = STATE_TRANSITION.lock();
            if node.is_dead() {
                None
            } else {
                DEVICES.lock().push(record.clone());
                Some(record)
            }
        };
        if let Some(record) = publish {
            usb_uevent::push_state(&record, kind::ADD, error::NONE);
        }
    }
    true
}

fn fs_class_name(class: u8) -> &'static str {
    match class {
        fs_class::PAGH_EXT2 => "pagh_ext2",
        fs_class::FOREIGN_EXT2 => "foreign_ext2",
        fs_class::BLANK => "blank",
        fs_class::FAT32 => "fat32",
        fs_class::ISO9660 => "iso9660",
        fs_class::EXFAT => "exfat",
        _ => "other_fs",
    }
}

/// Снять с регистрации все имена исчезнувшего устройства.
fn remove(index: u32) {
    let prefix = format!("usb{}", index);
    let _transition = STATE_TRANSITION.lock();
    let mut devices = DEVICES.lock();
    let mounts = ACTIVE_MOUNTS.lock();
    let mut events = Vec::new();
    for record in devices
        .iter_mut()
        .filter(|record| record.usb_index == index)
    {
        let active = mounts.iter().any(|mount| mount.source == record.dev);
        let was_mounted = (record.mounted || active) && !record.detached;
        if was_mounted {
            // Keep a stale record until umount2 tears down the published tree.
            record.surprise = true;
            record.unclean = true;
            record.safe_to_remove = false;
            record.detached = true;
            events.push((record.clone(), kind::ERROR, error::IO));
        }
        record.mounted = false;
        record.mount = String::new();
        record.safe_to_remove = false;
        events.push((record.clone(), kind::REMOVE, error::NONE));
    }
    devices.retain(|record| {
        record.usb_index != index
            || (record.detached && mounts.iter().any(|mount| mount.source == record.dev))
    });
    drop(mounts);
    drop(devices);
    for (record, event_kind, event_error) in events {
        usb_uevent::push_state(&record, event_kind, event_error);
    }
    drop(_transition);
    drivers::unregister_usb(&prefix);
    crate::info!("usb-msc: removed dev={} (slot gone)", prefix);
}
/// Копия ASCII-поля в массив фиксированного размера (для uevent-записи).
fn copy_field<const N: usize>(src: &[u8]) -> [u8; N] {
    let mut out = [0u8; N];
    usb_scsi::ascii_field(src, &mut out);
    out
}

/// Человекочитаемая строка из ASCII-поля (для логов).
fn sanitize(src: &[u8]) -> String {
    let mut buf = [0u8; 32];
    let n = usb_scsi::ascii_field(src, &mut buf);
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

/// Поток `usb-storage`: probe новых устройств и снятие исчезнувших.
pub fn usb_storage_thread() {
    loop {
        let pending = xhci::take_msc_pending();
        if let Some(slot) = pending.into_iter().next() {
            bring_up(slot);
        }
        let removed = xhci::take_msc_removed();
        for removal in removed {
            if let Some(index) = removal.usb_index {
                remove(index);
            } else {
                crate::debug!(
                    "usb-msc: slot {} disconnected before it was registered",
                    removal.slot_id
                );
            }
        }
        crate::task::scheduler::sleep_ticks(1);
    }
}

/// Снимок устройств для uevent initial snapshot (S1c). Копия, чтобы не держать
/// лок `DEVICES` во время записи в ring.
pub fn snapshot() -> alloc::vec::Vec<DeviceRecord> {
    DEVICES.lock().clone()
}

// ─── mount(2)/umount2(2): только зарегистрированные USB-тома ────────────────

/// Активное монтирование, созданное `mount(2)`.
struct ActiveMount {
    source: String,
    target: String,
    #[allow(dead_code)] // kept alive: journal/superblock for open descriptors
    _fs: Option<Arc<crate::fs::ext2::Ext2Fs>>,
    #[allow(dead_code)] // kept alive through unmount
    root: Option<Arc<dyn crate::vfs::VfsNode>>,
    dev: Arc<dyn drivers::BlockDevice>,
    read_only: bool,
    mounted: bool,
}

static ACTIVE_MOUNTS: crate::sync::spinlock::Spinlock<Vec<ActiveMount>> =
    crate::sync::spinlock::Spinlock::new(Vec::new());

/// Почему `mount(2)`/`umount2(2)` отказал.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountError {
    /// Блочного устройства с таким именем нет.
    NoDevice,
    /// Том структурно ext2, но не pagh (mount переписал бы чужие счётчики).
    NotPagh,
    /// Уже смонтировано (или точка занята).
    Busy,
    /// I/O, replay или запись в VFS.
    Io,
    /// Аргументы/флаги не по контракту.
    Invalid,
    /// ФС поддерживается только для чтения.
    ReadOnly,
}

/// Итог успешного `umount2`: clean → 0, dirty (dead без MNT_FORCE) → EIO.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UmountOutcome {
    Clean,
    DirtyDetach,
    Forced,
}

fn mutate_record(dev: &str, change: impl FnOnce(&mut DeviceRecord)) -> Option<DeviceRecord> {
    let _transition = STATE_TRANSITION.lock();
    let mut devices = DEVICES.lock();
    let record = devices.iter_mut().find(|record| record.dev == dev)?;
    change(record);
    Some(record.clone())
}

/// Совместимый entry point для прежнего ext2 mount call site.
pub fn mount(source: &str, target: &str) -> Result<(), MountError> {
    mount_typed(source, target, "ext2", 0)
}

/// Смонтировать зарегистрированный USB-том с явным типом ФС и Linux flags.
pub fn mount_typed(source: &str, target: &str, fstype: &str, flags: u64) -> Result<(), MountError> {
    let plan =
        crate::fs::mount::select(source, target, fstype, flags).map_err(|error| match error {
            crate::fs::mount::PolicyError::Invalid => MountError::Invalid,
            crate::fs::mount::PolicyError::ReadOnly => MountError::ReadOnly,
        })?;
    {
        let mounts = ACTIVE_MOUNTS.lock();
        if mounts
            .iter()
            .any(|m| m.source == source || m.target == target)
        {
            return Err(MountError::Busy);
        }
    }
    if crate::vfs::mount_snapshot()
        .iter()
        .any(|entry| entry.point == target)
    {
        return Err(MountError::Busy);
    }
    // Reserve under the same short transition lock as removal. The reservation
    // blocks parallel mounts while probes/replay run without any spinlock held.
    let dev = {
        let _transition = STATE_TRANSITION.lock();
        let devices = DEVICES.lock();
        let record = devices
            .iter()
            .find(|record| record.dev == source)
            .ok_or(MountError::NoDevice)?;
        if plan.filesystem != crate::fs::mount::Filesystem::Ext2
            && !fs_class_matches_mount(record.fs_class, plan.filesystem)
        {
            return Err(MountError::Invalid);
        }
        let dev = record.block.clone().ok_or(MountError::NoDevice)?;
        if dev.is_dead() {
            return Err(MountError::NoDevice);
        }
        let mut mounts = ACTIVE_MOUNTS.lock();
        if mounts
            .iter()
            .any(|mount| mount.source == source || mount.target == target)
        {
            return Err(MountError::Busy);
        }
        mounts.push(ActiveMount {
            source: String::from(source),
            target: String::from(target),
            _fs: None,
            root: None,
            dev: dev.clone(),
            read_only: plan.read_only,
            mounted: false,
        });
        dev
    };
    let result = mount_reserved(source, target, plan, dev);
    if result.is_err() {
        let _transition = STATE_TRANSITION.lock();
        let mut devices = DEVICES.lock();
        ACTIVE_MOUNTS
            .lock()
            .retain(|mount| !(mount.source == source && mount.target == target));
        devices.retain(|record| !(record.dev == source && record.detached));
    }
    result
}

fn mount_reserved(
    source: &str,
    target: &str,
    plan: crate::fs::mount::MountPlan,
    dev: Arc<dyn drivers::BlockDevice>,
) -> Result<(), MountError> {
    let (fs, root): (
        Option<Arc<crate::fs::ext2::Ext2Fs>>,
        Arc<dyn crate::vfs::VfsNode>,
    ) = match plan.filesystem {
        crate::fs::mount::Filesystem::Ext2 => {
            if !crate::fs::ext2::Ext2Fs::is_pagh_volume(&*dev) {
                crate::warn!(
                    "usb-storage: refusing to mount {}: not a pagh ext2 volume (mount would rewrite foreign group descriptors)",
                    source
                );
                if let Some(record) = mutate_record(source, |record| {
                    record.fs_class = fs_class::FOREIGN_EXT2;
                    record.error = error::UNSUPPORTED_FS;
                }) {
                    usb_uevent::push_state(&record, kind::ERROR, error::UNSUPPORTED_FS);
                }
                return Err(MountError::NotPagh);
            }
            let fs = crate::fs::ext2::Ext2Fs::mount_fs(dev.clone()).map_err(|e| {
                crate::warn!(
                    "usb-storage: mounting {} failed ({:?}); replay failed closed",
                    source,
                    e
                );
                if let Some(record) = mutate_record(source, |record| {
                    record.error = error::REPLAY_FAILED;
                    record.unclean = true;
                    record.safe_to_remove = false;
                }) {
                    usb_uevent::push_state(&record, kind::ERROR, error::REPLAY_FAILED);
                }
                MountError::Io
            })?;
            let root = fs.root_node();
            (Some(fs), root)
        }
        filesystem => {
            if !crate::fs::identify::matches_readonly(&*dev, filesystem) {
                return Err(MountError::Invalid);
            }
            let root = match filesystem {
                crate::fs::mount::Filesystem::Fat32 => crate::fs::fat32::mount(dev.clone()),
                crate::fs::mount::Filesystem::Iso9660 => crate::fs::iso9660::mount(dev.clone()),
                crate::fs::mount::Filesystem::Exfat => crate::fs::exfat::mount(dev.clone()),
                crate::fs::mount::Filesystem::Ext2 => unreachable!(),
            }
            .map_err(|_| MountError::Io)?;
            (None, root)
        }
    };
    if root.is_read_only() != plan.read_only {
        return Err(MountError::Invalid);
    }
    if dev.is_dead() {
        return Err(MountError::NoDevice);
    }
    if let Err(e) = crate::vfs::mount_at_named(target, root.clone(), plan.fs_name) {
        crate::warn!("usb-storage: mount_at {} failed: {:?}", target, e);
        return Err(MountError::Io);
    }
    let committed = {
        let _transition = STATE_TRANSITION.lock();
        let mut devices = DEVICES.lock();
        let live = !dev.is_dead()
            && devices
                .iter()
                .any(|record| record.dev == source && !record.detached);
        if !live {
            None
        } else {
            let mut mounts = ACTIVE_MOUNTS.lock();
            let record = devices
                .iter_mut()
                .find(|record| record.dev == source && !record.detached);
            let mount = mounts
                .iter_mut()
                .find(|mount| mount.source == source && mount.target == target);
            if let (Some(record), Some(mount)) = (record, mount) {
                let read_only = root.is_read_only();
                mount._fs = fs;
                mount.root = Some(root);
                mount.dev = dev;
                mount.mounted = true;
                mount.read_only = read_only;
                record.mount = String::from(target);
                record.mounted = true;
                record.detached = false;
                record.safe_to_remove = false;
                record.read_only = read_only;
                record.error = error::NONE;
                record.unclean = false;
                Some(record.clone())
            } else {
                None
            }
        }
    };
    let Some(record) = committed else {
        let _ = crate::vfs::unmount_at(target);
        return Err(MountError::NoDevice);
    };
    usb_uevent::push_state(&record, kind::MOUNTED, error::NONE);
    crate::info!(
        "usb-storage: mounted {} at {} as {}",
        source,
        target,
        plan.fs_name
    );
    Ok(())
}

/// `umount2(2)`. `force` — `MNT_FORCE`, допустим только для dead-устройства.
/// оставляет том смонтированным (UI не должен показывать «можно отключать»).
/// потому что durable-гарантии нет.
pub fn umount(target: &str, force: bool) -> Result<UmountOutcome, MountError> {
    let (source, dev, read_only) = {
        let _transition = STATE_TRANSITION.lock();
        let mut mounts = ACTIVE_MOUNTS.lock();
        let Some(mount) = mounts.iter_mut().find(|mount| mount.target == target) else {
            return Err(MountError::Invalid);
        };
        if !mount.mounted {
            return Err(MountError::Busy);
        }
        mount.mounted = false;
        (
            mount.source.clone(),
            Arc::clone(&mount.dev),
            mount.read_only,
        )
    };
    let dead = dev.is_dead();
    if force && !dead {
        // Принудительный отрыв живой ФС с открытыми писателями запрещён.
        restore_mount(target);
        return Err(MountError::Invalid);
    }
    let busy = crate::task::compat::fds_open_under(target);
    if !dead {
        if busy {
            restore_mount(target);
            return Err(MountError::Busy);
        }
        if !read_only {
            if let Err(()) = dev.flush() {
                crate::warn!(
                    "usb-storage: flush of {} failed; mount stays (not safe to remove)",
                    source
                );
                if let Some(record) = mutate_record(&source, |record| {
                    record.error = error::FLUSH_FAILED;
                    record.mounted = true;
                    record.safe_to_remove = false;
                    // Durability не подтверждён: до следующего успешного flush/replay
                    record.unclean = true;
                }) {
                    usb_uevent::push_state(&record, kind::ERROR, error::FLUSH_FAILED);
                }
                restore_mount(target);
                return Err(MountError::Io);
            }
        }
    }
    if let Err(e) = crate::vfs::unmount_at(target) {
        crate::warn!("usb-storage: unmount_at {} failed: {:?}", target, e);
        restore_mount(target);
        return Err(MountError::Io);
    }
    let outcome = if dead {
        if force {
            UmountOutcome::Forced
        } else {
            UmountOutcome::DirtyDetach
        }
    } else {
        UmountOutcome::Clean
    };
    let event = {
        // The VFS I/O above is complete before this short state transition.
        // Mount, unplug and umount use the same order, so no spinlock spans I/O.
        let _transition = STATE_TRANSITION.lock();
        let mut devices = DEVICES.lock();
        ACTIVE_MOUNTS.lock().retain(|mount| mount.target != target);
        let event = devices
            .iter_mut()
            .find(|record| record.dev == source)
            .map(|record| {
                record.mount = String::new();
                record.mounted = false;
                record.detached = dead;
                match outcome {
                    UmountOutcome::Clean => {
                        record.unclean = false;
                        record.safe_to_remove = true;
                    }
                    UmountOutcome::DirtyDetach => {
                        record.unclean = true;
                        record.safe_to_remove = false;
                    }
                    UmountOutcome::Forced => {
                        record.unclean = true;
                        record.safe_to_remove = true;
                    }
                }
                record.error = match outcome {
                    UmountOutcome::Clean | UmountOutcome::Forced => error::NONE,
                    UmountOutcome::DirtyDetach => error::IO,
                };
                record.clone()
            });
        if dead {
            devices.retain(|record| record.dev != source);
        }
        event
    };
    if let Some(record) = event {
        usb_uevent::push_state(&record, kind::UNMOUNTED, record.error);
    }
    crate::info!("usb-storage: unmounted {} ({:?})", target, outcome);
    Ok(outcome)
}

/// Смонтирован ли `source` (для `mount(2)`/диагностики).
pub fn is_mounted(source: &str) -> bool {
    ACTIVE_MOUNTS
        .lock()
        .iter()
        .any(|mount| mount.source == source && mount.mounted)
}

fn restore_mount(target: &str) {
    let _transition = STATE_TRANSITION.lock();
    if let Some(mount) = ACTIVE_MOUNTS
        .lock()
        .iter_mut()
        .find(|mount| mount.target == target)
    {
        mount.mounted = true;
    }
}
