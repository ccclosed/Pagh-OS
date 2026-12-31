use core::fmt::Write;

/// A log line longer than `LINE_MAX` must be truncated, never overrun.
/// superblock dump into an `[ERROR]` line; on a real machine the same panic
/// kills the kernel, because `panic = "abort"`.
pub fn overlong_line_is_truncated_not_panicking() {
    let limit = crate::logfile::LINE_MAX;
    let long = "x".repeat(limit * 2);
    let mut line = crate::logfile::FixedLine::new();
    // Several `write_str` calls, exactly like a multi-argument `write!`.
    let formatted = write!(line, "prefix: {}{}{}", long, long, "tail").is_ok();
    assert_kernel!(formatted, "formatting an overlong line must not fail");
    let bytes = line.as_bytes();
    assert_kernel!(bytes.len() <= limit, "truncated line fits LINE_MAX");
    assert_kernel!(
        bytes.last() == Some(&b'\n'),
        "a truncated line ends with the truncation marker"
    );

    // A line that fits exactly to the limit is stored whole, without marker.
    let mut exact = crate::logfile::FixedLine::new();
    let fit = "y".repeat(limit - 1);
    let _ = write!(exact, "{}", fit);
    assert_eq_kernel!(
        exact.as_bytes().len(),
        limit - 1,
        "an exact-fit line is not truncated"
    );

    // And the very next byte truncates instead of overrunning the buffer.
    let _ = write!(exact, "{}", "z");
    assert_eq_kernel!(
        exact.as_bytes().len(),
        limit,
        "an overlong line fills the buffer and stops"
    );
    assert_kernel!(
        exact.as_bytes().last() == Some(&b'\n'),
        "the buffer's last byte is the truncation marker"
    );
}
