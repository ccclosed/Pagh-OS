// drivers/virtio/hal.rs — реализация `virtio_drivers::Hal` для pagh
use core::ptr::NonNull;

use alloc::collections::BTreeMap;

use virtio_drivers::{BufferDirection, Hal, PhysAddr};

use crate::memory::{pmm, vmm};
use crate::sync::spinlock::Spinlock;

/// Размер страницы для рассуждений о физической непрерывности и размера bounce.
const PAGE_SIZE: u64 = 4096;

/// Учёт одного in-flight bounce-буфера, ключ в [`BOUNCE`] — device-visible
struct BounceRecord {
    /// Kernel virtual base of the original (fragmented) buffer.
    orig_ptr: *mut u8,
    /// Original buffer length in bytes.
    len: usize,
    /// Physically-contiguous frames handed to the device.
    bounce_paddr: u64,
    /// Number of frames backing the bounce buffer.
    pages: usize,
    /// Transfer direction, deciding which way bytes are reconciled.
    direction: BufferDirection,
}

// SAFETY: `orig_ptr` is a kernel virtual address owned by the driver that
// shared the buffer. The single-owner share/unshare discipline guarantees the
// record is produced and consumed by the paired `share`/`unshare` calls and is
// never used to alias the buffer concurrently, so moving the record (and its
unsafe impl Send for BounceRecord {}

/// Registry of active bounce buffers, keyed by the bounce physical base. Only
static BOUNCE: Spinlock<BTreeMap<u64, BounceRecord>> = Spinlock::new(BTreeMap::new());

/// The pagh implementation of `virtio_drivers::Hal`.
pub struct PaghHal;

/// Number of physical pages a `[vaddr, vaddr + len)` range spans.
fn pages_spanned(vaddr: u64, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let first_page = vaddr & !(PAGE_SIZE - 1);
    let last_page = (vaddr + len as u64 - 1) & !(PAGE_SIZE - 1);
    ((last_page - first_page) / PAGE_SIZE) as usize + 1
}

/// Whether the `len` bytes starting at `vaddr` are backed by physically
/// contiguous frames: each spanned page's `virt_to_phys` must equal the first
pub(super) fn is_phys_contiguous(vaddr: u64, len: usize) -> bool {
    let spanned = pages_spanned(vaddr, len);
    if spanned <= 1 {
        return true;
    }
    let first_page = vaddr & !(PAGE_SIZE - 1);
    let base = match vmm::virt_to_phys(first_page) {
        Some(p) => p,
        None => return false,
    };
    for i in 1..spanned as u64 {
        match vmm::virt_to_phys(first_page + i * PAGE_SIZE) {
            Some(p) if p == base + i * PAGE_SIZE => {}
            _ => return false,
        }
    }
    true
}

// SAFETY: the methods below uphold the `Hal` implementation-safety contract:
// `dma_alloc` returns a page-aligned, zeroed, physically-contiguous region of
// `pages * 4096` bytes whose virtual pointer is the unique HHDM mapping of the
// returned physical address (so it aliases no other live allocation until
unsafe impl Hal for PaghHal {
    /// Allocate `pages` physically-contiguous frames, zero them, and return the
    fn dma_alloc(pages: usize, _direction: BufferDirection) -> (PhysAddr, NonNull<u8>) {
        let paddr = pmm::alloc_frames_contiguous(pages)
            .expect("PaghHal::dma_alloc: out of contiguous DMA frames");

        let vaddr = vmm::phys_to_virt(paddr);

        // Zero the whole region (the Hal contract requires zeroed pages).
        // SAFETY: `vaddr` is the HHDM mapping of `pages` freshly-allocated
        // contiguous frames we now exclusively own, so the `pages * 4096`-byte
        // range is valid, writable, and unaliased.
        unsafe {
            core::ptr::write_bytes(vaddr as *mut u8, 0, pages * 4096);
        }

        let ptr = NonNull::new(vaddr as *mut u8)
            .expect("PaghHal::dma_alloc: phys_to_virt produced a null pointer");
        (paddr as PhysAddr, ptr)
    }

    /// Free a region previously returned by [`Self::dma_alloc`].
    /// # Safety
    /// `paddr`/`pages` must be the values returned by a prior `dma_alloc` that
    unsafe fn dma_dealloc(paddr: PhysAddr, _vaddr: NonNull<u8>, pages: usize) -> i32 {
        pmm::free_frames_contiguous(paddr as u64, pages);
        0
    }

    /// Translate an MMIO BAR physical address to a higher-half virtual pointer.
    /// # Safety
    /// `paddr`/`size` must describe a valid MMIO region of the device.
    unsafe fn mmio_phys_to_virt(paddr: PhysAddr, size: usize) -> NonNull<u8> {
        let vaddr = vmm::map_mmio(paddr as u64, size as u64)
            .expect("PaghHal::mmio_phys_to_virt: failed to map MMIO BAR region");
        NonNull::new(vaddr as *mut u8)
            .expect("PaghHal::mmio_phys_to_virt: map_mmio produced a null pointer")
    }

    /// Share a kernel buffer with the device and return a device-visible
    /// # Safety
    /// `buffer` must be a valid pointer to a non-empty memory range not
    unsafe fn share(buffer: NonNull<[u8]>, direction: BufferDirection) -> PhysAddr {
        let ptr = buffer.cast::<u8>().as_ptr();
        let vaddr = ptr as u64;
        let len = buffer.len();

        // Direct path: empty or physically-contiguous buffers DMA in place.
        if len == 0 || is_phys_contiguous(vaddr, len) {
            let paddr = vmm::virt_to_phys(vaddr)
                .expect("PaghHal::share: buffer virtual address is not mapped");
            return paddr as PhysAddr;
        }

        // Bounce path: allocate contiguous frames covering the whole length.
        let pages = ((len as u64 + PAGE_SIZE - 1) / PAGE_SIZE) as usize;
        let bounce_paddr = pmm::alloc_frames_contiguous(pages)
            .expect("PaghHal::share: out of contiguous bounce-buffer frames");
        let bounce_vaddr = vmm::phys_to_virt(bounce_paddr);

        // Copy kernel -> bounce for directions the device reads from.
        match direction {
            BufferDirection::DriverToDevice | BufferDirection::Both => {
                // SAFETY: `ptr` is the caller's valid `len`-byte buffer and
                // `bounce_vaddr` is the HHDM mapping of `pages` freshly-owned
                // contiguous frames (>= `len` bytes); the regions live in
                // distinct physical frames, so they do not overlap.
                unsafe {
                    core::ptr::copy_nonoverlapping(ptr, bounce_vaddr as *mut u8, len);
                }
            }
            BufferDirection::DeviceToDriver => {}
        }

        BOUNCE.lock().insert(
            bounce_paddr,
            BounceRecord {
                orig_ptr: ptr,
                len,
                bounce_paddr,
                pages,
                direction,
            },
        );

        bounce_paddr as PhysAddr
    }

    /// Unshare a buffer previously shared with the device.
    /// # Safety
    /// `paddr` must be the value returned by the corresponding `share` call.
    unsafe fn unshare(paddr: PhysAddr, _buffer: NonNull<[u8]>, _direction: BufferDirection) {
        // Remove (and release the lock) before doing the copy / free work.
        let record = BOUNCE.lock().remove(&(paddr as u64));
        let record = match record {
            Some(r) => r,
            None => return, // direct (contiguous) path: nothing to reconcile.
        };

        let bounce_vaddr = vmm::phys_to_virt(record.bounce_paddr);

        // Copy bounce -> kernel for directions the device writes into.
        match record.direction {
            BufferDirection::DeviceToDriver | BufferDirection::Both => {
                // SAFETY: `bounce_vaddr` is the HHDM mapping of the contiguous
                // frames recorded at `share` (>= `record.len` bytes) and
                // `record.orig_ptr` is the original `record.len`-byte buffer;
                // they occupy distinct physical frames, so they do not overlap.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        bounce_vaddr as *const u8,
                        record.orig_ptr,
                        record.len,
                    );
                }
            }
            BufferDirection::DriverToDevice => {}
        }

        pmm::free_frames_contiguous(record.bounce_paddr, record.pages);
    }
}
