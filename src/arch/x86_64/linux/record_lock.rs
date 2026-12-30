//! POSIX advisory locks: x86-64 `struct flock` и преобразования диапазонов.
//! Конец не включён. EOF включает будущий рост файла до последнего байта off_t.

use super::errno::Errno;
use alloc::vec::Vec;

pub const F_GETLK: u64 = 5;
pub const F_SETLK: u64 = 6;
pub const F_SETLKW: u64 = 7;
pub const F_RDLCK: i16 = 0;
pub const F_WRLCK: i16 = 1;
pub const F_UNLCK: i16 = 2;
pub const FLOCK_SIZE: usize = 32;
const EOF: u64 = 1 << 63;
const MAX_LOCKS: usize = 4096;

/// Файловая система, inode и поколение. Имена и открытые fd не идентифицируют файл.
pub type FileId = (usize, u64, u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub kind: i16,
    pub start: u64,
    pub end: u64,
}

impl Range {
    pub fn decode(raw: &[u8; FLOCK_SIZE], pos: u64, size: u64) -> Result<Self, Errno> {
        let kind = i16::from_ne_bytes([raw[0], raw[1]]);
        if !matches!(kind, F_RDLCK | F_WRLCK | F_UNLCK) {
            return Err(Errno::EINVAL);
        }
        let base = match i16::from_ne_bytes([raw[2], raw[3]]) {
            0 => 0,
            1 => pos,
            2 => size,
            _ => return Err(Errno::EINVAL),
        };
        let offset = i64::from_ne_bytes(raw[8..16].try_into().unwrap());
        let len = i64::from_ne_bytes(raw[16..24].try_into().unwrap());
        let anchor = base as i128 + offset as i128;
        let (start, end) = match len.cmp(&0) {
            core::cmp::Ordering::Equal => (anchor, EOF as i128),
            core::cmp::Ordering::Less => (anchor + len as i128, anchor),
            core::cmp::Ordering::Greater => (anchor, anchor + len as i128),
        };
        if start < 0 {
            return Err(Errno::EINVAL);
        }
        if anchor >= EOF as i128 || end > EOF as i128 {
            return Err(Errno::EOVERFLOW);
        }
        Ok(Self {
            kind,
            start: start as u64,
            end: end as u64,
        })
    }
    fn overlaps(self, other: Self) -> bool {
        self.start < other.end && other.start < self.end
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lock {
    pub file: FileId,
    pub owner: u64,
    pub pid: i32,
    pub range: Range,
}

/// Успешный F_GETLK без конфликта меняет только l_type. Конфликт всегда
/// возвращается в координатах SEEK_SET и с PID владельца, без данных ядра.
pub fn report(raw: &mut [u8; FLOCK_SIZE], conflict: Option<Lock>) {
    let Some(lock) = conflict else {
        raw[..2].copy_from_slice(&F_UNLCK.to_ne_bytes());
        return;
    };
    let r = lock.range;
    let len = if r.end == EOF { 0 } else { r.end - r.start };
    raw.fill(0);
    raw[..2].copy_from_slice(&r.kind.to_ne_bytes());
    raw[8..16].copy_from_slice(&r.start.to_ne_bytes());
    raw[16..24].copy_from_slice(&len.to_ne_bytes());
    raw[24..28].copy_from_slice(&lock.pid.to_ne_bytes());
}

pub struct Locks(Vec<Lock>);

impl Locks {
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    pub fn conflict(&self, req: Lock) -> Option<Lock> {
        self.0
            .iter()
            .copied()
            .filter(|l| {
                l.file == req.file
                    && l.owner != req.owner
                    && l.range.overlaps(req.range)
                    && (req.range.kind == F_WRLCK || l.range.kind == F_WRLCK)
            })
            .min_by_key(|l| l.range.start)
    }

    /// Замена собственной блокировки может оставить левый и правый фрагменты.
    /// Сначала проверяем конфликт и ёмкость: отказ не меняет прежних прав.
    pub fn set(&mut self, mut req: Lock) -> Result<(), Errno> {
        let unlock = req.range.kind == F_UNLCK;
        if !unlock && self.conflict(req).is_some() {
            return Err(Errno::EAGAIN);
        }
        let ours = |l: &Lock| l.file == req.file && l.owner == req.owner;
        let mut left = None;
        let mut right = None;
        let mut removed = 0;
        let replacement = req.range;
        let affected = |l: &Lock| {
            ours(l)
                && (l.range.overlaps(replacement)
                    || (l.range.kind == replacement.kind
                        && (l.range.start == replacement.end || l.range.end == replacement.start)))
        };
        for &l in self.0.iter().filter(|l| affected(l)) {
            removed += 1;
            if l.range.kind == replacement.kind {
                req.range.start = req.range.start.min(l.range.start);
                req.range.end = req.range.end.max(l.range.end);
            } else {
                if l.range.start < replacement.start {
                    left = Some(Lock {
                        range: Range {
                            end: replacement.start,
                            ..l.range
                        },
                        ..l
                    });
                }
                if l.range.end > replacement.end {
                    right = Some(Lock {
                        range: Range {
                            start: replacement.end,
                            ..l.range
                        },
                        ..l
                    });
                }
            }
        }
        let add = left.is_some() as usize + right.is_some() as usize + (!unlock) as usize;
        if self.0.len() - removed + add > MAX_LOCKS {
            return Err(Errno::ENOLCK);
        }
        self.0
            .try_reserve(add.saturating_sub(removed))
            .map_err(|_| Errno::ENOLCK)?;
        self.0.retain(|l| !affected(l));
        self.0.extend(left);
        self.0.extend(right);
        if !unlock {
            self.0.push(req);
        }
        Ok(())
    }

    pub fn release(&mut self, owner: u64, file: Option<FileId>) {
        self.0
            .retain(|l| l.owner != owner || file.is_some_and(|id| id != l.file));
    }
}
