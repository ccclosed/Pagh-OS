use crate::errno::Errno;
use crate::io::{plan_close_range, CLOSE_RANGE_CLOEXEC, CLOSE_RANGE_UNSHARE};
use proptest::prelude::*;

#[test]
fn linux_flag_values() {
    assert_eq!(CLOSE_RANGE_UNSHARE, 2);
    assert_eq!(CLOSE_RANGE_CLOEXEC, 4);
}

#[test]
fn inclusive_bounds_and_uint_max() {
    assert_eq!(plan_close_range(3, 3, 0, 8).unwrap().fds, 3..4);
    assert_eq!(plan_close_range(3, u32::MAX, 0, 8).unwrap().fds, 3..8);
    assert_eq!(plan_close_range(8, u32::MAX, 0, 8).unwrap().fds, 8..8);
    assert_eq!(
        plan_close_range(u32::MAX, u32::MAX, 0, 8).unwrap().fds,
        8..8
    );
    assert_eq!(plan_close_range(0, u32::MAX, 0, 0).unwrap().fds, 0..0);
}

#[test]
fn invalid_requests_fail_even_for_empty_tables() {
    assert_eq!(plan_close_range(4, 3, 0, 0), Err(Errno::EINVAL));
    for bit in 0..32 {
        let flag = 1u32 << bit;
        if flag != 2 && flag != 4 {
            assert_eq!(plan_close_range(0, u32::MAX, flag, 0), Err(Errno::EINVAL));
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn range_matches_inclusive_membership(
        first in prop_oneof![0u32..2048, any::<u32>()],
        last in prop_oneof![0u32..2048, any::<u32>(), Just(u32::MAX)],
        flags in prop_oneof![Just(0u32), Just(2u32), Just(4u32), Just(6u32), any::<u32>()],
        capacity in 0usize..=1024,
    ) {
        let result = plan_close_range(first, last, flags, capacity);
        if first > last || flags & !6 != 0 {
            prop_assert_eq!(result, Err(Errno::EINVAL));
        } else {
            let plan = result.unwrap();
            prop_assert!(plan.fds.start <= plan.fds.end);
            prop_assert!(plan.fds.end <= capacity);
            prop_assert_eq!(plan.cloexec, flags & 4 != 0);
            let expected: Vec<usize> = (0..capacity)
                .filter(|&fd| fd as u64 >= u64::from(first) && fd as u64 <= u64::from(last))
                .collect();
            prop_assert_eq!(plan.fds.collect::<Vec<_>>(), expected);
        }
    }
}
