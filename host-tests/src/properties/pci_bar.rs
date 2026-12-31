use crate::pci_bar::memory_base;
use proptest::prelude::*;

#[test]
fn ovmf_nvme_base_can_have_a_zero_low_half() {
    assert_eq!(memory_base(4, 0x70), Some(0x70_0000_0000));
    assert_eq!(memory_base(4, 0), None);
    assert_eq!(memory_base(4, u32::MAX), None);
    assert_eq!(memory_base(0, 0x70), None);
    assert_eq!(memory_base(u32::MAX, u32::MAX), None);
}

proptest! {
    #[test]
    fn memory_bar_width_and_attributes(
        page in 1u32..=0xfffff, hi in 0u32..0xffff, prefetch in any::<bool>(),
    ) {
        let low = page << 12;
        let flags = if prefetch { 8 } else { 0 };
        let lo = low | flags;
        prop_assert_eq!(memory_base(lo, hi), Some(u64::from(low)));
        prop_assert_eq!(memory_base(lo | 4, hi), Some(u64::from(hi) << 32 | u64::from(low)));
        for invalid in [1, 2, 3, 5, 6, 7] {
            prop_assert_eq!(memory_base(lo | invalid, hi), None);
        }
    }
}
