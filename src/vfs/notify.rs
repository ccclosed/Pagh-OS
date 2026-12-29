//! Наблюдения за inode, не за строками пути. ФС публикует события после
//! успешного commit. Реестр не удерживает закрытые экземпляры и их очереди.
use super::VfsNode;
use crate::sync::spinlock::Spinlock;
use alloc::{
    collections::VecDeque,
    sync::{Arc, Weak},
    vec::Vec,
};

pub type Key = (usize, u64, u32);
pub const CREATE: u32 = 0x100;
pub const DELETE: u32 = 0x200;
pub const DELETE_SELF: u32 = 0x400;
pub const MODIFY: u32 = 2;
pub const ISDIR: u32 = 0x4000_0000;
const IGNORED: u32 = 0x8000;
const OVERFLOW: u32 = 0x4000;
const ONESHOT: u32 = 0x8000_0000;
const MAX_EVENTS: usize = 256;
const MAX_WATCHES: usize = 2048;
static INSTANCES: Spinlock<Vec<Weak<Instance>>> = Spinlock::new(Vec::new());

struct Watch {
    wd: i32,
    key: Key,
    mask: u32,
    _node: Arc<dyn VfsNode>,
}
struct Queue {
    next: i32,
    watches: Vec<Watch>,
    events: VecDeque<Vec<u8>>,
}

impl Queue {
    fn push(&mut self, wd: i32, mask: u32, name: &str) {
        if self.events.len() > MAX_EVENTS {
            return;
        }
        let (wd, mask, name) = if self.events.len() == MAX_EVENTS {
            (-1, OVERFLOW, "")
        } else {
            (wd, mask, name)
        };
        let len = if name.is_empty() {
            0
        } else {
            (name.len() + 1).next_multiple_of(16)
        };
        let mut event = Vec::with_capacity(16 + len);
        event.extend_from_slice(&wd.to_le_bytes());
        event.extend_from_slice(&mask.to_le_bytes());
        event.extend_from_slice(&0u32.to_le_bytes()); // cookie: нет пары MOVE
        event.extend_from_slice(&(len as u32).to_le_bytes());
        event.extend_from_slice(name.as_bytes());
        event.resize(16 + len, 0);
        if self.events.back() != Some(&event) {
            self.events.push_back(event);
        }
    }
    fn notify(&mut self, key: Key, mask: u32, name: &str) {
        let Some(pos) = self.watches.iter().position(|w| w.key == key) else {
            return;
        };
        let Watch { wd, mask: want, .. } = self.watches[pos];
        let matched = want & mask & 0xfff != 0;
        if matched {
            self.push(wd, mask, name);
        }
        if mask & DELETE_SELF != 0 || matched && want & ONESHOT != 0 {
            self.watches.swap_remove(pos);
            self.push(wd, IGNORED, "");
        }
    }
}

pub struct Instance(Spinlock<Queue>);
impl Instance {
    pub fn new() -> Arc<Self> {
        let instance = Arc::new(Self(Spinlock::new(Queue {
            next: 1,
            watches: Vec::new(),
            events: VecDeque::new(),
        })));
        let mut registry = INSTANCES.lock();
        registry.retain(|w| w.strong_count() != 0);
        registry.push(Arc::downgrade(&instance));
        instance
    }
    pub fn ready(&self) -> bool {
        !self.0.lock().events.is_empty()
    }
    pub fn add(&self, key: Key, node: Arc<dyn VfsNode>, mask: u32) -> Result<i32, AddError> {
        let mut q = self.0.lock();
        if let Some(old) = q.watches.iter_mut().find(|w| w.key == key) {
            if mask & 0x1000_0000 != 0 {
                return Err(AddError::Exists);
            }
            if mask & 0x2000_0000 != 0 {
                old.mask |= mask;
            } else {
                old.mask = mask;
            }
            return Ok(old.wd);
        }
        if q.watches.len() >= MAX_WATCHES {
            return Err(AddError::Full);
        }
        let wd = q.next;
        q.next = wd.checked_add(1).ok_or(AddError::Full)?;
        q.watches.push(Watch {
            wd,
            key,
            mask,
            _node: node,
        });
        Ok(wd)
    }
    pub fn remove_watch(&self, wd: i32) -> bool {
        let mut q = self.0.lock();
        let Some(idx) = q.watches.iter().position(|w| w.wd == wd) else {
            return false;
        };
        q.watches.swap_remove(idx);
        q.push(wd, IGNORED, "");
        true
    }
    /// None — очередь пуста, пустой вектор — даже первая запись не помещается.
    pub fn take(&self, max: usize) -> Option<Vec<u8>> {
        let mut q = self.0.lock();
        q.events.front()?;
        let mut result = Vec::new();
        while q
            .events
            .front()
            .is_some_and(|e| e.len() <= max - result.len())
        {
            if let Some(e) = q.events.pop_front() {
                result.extend_from_slice(&e);
            }
        }
        Some(result)
    }
}
pub enum AddError {
    Full,
    Exists,
}
impl VfsNode for Instance {
    fn name(&self) -> &str {
        "anon_inode:inotify"
    }
    fn is_directory(&self) -> bool {
        false
    }
    fn notifications(&self) -> Option<&Instance> {
        Some(self)
    }
}

pub fn emit(key: Key, mask: u32, name: &str) {
    INSTANCES.lock().retain(|w| {
        let Some(instance) = w.upgrade() else {
            return false;
        };
        instance.0.lock().notify(key, mask, name);
        true
    });
}
