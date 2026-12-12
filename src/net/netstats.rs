//! Счётчики канала: байты и пакеты в каждом направлении.
//! [`crate::net::Stack::step`] под локом `NET`, и второй спинлок в этой
//! `lock`/`unlock`. Модуль остаётся `core`-only, поэтому `host-tests`

use core::sync::atomic::{AtomicU64, Ordering};

/// Снимок счётчиков канала на момент чтения.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkCounters {
    /// Байты, принятые стеком от драйвера (включая заголовки кадра).
    pub rx_bytes: u64,
    /// Кадры, принятые стеком от драйвера.
    pub rx_packets: u64,
    /// Байты, переданные драйверу (включая заголовки кадра).
    pub tx_bytes: u64,
    /// Кадры, которые драйвер принял к передаче.
    pub tx_packets: u64,
}

/// Набор счётчиков одного канала с атомарным инкрементом.
pub struct CounterSet {
    rx_bytes: AtomicU64,
    rx_packets: AtomicU64,
    tx_bytes: AtomicU64,
    tx_packets: AtomicU64,
}

impl CounterSet {
    /// Нулевые счётчики.
    pub const fn new() -> Self {
        CounterSet {
            rx_bytes: AtomicU64::new(0),
            rx_packets: AtomicU64::new(0),
            tx_bytes: AtomicU64::new(0),
            tx_packets: AtomicU64::new(0),
        }
    }

    /// Учесть кадр, отданный драйвером стеку.
    pub fn record_rx(&self, len: usize) {
        if len == 0 {
            return;
        }
        self.rx_bytes.fetch_add(len as u64, Ordering::Relaxed);
        self.rx_packets.fetch_add(1, Ordering::Relaxed);
    }

    /// Учесть кадр, принятый драйвером к передаче.
    pub fn record_tx(&self, len: usize) {
        if len == 0 {
            return;
        }
        self.tx_bytes.fetch_add(len as u64, Ordering::Relaxed);
        self.tx_packets.fetch_add(1, Ordering::Relaxed);
    }

    /// Согласованно-поштучно прочитать четыре счётчика.
    pub fn snapshot(&self) -> LinkCounters {
        LinkCounters {
            rx_bytes: self.rx_bytes.load(Ordering::Relaxed),
            rx_packets: self.rx_packets.load(Ordering::Relaxed),
            tx_bytes: self.tx_bytes.load(Ordering::Relaxed),
            tx_packets: self.tx_packets.load(Ordering::Relaxed),
        }
    }
}

impl Default for CounterSet {
    fn default() -> Self {
        Self::new()
    }
}

/// Счётчики единственного канала этой сборки (второго NIC-а нет).
pub static LINK: CounterSet = CounterSet::new();
