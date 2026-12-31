use crate::drivers::BlockDevice;
use crate::fs::ext2::structs::{BS, SECTORS_PER_BLOCK};
use crate::sync::spinlock::Spinlock;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

struct MockInner {
    data: Vec<u8>,
    crash_after: Option<u32>,
    fail_write: bool,
    read_count: u64,
    write_count: u32,
    flushes: u32,
    /// Opt-in operation log (see [`MockBlockDevice::record_trace`]).
    trace: Option<Vec<Op>>,
    /// Volatile write-cache model (see [`MockBlockDevice::enable_volatile_cache`]):
    volatile: bool,
    stable: Vec<u8>,
    cache: Vec<(usize, usize, Vec<u8>)>,
}

/// One device operation, for the write-ordering assertions of the journal
/// durability test (issue #15).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Op {
    Write(u64),
    Flush,
}

pub struct MockBlockDevice {
    inner: Spinlock<MockInner>,
}

impl MockBlockDevice {
    pub fn fail_next_write(&self) {
        self.inner.lock().fail_write = true;
    }
    pub fn reads(&self) -> u64 {
        self.inner.lock().read_count
    }
    /// Create a mock backed by `num_sectors` * 512 zeroed bytes.
    pub fn new(num_sectors: usize) -> Arc<MockBlockDevice> {
        Arc::new(MockBlockDevice {
            inner: Spinlock::new(MockInner {
                data: vec![0u8; num_sectors * 512],
                crash_after: None,
                fail_write: false,
                read_count: 0,
                write_count: 0,
                flushes: 0,
                trace: None,
                volatile: false,
                stable: Vec::new(),
                cache: Vec::new(),
            }),
        })
    }

    /// Create a mock sized to hold `fs_blocks` worth of 4096-byte FS blocks.
    pub fn with_fs_blocks(fs_blocks: usize) -> Arc<MockBlockDevice> {
        Self::new(fs_blocks * SECTORS_PER_BLOCK as usize)
    }

    /// After `n` successful `write_block` calls, drop all later writes.
    pub fn set_crash_after(&self, n: u32) {
        let mut inner = self.inner.lock();
        inner.crash_after = Some(n);
        inner.write_count = 0;
    }

    /// Disable crash injection and reset the write counter.
    pub fn clear_crash(&self) {
        let mut inner = self.inner.lock();
        inner.crash_after = None;
        inner.write_count = 0;
    }

    /// Read a whole 4096-byte FS block (bypasses crash injection).
    pub fn peek_block(&self, fs_block: u64) -> Vec<u8> {
        let inner = self.inner.lock();
        let start = (fs_block * BS as u64) as usize;
        inner.data[start..start + BS].to_vec()
    }

    /// Overwrite a whole 4096-byte FS block (bypasses crash injection).
    pub fn poke_block(&self, fs_block: u64, data: &[u8]) {
        let mut inner = self.inner.lock();
        let start = (fs_block * BS as u64) as usize;
        let n = core::cmp::min(data.len(), BS);
        inner.data[start..start + n].copy_from_slice(&data[..n]);
    }

    /// Flip/patch a single byte at `fs_block`+`off` (bypasses crash).
    pub fn poke_byte(&self, fs_block: u64, off: usize, val: u8) {
        let mut inner = self.inner.lock();
        let idx = (fs_block * BS as u64) as usize + off;
        inner.data[idx] = val;
    }

    /// Start recording the operation log (writes + flushes). Opt-in so the
    pub fn record_trace(&self) {
        self.inner.lock().trace = Some(Vec::new());
    }

    /// The operations recorded since [`Self::record_trace`] / [`Self::reset_trace`].
    pub fn trace(&self) -> Vec<Op> {
        self.inner.lock().trace.clone().unwrap_or_default()
    }

    /// Clear the recorded operations, keeping recording enabled.
    pub fn reset_trace(&self) {
        if let Some(t) = self.inner.lock().trace.as_mut() {
            t.clear();
        }
    }

    /// How many times the journal asked the device to drain its cache.
    pub fn flush_count(&self) -> u32 {
        self.inner.lock().flushes
    }

    /// Model a device with a **volatile write cache** from here on: writes
    pub fn enable_volatile_cache(&self) {
        let mut inner = self.inner.lock();
        inner.volatile = true;
        inner.stable = inner.data.clone();
        inner.cache.clear();
    }

    /// How many writes are sitting in the volatile cache right now.
    pub fn cached_writes(&self) -> usize {
        self.inner.lock().cache.len()
    }

    /// Power loss: the device keeps the last image it made stable and, of
    pub fn power_loss(&self, keep: usize) {
        let mut inner = self.inner.lock();
        if inner.volatile {
            let stable = inner.stable.clone();
            inner.data = stable;
            let cached = inner.cache.clone();
            let n = core::cmp::min(keep, cached.len());
            for (start, end, bytes) in cached[cached.len() - n..].iter() {
                inner.data[*start..*end].copy_from_slice(bytes);
            }
            inner.cache.clear();
        }
        inner.crash_after = None;
        inner.write_count = 0;
    }
}

impl BlockDevice for MockBlockDevice {
    fn name(&self) -> &str {
        "mock-blk"
    }

    fn read_block(&self, block: u64, buf: &mut [u8]) -> Result<usize, ()> {
        if buf.is_empty() || buf.len() % 512 != 0 {
            return Err(());
        }
        let mut inner = self.inner.lock();
        inner.read_count += 1;
        let start = (block as usize) * 512;
        let end = start + buf.len();
        if end > inner.data.len() {
            return Err(());
        }
        buf.copy_from_slice(&inner.data[start..end]);
        Ok(buf.len())
    }

    fn write_block(&self, block: u64, buf: &[u8]) -> Result<usize, ()> {
        if buf.is_empty() || buf.len() % 512 != 0 {
            return Err(());
        }
        let mut inner = self.inner.lock();
        let start = (block as usize) * 512;
        let end = start + buf.len();
        if end > inner.data.len() {
            return Err(());
        }
        if core::mem::take(&mut inner.fail_write) {
            return Err(());
        }
        inner.write_count += 1;
        let drop_write = match inner.crash_after {
            Some(limit) => inner.write_count > limit,
            None => false,
        };
        if let Some(t) = inner.trace.as_mut() {
            t.push(Op::Write(block));
        }
        if !drop_write {
            inner.data[start..end].copy_from_slice(buf);
            if inner.volatile {
                inner.cache.push((start, end, buf.to_vec()));
            }
        }
        Ok(buf.len())
    }

    /// Total addressable 512-byte sectors = backing byte length / 512.
    fn sector_count(&self) -> u64 {
        (self.inner.lock().data.len() / 512) as u64
    }

    /// Record the WAL's durability barrier. The mock has no volatile cache,
    fn flush(&self) -> Result<(), ()> {
        let mut inner = self.inner.lock();
        inner.flushes += 1;
        if let Some(t) = inner.trace.as_mut() {
            t.push(Op::Flush);
        }
        // A flush is what makes the cache's contents stable.
        if inner.volatile {
            inner.stable = inner.data.clone();
            inner.cache.clear();
        }
        Ok(())
    }
}
