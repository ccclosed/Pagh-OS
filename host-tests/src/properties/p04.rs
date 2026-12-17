// Feature: linux-binary-compat, Property 4: Supported-set membership is exact

use crate::abi::{is_supported, nr, SUPPORTED_SYSCALLS};
use proptest::prelude::*;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// For any `nr`, `is_supported(nr)` is true iff `nr` is in the enumerated set.
    #[test]
    fn supported_set_membership_is_exact(
        n in prop_oneof![0u64..512, 0x5000u64..0x5010, any::<u64>()],
    ) {
        let expected = SUPPORTED_SYSCALLS.contains(&n);
        prop_assert_eq!(is_supported(n), expected,
            "is_supported({}) disagreed with membership in the enumerated set", n);
    }
}

/// Explicitly out-of-scope syscalls must never be supported (R11.4, R11.5).
///
/// NOTE (updated with the Linux-compat layer): clone(56) and futex(202) ARE
/// supported these days (fork/clone + threads landed). Direct fork(57) uses
/// the same COW path; only direct vfork(58) remains out of scope.
#[test]
fn out_of_scope_syscalls_are_unsupported() {
    assert!(is_supported(56), "clone must be supported");
    assert!(is_supported(202), "futex must be supported");
    assert!(is_supported(4), "stat must be supported (musl std calls it)");
    assert_eq!(nr::FORK, 57);
    assert!(is_supported(57), "fork must be supported");
    assert!(!is_supported(58), "vfork must be unsupported");

    // A random number not in the set.
    let random_unsupported = 999_999u64;
    assert!(!SUPPORTED_SYSCALLS.contains(&random_unsupported));
    assert!(!is_supported(random_unsupported));
}
