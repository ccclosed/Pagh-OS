//! Снимок файла для ленивых приватных страниц ELF. В обработчике #PF нет I/O.
use super::{VfsError, VfsNode, VfsResult};
use crate::memory::{layout::PAGE_SIZE, pmm, vmm};
use alloc::{sync::Arc, vec::Vec};

/// После чтения доступен только общий неизменяемый срез.
pub struct ImageBytes(Storage);

enum Storage {
    Heap(Vec<u8>),
    Frames { base: u64, pages: usize, len: usize },
}

impl Storage {
    // Большой ELF занимает больше половины фиксированной кучи; уже после
    // первого запуска её крупнейшая свободная дыра может быть меньше образа.
    // Оставляем кучу под метаданные и пробуем отдельно буфер PMM.
    fn new(size: usize) -> Result<Self, VfsError> {
        if size >= 32 * 1024 * 1024 {
            let pages = size.div_ceil(PAGE_SIZE as usize);
            if let Some(base) = pmm::alloc_frames_contiguous(pages) {
                // SAFETY: все pages кадров принадлежат новому буферу в HHDM.
                unsafe { core::ptr::write_bytes(vmm::phys_to_virt(base) as *mut u8, 0, size) };
                return Ok(Self::Frames {
                    base,
                    pages,
                    len: size,
                });
            }
        }
        let mut data = Vec::new();
        data.try_reserve_exact(size)
            .map_err(|_| VfsError::NoSpace)?;
        data.resize(size, 0);
        Ok(Self::Heap(data))
    }
    fn bytes_mut(&mut self) -> &mut [u8] {
        match self {
            Self::Heap(data) => data,
            // SAFETY: единственный владелец непрерывных, инициализированных кадров.
            Self::Frames { base, len, .. } => unsafe {
                core::slice::from_raw_parts_mut(vmm::phys_to_virt(*base) as *mut u8, *len)
            },
        }
    }
}

impl core::ops::Deref for Storage {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Self::Heap(data) => data,
            // SAFETY: HHDM доступен во всех CR3, кадры живут до Drop.
            Self::Frames { base, len, .. } => unsafe {
                core::slice::from_raw_parts(vmm::phys_to_virt(*base) as *const u8, *len)
            },
        }
    }
}

impl Drop for Storage {
    fn drop(&mut self) {
        if let Self::Frames { base, pages, .. } = self {
            pmm::free_frames_contiguous(*base, *pages);
        }
    }
}

impl AsRef<[u8]> for ImageBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}
impl core::ops::Deref for ImageBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.as_ref()
    }
}
impl ImageBytes {
    pub(crate) fn read(node: &(impl VfsNode + ?Sized), size: usize) -> VfsResult<Arc<Self>> {
        if size as u64 > super::elf::ElfLoader::MAX_IMAGE_BYTES {
            return Err(VfsError::InvalidArgument);
        }
        let mut data = Storage::new(size)?;
        let mut off = 0;
        while off < size {
            let n = node.read(off as u64, &mut data.bytes_mut()[off..])?;
            if n == 0 || n > size - off {
                return Err(VfsError::IoError);
            }
            off += n;
        }
        Ok(Arc::new(Self(data)))
    }
}
