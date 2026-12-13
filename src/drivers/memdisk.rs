//! RAM-диск: блочное устройство над загруженным в память образом.

use alloc::sync::Arc;

use crate::drivers::BlockDevice;
use crate::sync::spinlock::Spinlock;

/// A block device over a caller-owned byte buffer.
pub struct MemDisk {
    name: &'static str,
    /// Start of the backing buffer (identity-mapped through the HHDM).
    base: usize,
    /// Buffer length in bytes; sectors are `len / 512`.
    len: usize,
}

// SAFETY: the backing buffer is kernel-owned memory that lives for the whole
// kernel lifetime, and every access is a bounds-checked byte copy. The
// `Spinlock` below serialises the accesses themselves.
unsafe impl Send for MemDisk {}
// SAFETY: as above — no interior state other than the immutable geometry.
unsafe impl Sync for MemDisk {}

/// The registered RAM disk, if a boot module provided one.
static MEMDISK: Spinlock<Option<Arc<MemDisk>>> = Spinlock::new(None);

/// Sector size of every `BlockDevice` in this kernel.
const SECTOR: usize = 512;

impl MemDisk {
    /// Wrap `base`/`len` as a block device named `name`.
    /// # Safety
    /// `base` must point at `len` readable and writable bytes that stay valid
    pub unsafe fn new(name: &'static str, base: usize, len: usize) -> Self {
        Self { name, base, len }
    }

    /// Sectors in the backing buffer (rounded down: a trailing partial sector is
    pub fn sectors(&self) -> u64 {
        (self.len / SECTOR) as u64
    }

    fn copy_in(&self, offset: usize, out: &mut [u8]) {
        // SAFETY: `offset + out.len()` was bounds-checked by the caller against
        // `self.len`, which describes this allocation.
        unsafe {
            core::ptr::copy_nonoverlapping(
                (self.base + offset) as *const u8,
                out.as_mut_ptr(),
                out.len(),
            );
        }
    }

    fn copy_out(&self, offset: usize, data: &[u8]) {
        // SAFETY: as in `copy_in`; the region is exclusively owned by this device.
        unsafe {
            core::ptr::copy_nonoverlapping(
                data.as_ptr(),
                (self.base + offset) as *mut u8,
                data.len(),
            );
        }
    }
}

impl BlockDevice for MemDisk {
    fn name(&self) -> &str {
        self.name
    }

    fn read_block(&self, block: u64, buf: &mut [u8]) -> Result<usize, ()> {
        let offset = (block as usize).checked_mul(SECTOR).ok_or(())?;
        let end = offset.checked_add(buf.len()).ok_or(())?;
        if end > self.len {
            return Err(());
        }
        self.copy_in(offset, buf);
        Ok(buf.len())
    }

    fn write_block(&self, block: u64, buf: &[u8]) -> Result<usize, ()> {
        let offset = (block as usize).checked_mul(SECTOR).ok_or(())?;
        let end = offset.checked_add(buf.len()).ok_or(())?;
        if end > self.len {
            return Err(());
        }
        self.copy_out(offset, buf);
        Ok(buf.len())
    }

    fn sector_count(&self) -> u64 {
        self.sectors()
    }
}

/// Wrap a boot module's buffer and register it as a block device.
/// # Safety
/// `base`/`len` must describe a buffer that stays valid for the kernel
pub unsafe fn register(name: &'static str, base: usize, len: usize) -> u64 {
    let disk = Arc::new(unsafe { MemDisk::new(name, base, len) });
    let sectors = disk.sectors();
    if sectors == 0 {
        return 0;
    }
    crate::drivers::register_block(disk.clone());
    *MEMDISK.lock() = Some(disk);
    sectors
}

/// Total sectors of the registered RAM disk, or `0` when there is none.
pub fn sectors() -> u64 {
    MEMDISK.lock().as_ref().map(|d| d.sectors()).unwrap_or(0)
}

/// The registered RAM disk, if a boot module provided one.
pub fn device() -> Option<Arc<MemDisk>> {
    MEMDISK.lock().clone()
}
