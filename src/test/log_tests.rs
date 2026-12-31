use crate::log::{self, Level};

pub fn level_filter_monotonicity() {
    let saved = log::level();
    let levels = [
        Level::Error,
        Level::Warn,
        Level::Info,
        Level::Debug,
        Level::Trace,
    ];

    for &l in levels.iter() {
        log::set_level(l);
        for &m in levels.iter() {
            let expected = (m as u8) <= (l as u8);
            assert_eq_kernel!(
                log::enabled(m),
                expected,
                "enabled(M) iff M<=L for the active/message level pair"
            );
        }
    }

    // Restore the prior active level so later boot logging is unaffected.
    log::set_level(saved);
}
