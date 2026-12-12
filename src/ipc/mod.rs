//! Гибридный IPC: ABI kernel ↔ userspace-схемы.
//!
//! Этап S1 — только плоский ABI (`abi`) без диспетчера сисколлов, без реестра
//! схем, без пиннинга страниц и без `unsafe`. Модуль намеренно `core`-only,
//! чтобы `host-tests` подключал `abi.rs` напрямую через `#[path]`.
//!
//! Дизайн и границы — в `README.md` этой папки и `docs/ipc-spec.md`.

pub mod abi;
pub mod capture;
pub mod pin;
pub mod window;

pub use abi::*;
