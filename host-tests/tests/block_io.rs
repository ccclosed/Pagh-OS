extern crate alloc;

#[path = "../../src/drivers/block.rs"]
mod block_contract;
#[path = "../../src/fs/device.rs"]
pub mod fs_device;

pub mod drivers {
    pub mod block {
        pub use crate::block_contract::*;
    }

    pub use block::*;
}

pub mod fs {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum FsError {
        IoError,
    }

    pub mod format_policy {
        #[derive(Clone, Copy)]
        pub struct Probe(bool);

        impl Probe {
            pub fn new(_: &[u8]) -> Self {
                Self(false)
            }

            pub fn unreadable() -> Self {
                Self(true)
            }

            pub fn is_decided(&self) -> bool {
                self.0
            }

            pub fn feed(&mut self, _: &[u8]) {}
        }
    }

    pub use crate::fs_device as device;
}

use std::sync::Mutex;

use drivers::{BlockDevice, BlockError, BlockGeometry};

struct MockDevice {
    data: Mutex<Vec<u8>>,
    short_read: bool,
    short_write: bool,
    read_only: bool,
    dead: bool,
}

impl MockDevice {
    fn new(sectors: usize) -> Self {
        let mut data = vec![0; sectors * 512];
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = (index % 251) as u8;
        }
        Self {
            data: Mutex::new(data),
            short_read: false,
            short_write: false,
            read_only: false,
            dead: false,
        }
    }

    fn short_reader(sectors: usize) -> Self {
        Self {
            short_read: true,
            ..Self::new(sectors)
        }
    }

    fn short_writer(sectors: usize) -> Self {
        Self {
            short_write: true,
            ..Self::new(sectors)
        }
    }

    fn read_only(sectors: usize) -> Self {
        Self {
            read_only: true,
            ..Self::new(sectors)
        }
    }

    fn dead(sectors: usize) -> Self {
        Self {
            dead: true,
            ..Self::new(sectors)
        }
    }
}

impl BlockDevice for MockDevice {
    fn name(&self) -> &str {
        "mock"
    }

    fn read_block(&self, sector: u64, dst: &mut [u8]) -> Result<usize, ()> {
        let start = usize::try_from(sector)
            .map_err(|_| ())?
            .checked_mul(512)
            .ok_or(())?;
        let actual = if self.short_read && !dst.is_empty() {
            dst.len() - 1
        } else {
            dst.len()
        };
        let end = start.checked_add(actual).ok_or(())?;
        let data = self.data.lock().unwrap();
        dst[..actual].copy_from_slice(data.get(start..end).ok_or(())?);
        Ok(actual)
    }

    fn write_block(&self, sector: u64, src: &[u8]) -> Result<usize, ()> {
        if self.read_only {
            return Err(());
        }
        let start = usize::try_from(sector)
            .map_err(|_| ())?
            .checked_mul(512)
            .ok_or(())?;
        let actual = if self.short_write && !src.is_empty() {
            src.len() - 1
        } else {
            src.len()
        };
        let end = start.checked_add(actual).ok_or(())?;
        let mut data = self.data.lock().unwrap();
        data.get_mut(start..end)
            .ok_or(())?
            .copy_from_slice(&src[..actual]);
        Ok(actual)
    }

    fn sector_count(&self) -> u64 {
        (self.data.lock().unwrap().len() / 512) as u64
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn is_dead(&self) -> bool {
        self.dead
    }
}

#[test]
fn sector_geometry_and_unknown_capacity_are_validated() {
    let known = BlockGeometry::legacy(4);
    assert_eq!(
        block_contract::validate_sector_range(known, false, false, false, 3, 512),
        Ok(())
    );
    assert_eq!(
        block_contract::validate_sector_range(known, false, false, false, 4, 1),
        Err(BlockError::OutOfBounds)
    );
    assert_eq!(
        block_contract::validate_sector_range(
            BlockGeometry::unknown(),
            false,
            false,
            false,
            u64::MAX,
            1,
        ),
        Err(BlockError::Overflow)
    );
    assert_eq!(
        block_contract::validate_sector_count(known, u64::MAX, 1),
        Err(BlockError::Overflow)
    );
    assert_eq!(
        block_contract::translate_partition_range(10, 4, 3, 512),
        Ok(13)
    );
    assert_eq!(
        block_contract::translate_partition_range(10, 4, 4, 1),
        Err(BlockError::OutOfBounds)
    );
    assert_eq!(
        block_contract::translate_partition_range(u64::MAX, 2, 1, 512),
        Err(BlockError::Overflow)
    );
}

#[test]
fn exact_operations_report_short_io_dead_and_read_only() {
    let short = MockDevice::short_reader(2);
    let mut data = [0u8; 512];
    assert_eq!(
        (&short as &dyn BlockDevice).read_exact(0, &mut data),
        Err(BlockError::ShortTransfer {
            expected: 512,
            actual: 511,
        })
    );

    let short = MockDevice::short_writer(2);
    assert_eq!(
        (&short as &dyn BlockDevice).write_exact(0, &data),
        Err(BlockError::ShortTransfer {
            expected: 512,
            actual: 511,
        })
    );

    let read_only = MockDevice::read_only(2);
    assert_eq!(
        (&read_only as &dyn BlockDevice).write_exact(0, &[1]),
        Err(BlockError::ReadOnly)
    );

    let dead = MockDevice::dead(2);
    assert_eq!(
        (&dead as &dyn BlockDevice).read_exact(0, &mut data),
        Err(BlockError::DeviceDead)
    );

    assert_eq!(
        block_contract::check_transfer_result(4, Ok(5)),
        Err(BlockError::OverTransfer {
            expected: 4,
            actual: 5,
        })
    );
    assert_eq!(
        block_contract::check_transfer_result(4, Err(())),
        Err(BlockError::Io)
    );
    assert_eq!(
        block_contract::validate_sector_count(
            BlockGeometry {
                sector_size_bytes: 4096,
                sector_count: 4,
            },
            0,
            1,
        ),
        Err(BlockError::InvalidGeometry)
    );
}

#[test]
fn byte_reads_cover_partial_sectors_and_check_boundaries() {
    let device = MockDevice::new(3);
    let mut output = [0u8; 520];
    fs::device::read_bytes(&device, 509, &mut output).unwrap();

    let data = device.data.lock().unwrap();
    assert_eq!(&output[..], &data[509..1029]);
    drop(data);

    let mut at_end = [0u8; 1];
    assert_eq!(
        fs::device::read_bytes(&device, 1536, &mut at_end),
        Err(fs::FsError::IoError)
    );
    assert_eq!(fs::device::read_bytes(&device, 1536, &mut []), Ok(()));
    assert_eq!(
        fs::device::read_bytes(&device, u64::MAX, &mut []),
        Err(fs::FsError::IoError)
    );
}

#[test]
fn byte_reads_reject_short_transfers_and_default_ops_are_unsupported() {
    let short = MockDevice::short_reader(2);
    let mut output = [0u8; 1];
    assert_eq!(
        fs::device::read_bytes(&short, 10, &mut output),
        Err(fs::FsError::IoError)
    );

    let device = MockDevice::new(2);
    assert_eq!(
        (&device as &dyn BlockDevice).discard(0, 1),
        Err(BlockError::Unsupported)
    );
    assert_eq!(
        (&device as &dyn BlockDevice).write_zeroes(0, 1),
        Err(BlockError::Unsupported)
    );

    let replacement = [0xA5; 512];
    (&device as &dyn BlockDevice)
        .write_exact(1, &replacement)
        .unwrap();
    assert_eq!(&device.data.lock().unwrap()[512..1024], &replacement[..]);
}
