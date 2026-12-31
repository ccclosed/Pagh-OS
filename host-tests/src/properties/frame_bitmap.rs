use crate::frame_bitmap::FrameBitmap;
use proptest::prelude::*;

#[test]
fn crosses_words_and_reuses_earlier_frames() {
    let mut words = [u64::MAX; 3];
    let mut map = FrameBitmap::new(&mut words, 129);
    for i in 63..129 {
        assert!(map.release(i));
    }
    assert_eq!(map.allocate(65), Some(63));
    assert_eq!(map.allocate(1), Some(128));
    assert!(!map.release(129));
    assert!(map.release(0));
    assert!(!map.release(0));
    assert_eq!(map.allocate(usize::MAX), None);
    assert_eq!(map.allocate(1), Some(0));
    assert_eq!(map.allocate(1), None);
}

proptest! {
    #[test]
    fn first_fit_matches_individual_frames(
        initial in prop::collection::vec(any::<bool>(), 0..257),
        ops in prop::collection::vec((0u8..4, 0usize..270), 1..160),
    ) {
        let mut free = initial;
        let mut words = vec![u64::MAX; FrameBitmap::words_for(free.len())];
        let mut map = FrameBitmap::new(&mut words, free.len());
        for (i, &available) in free.iter().enumerate() {
            if available { map.release(i); }
        }
        for (op, n) in ops {
            if op < 2 {
                let changed = free.get_mut(n).is_some_and(|b| !core::mem::replace(b, true));
                prop_assert_eq!(map.release(n), changed);
            } else {
                let count = if op == 2 { 1 } else { n % 12 };
                let expected = (count != 0).then(|| free.windows(count)
                    .position(|run| run.iter().all(|&b| b))).flatten();
                prop_assert_eq!(map.allocate(count), expected);
                if let Some(start) = expected { free[start..start + count].fill(false); }
            }
            prop_assert_eq!(map.free_count(), free.iter().filter(|&&b| b).count());
        }
        for (i, available) in free.into_iter().enumerate() {
            if available { prop_assert_eq!(map.allocate(1), Some(i)); }
        }
        prop_assert_eq!(map.allocate(1), None);
    }
}
