use alloc::vec::Vec;

/// Mirror the phy adapter's RX ring depth.
const QUEUE_SIZE: usize = 16;

/// Local xorshift64 PRNG (same shape as the other property routines).
struct XorShift64 {
    state: u64,
}
impl XorShift64 {
    fn new(seed: u64) -> Self {
        XorShift64 {
            state: if seed == 0 { 0x9E3779B97F4A7C15 } else { seed },
        }
    }
    fn next(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }
}

const SENTINEL_FREE: u64 = u64::MAX;

/// A modeled RX ring of `QUEUE_SIZE` buffers. `slots[i] == Some(id)` means
struct ModelNic {
    slots: [Option<u64>; QUEUE_SIZE],
    next_id: u64,
}

impl ModelNic {
    fn new() -> Self {
        // All buffers armed and empty initially (mirrors `VirtIONet::new`
        ModelNic {
            slots: [Some(SENTINEL_FREE); QUEUE_SIZE],
            next_id: 1,
        }
    }

    /// Simulate one frame arriving: fill the first armed-empty buffer.
    fn arrive(&mut self) -> Option<u64> {
        for slot in self.slots.iter_mut() {
            if *slot == Some(SENTINEL_FREE) {
                let id = self.next_id;
                self.next_id += 1;
                *slot = Some(id);
                return Some(id);
            }
        }
        None
    }

    /// `can_recv`: is any armed buffer holding a real frame?
    fn can_recv(&self) -> bool {
        self.slots
            .iter()
            .any(|s| matches!(*s, Some(id) if id != SENTINEL_FREE))
    }

    /// `receive()`: pop the armed buffer holding the smallest frame id
    fn receive(&mut self) -> Option<(usize, u64)> {
        let mut best: Option<(usize, u64)> = None;
        for (i, s) in self.slots.iter().enumerate() {
            if let Some(id) = *s {
                if id != SENTINEL_FREE {
                    match best {
                        Some((_, bid)) if bid <= id => {}
                        _ => best = Some((i, id)),
                    }
                }
            }
        }
        let (slot, id) = best?;
        self.slots[slot] = None; // owned by consumer now
        Some((slot, id))
    }

    /// `recycle_rx_buffer`: return an in-flight buffer to the ring as armed-
    /// empty. Returns false on a double-recycle (would be aliasing).
    fn recycle(&mut self, slot: usize) -> bool {
        if self.slots[slot].is_none() {
            self.slots[slot] = Some(SENTINEL_FREE);
            true
        } else {
            false
        }
    }
}

/// Property 17: across randomized arrival/drain interleavings bounded by the
pub fn p17_poll_preserves_frames() {
    let mut rng = XorShift64::new(0x1517_C0DE_F00D_1700);

    for _trial in 0..128 {
        let mut nic = ModelNic::new();
        let mut delivered: Vec<u64> = Vec::new();
        let mut arrived: Vec<u64> = Vec::new();
        let mut in_flight: Vec<usize> = Vec::new();

        for _step in 0..200 {
            let r = rng.next();
            if (r & 1) == 0 {
                // Arrival (dropped when the ring is full — legitimate
                if let Some(id) = nic.arrive() {
                    arrived.push(id);
                }
            } else if nic.can_recv() {
                // Drain one: receive -> consume(deliver) -> recycle, exactly
                let (slot, id) = nic.receive().expect("can_recv => receive");
                assert_kernel!(
                    !in_flight.contains(&slot),
                    "P17: buffer popped while already in flight (aliasing)"
                );
                in_flight.push(slot);
                delivered.push(id); // delivered exactly once
                let recycled = nic.recycle(slot);
                assert_kernel!(recycled, "P17: recycle of a non-in-flight buffer");
                in_flight.retain(|&s| s != slot);
            }
        }

        // Drain the remainder to compare the full delivered set.
        while nic.can_recv() {
            let (slot, id) = nic.receive().expect("drain");
            delivered.push(id);
            let _ = nic.recycle(slot);
        }

        assert_eq_kernel!(
            delivered.len(),
            arrived.len(),
            "P17: delivered count equals frames that entered the ring"
        );
        let mut ok_order = true;
        for i in 0..delivered.len() {
            if delivered[i] != arrived[i] {
                ok_order = false;
                break;
            }
        }
        assert_kernel!(
            ok_order,
            "P17: frames delivered exactly once in arrival order"
        );
    }
}
