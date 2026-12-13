//! Гибридный IPC: ABI kernel ↔ userspace-схемы.
//! схем, без пиннинга страниц и без `unsafe`. Модуль намеренно `core`-only,

pub mod abi;
pub mod capture;
pub mod pin;
pub mod scheme;
pub mod window;

pub use abi::*;
