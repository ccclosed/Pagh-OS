use crate::arch::x86_64::linux::misc::{sysinfo_loads, SYSTEM_LOAD_FIXED_ONE};
use crate::task::scheduler;

pub fn loads_match_the_procfs_view_in_fixed_point() {
    let (one, five, fifteen) = scheduler::load_averages();
    let loads = sysinfo_loads();
    let convert = |hundredths: u32| -> u64 {
        (hundredths as u64).saturating_mul(SYSTEM_LOAD_FIXED_ONE) / 100
    };
    assert_eq_kernel!(
        loads[0],
        convert(one),
        "sysinfo 1-minute load is the scheduler average in 16.16"
    );
    assert_eq_kernel!(
        loads[1],
        convert(five),
        "sysinfo 5-minute load is the scheduler average in 16.16"
    );
    assert_eq_kernel!(
        loads[2],
        convert(fifteen),
        "sysinfo 15-minute load is the scheduler average in 16.16"
    );
    // A whole-number load is exactly one fixed-point unit; hundredths are
    assert_eq_kernel!(
        convert(100),
        SYSTEM_LOAD_FIXED_ONE,
        "load 1.00 converts to exactly one fixed-point unit"
    );
    assert_eq_kernel!(convert(0), 0, "load 0.00 converts to zero");
}
