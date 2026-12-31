// drivers/virtio/blk.rs — драйвер virtio-blk: подключить `VirtIOBlk`, выставить `BlockDevice`
//   - `unsafe fn unsafe_clone(&self) -> Self`   (клон только для чтения полей)

use alloc::sync::Arc;

use virtio_drivers::device::blk::{VirtIOBlk, SECTOR_SIZE};
use virtio_drivers::transport::pci::bus::{ConfigurationAccess, DeviceFunction, PciRoot};
use virtio_drivers::transport::pci::PciTransport;

use crate::drivers::block::DEFAULT_SEQUENTIAL_READ_BYTES;
use crate::drivers::pci::{self, PciAddress, PciDevice};
use crate::drivers::virtio::hal::{is_phys_contiguous, PaghHal};
use crate::drivers::{self, BlockDevice};
use crate::sync::spinlock::Spinlock;
use crate::{info, warn};

/// PCI device IDs that identify a virtio block device.
const VIRTIO_BLK_DEVICE_ID_LEGACY: u16 = 0x1001;
const VIRTIO_BLK_DEVICE_ID_MODERN: u16 = 0x1042;

/// The 512-byte sector size virtio-blk reports capacity in and that
const SECTOR: usize = SECTOR_SIZE; // 512
const MAX_DIRECT_READ_BYTES: usize = 1024 * 1024;

/// A `ConfigurationAccess` adapter bridging the `virtio-drivers` PCI transport
struct PaghPciAccess;

impl ConfigurationAccess for PaghPciAccess {
    fn read_word(&self, device_function: DeviceFunction, register_offset: u8) -> u32 {
        pci::config_read_u32(df_to_addr(device_function), register_offset)
    }

    fn write_word(&mut self, device_function: DeviceFunction, register_offset: u8, data: u32) {
        pci::config_write_u32(df_to_addr(device_function), register_offset, data);
    }

    unsafe fn unsafe_clone(&self) -> Self {
        PaghPciAccess
    }
}

/// Convert a `virtio-drivers` `DeviceFunction` into a pagh `PciAddress`.
fn df_to_addr(df: DeviceFunction) -> PciAddress {
    PciAddress {
        bus: df.bus,
        device: df.device,
        function: df.function,
    }
}

/// A kernel `BlockDevice` backed by a `virtio-blk` disk.
/// virtqueue, so every read/write takes the lock for the duration of the
pub struct VirtioBlkDevice {
    inner: Spinlock<VirtIOBlk<PaghHal, PciTransport>>,
    name: &'static str,
    /// Device capacity in 512-byte sectors, as reported by virtio-blk.
    capacity_blocks: u64,
}

impl VirtioBlkDevice {
    /// Validate a `(block, len)` request against the sector-size and capacity
    fn validate(&self, block: u64, len: usize) -> Result<usize, ()> {
        // R3.5: length must be a positive multiple of the 512-byte sector size.
        if len == 0 || len % SECTOR != 0 {
            return Err(());
        }
        let sectors = (len / SECTOR) as u64;
        // R3.4: the whole range must lie within the device capacity.
        // `block + sectors` cannot overflow for any realistic disk, but guard
        match block.checked_add(sectors) {
            Some(end) if end <= self.capacity_blocks => Ok(sectors as usize),
            _ => Err(()),
        }
    }
}

// Write-through sector cache. ext2 re-reads the same metadata
// Capacity is bounded; on overflow the whole cache is dropped (simple and
const SECTOR_CACHE_MAX: usize = 4096; // 4096 x 512 B = 2 MiB
static SECTOR_CACHE: crate::sync::spinlock::Spinlock<
    ::alloc::collections::BTreeMap<(&'static str, u64), ::alloc::boxed::Box<[u8; SECTOR]>>,
> = crate::sync::spinlock::Spinlock::new(::alloc::collections::BTreeMap::new());

fn cache_store(name: &'static str, block: u64, buf: &[u8]) {
    let sectors = buf.len() / SECTOR;
    let mut cache = SECTOR_CACHE.lock();
    if cache.len() + sectors > SECTOR_CACHE_MAX {
        cache.clear();
    }
    for i in 0..sectors {
        let mut a = ::alloc::boxed::Box::new([0u8; SECTOR]);
        a[..].copy_from_slice(&buf[i * SECTOR..(i + 1) * SECTOR]);
        cache.insert((name, block + i as u64), a);
    }
}

fn cache_fetch(name: &'static str, block: u64, buf: &mut [u8]) -> bool {
    let sectors = buf.len() / SECTOR;
    let cache = SECTOR_CACHE.lock();
    for i in 0..sectors {
        if !cache.contains_key(&(name, block + i as u64)) {
            return false;
        }
    }
    for i in 0..sectors {
        let a = &cache[&(name, block + i as u64)];
        buf[i * SECTOR..(i + 1) * SECTOR].copy_from_slice(&a[..]);
    }
    true
}

impl BlockDevice for VirtioBlkDevice {
    fn name(&self) -> &str {
        self.name
    }

    fn sequential_read_len(&self, buf: &[u8]) -> usize {
        let len = buf.len().min(MAX_DIRECT_READ_BYTES);
        // HAL примет этот префикс и любой его укороченный срез без bounce.
        // Для фрагментированного буфера оставляем прежний предел аллокации.
        if len > DEFAULT_SEQUENTIAL_READ_BYTES && is_phys_contiguous(buf.as_ptr() as u64, len) {
            len
        } else {
            len.min(DEFAULT_SEQUENTIAL_READ_BYTES)
        }
    }

    /// Read `buf.len() / 512` sectors starting at sector `block` into `buf`.
    fn read_block(&self, block: u64, buf: &mut [u8]) -> Result<usize, ()> {
        self.validate(block, buf.len())?;
        // Длинные чтения ext2 при загрузке больших .so вытесняли весь
        // кэш метаданных каждые 2 МиБ и выделяли Box на каждый сектор.
        // Запись сквозная: длинное чтение можно отправить прямо устройству.
        let cacheable = buf.len() <= 4096;
        if cacheable && cache_fetch(self.name, block, buf) {
            return Ok(buf.len());
        }
        {
            let mut dev = self.inner.lock();
            dev.read_blocks(block as usize, buf).map_err(|_| ())?;
        }
        if cacheable {
            cache_store(self.name, block, buf);
        }
        Ok(buf.len())
    }

    /// Write `buf.len() / 512` sectors from `buf` starting at sector `block`.
    fn write_block(&self, block: u64, buf: &[u8]) -> Result<usize, ()> {
        self.validate(block, buf.len())?;
        {
            let mut dev = self.inner.lock();
            dev.write_blocks(block as usize, buf).map_err(|_| ())?;
        }
        // Write-through so subsequent reads hit the cache.
        cache_store(self.name, block, buf);
        Ok(buf.len())
    }

    /// Device capacity in 512-byte sectors, as reported by virtio-blk at attach.
    fn sector_count(&self) -> u64 {
        self.capacity_blocks
    }

    /// `VIRTIO_BLK_T_FLUSH` (issue #15): drain the device's write cache.
    fn flush(&self) -> Result<(), ()> {
        let mut dev = self.inner.lock();
        dev.flush().map_err(|_| ())
    }
}

/// True if a discovered PCI device is a virtio block device.
fn is_virtio_blk(dev: &PciDevice) -> bool {
    dev.is_virtio()
        && (dev.device_id == VIRTIO_BLK_DEVICE_ID_LEGACY
            || dev.device_id == VIRTIO_BLK_DEVICE_ID_MODERN)
}

/// Discover the first virtio-blk device among `devices`, attach it, and
pub fn init_blk(devices: &[PciDevice]) {
    let dev = match devices.iter().find(|d| is_virtio_blk(d)) {
        Some(d) => d,
        None => {
            warn!("virtio-blk: no virtio block device found; storage disabled");
            return;
        }
    };

    let addr = dev.address;
    info!(
        "virtio-blk: found device {:02x}:{:02x}.{} (id {:#06x})",
        addr.bus, addr.device, addr.function, dev.device_id
    );

    // Enable bus-mastering (and memory-space decoding) so the device can drive
    pci::enable_bus_master(addr);

    // Build the crate's PCI root over our config-space adapter and name the
    let mut root = PciRoot::new(PaghPciAccess);
    let device_function = DeviceFunction {
        bus: addr.bus,
        device: addr.device,
        function: addr.function,
    };

    // Construct the virtio PCI transport (probes capabilities, maps BARs).
    let transport = match PciTransport::new::<PaghHal, _>(&mut root, device_function) {
        Ok(t) => t,
        Err(e) => {
            warn!(
                "virtio-blk: PCI transport init failed: {:?}; storage disabled",
                e
            );
            return;
        }
    };

    // Perform the virtio device handshake + feature negotiation and set up the
    let blk = match VirtIOBlk::<PaghHal, PciTransport>::new(transport) {
        Ok(b) => b,
        Err(e) => {
            warn!("virtio-blk: device init failed: {:?}; storage disabled", e);
            return;
        }
    };

    let capacity_blocks = blk.capacity();
    let read_only = blk.readonly();
    info!(
        "virtio-blk: capacity {} sectors ({} KiB), read_only={}",
        capacity_blocks,
        capacity_blocks * SECTOR as u64 / 1024,
        read_only
    );

    let device = Arc::new(VirtioBlkDevice {
        inner: Spinlock::new(blk),
        name: "virtio-blk0",
        capacity_blocks,
    });

    // Probe read of sector 0 to exercise the full virtqueue DMA path once at
    let mut probe = [0u8; SECTOR];
    match device.read_block(0, &mut probe) {
        Ok(n) => info!("virtio-blk: probe read of sector 0 ok ({} bytes)", n),
        Err(()) => warn!("virtio-blk: probe read of sector 0 failed"),
    }

    drivers::register_block(device);
    info!("virtio-blk: registered block device \"virtio-blk0\"");
}
