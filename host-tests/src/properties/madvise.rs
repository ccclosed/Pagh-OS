use crate::errno::Errno;
use crate::mem::{anonymous_discard_covers, plan_madvise, MadviseAction, MmapRegion, VmRegionSet};
use proptest::prelude::*;

fn region(base: u64, pages: u64, anon: bool) -> MmapRegion {
    MmapRegion {
        base,
        pages,
        writable: true,
        nx: true,
        prot: 3,
        anon,
        backing: None,
    }
}

proptest! {
    #[test]
    fn madvise_never_panics_and_accepted_ranges_are_aligned(
        addr in any::<u64>(), len in any::<u64>(), advice in any::<u64>(),
    ) {
        if let Ok((end, _)) = plan_madvise(addr, len, advice) {
            prop_assert_eq!(addr % 4096, 0);
            prop_assert_eq!(end % 4096, 0);
            prop_assert!(end >= addr);
            prop_assert!(end <= 0x8000_0000_0000);
            prop_assert!(end - addr >= len);
            prop_assert!(end - addr - len < 4096);
        }
    }

    #[test]
    fn adjacent_anonymous_regions_cover_but_a_hole_or_file_does_not(
        left in 1u64..1024, right in 1u64..1024,
    ) {
        let start = 0x2000_0000;
        let middle = start + left * 4096;
        let end = middle + right * 4096;
        let mut vm = VmRegionSet::new(0x100000, start);
        vm.mmaps = [region(start, left, true), region(middle, right, true)].into();
        prop_assert!(anonymous_discard_covers(&vm, start, end));
        vm.mmaps[1].anon = false;
        prop_assert!(!anonymous_discard_covers(&vm, start, end));
        vm.mmaps[1].anon = true;
        vm.mmaps[1].base += 4096;
        prop_assert!(!anonymous_discard_covers(&vm, start, end));
    }
}

#[test]
fn discard_rounds_length_and_refuses_unknown_or_destructive_unimplemented_advice() {
    assert_eq!(
        plan_madvise(0x4000, 1, 4),
        Ok((0x5000, MadviseAction::Discard))
    );
    assert_eq!(
        plan_madvise(0x4000, 0, 4),
        Ok((0x4000, MadviseAction::Discard))
    );
    assert_eq!(plan_madvise(0x4001, 0, 4), Err(Errno::EINVAL));
    for advice in [5, 9, 10, 11, 18, 22, 23, u64::MAX] {
        assert_eq!(plan_madvise(0x4000, 4096, advice), Err(Errno::EINVAL));
    }
    for advice in [0, 1, 2, 3, 8, 14, 15] {
        assert_eq!(
            plan_madvise(0x4000, 4096, advice),
            Ok((0x5000, MadviseAction::Hint))
        );
    }
    assert!(plan_madvise(0x7fff_ffff_f000, 4097, 4).is_err());
    assert!(plan_madvise(0x4000, u64::MAX, 4).is_err());
}

#[test]
fn brk_only_covers_grown_pages_and_refuses_range_past_the_break() {
    let mut vm = VmRegionSet::new(0x4000, 0x100000);
    assert!(!anonymous_discard_covers(&vm, 0x4000, 0x5000));
    vm.current_brk = 0x5001;
    assert!(anonymous_discard_covers(&vm, 0x4000, 0x6000));
    assert!(!anonymous_discard_covers(&vm, 0x4000, 0x7000));
    assert!(!anonymous_discard_covers(&vm, 0x3000, 0x5000));
}
