use crate::arch::x86_64::linux::abi::nr;
use crate::arch::x86_64::linux::errno::{encode_errno, Errno};
use crate::arch::x86_64::linux::kill::{KillTarget, INT_MIN};
use crate::arch::x86_64::linux::misc;
use crate::arch::x86_64::linux::regs::SavedRegs;
use crate::arch::x86_64::linux::signal;
use crate::task::compat::{self, CompatState};
use crate::task::fd::FdTable;
use crate::task::scheduler;
use alloc::sync::Arc;

/// A pid never produced by `scheduler::next_pid` (which counts up from 1) and
/// It MUST stay below 2^31: `kill(2)`'s `pid_t` is a 32-bit SIGNED value, so a
const FAKE_PID: u64 = 0x7F00_0001;
/// Leader of the synthetic thread group [`FAKE_GROUP`] (its tgid == its pid).
const FAKE_LEADER: u64 = 0x7F00_0002;
/// Second member of [`FAKE_GROUP`]: proves the one-copy-per-group pick.
const FAKE_MEMBER: u64 = 0x7F00_0003;
const FAKE_GROUP: u64 = FAKE_LEADER;
/// A pid/group that was never installed.
const ABSENT: u64 = 0x7F00_00FF;

/// A minimal synthetic compat state; the VM bookkeeping is never used by the
fn synth(tid: u64, tgid: u64) -> CompatState {
    let mut st = CompatState::new(
        FdTable::with_standard_streams(),
        Arc::new(crate::sync::spinlock::Spinlock::new(
            crate::arch::x86_64::linux::mem::VmRegionSet::new(0, 0),
        )),
        tid,
    );
    st.tgid = tgid;
    st.pgid = tgid;
    st
}

/// `kill(2)` nr 62 through the REAL dispatcher, plus the registry-backed
pub fn kill_dispatch_and_errno() {
    compat::install_compat(FAKE_PID, synth(FAKE_PID, FAKE_PID));
    compat::install_compat(FAKE_LEADER, synth(FAKE_LEADER, FAKE_GROUP));
    compat::install_compat(FAKE_MEMBER, synth(FAKE_MEMBER, FAKE_GROUP));
    // The selftest task gets a synthetic state too, so `tgkill`'s self-pair
    let me = scheduler::current_pid();
    compat::install_compat(me, synth(me, me));

    // ── Handler level: existence probes and the errno matrix ────────────
    assert_eq_kernel!(
        signal::sys_kill(FAKE_PID, 0),
        Ok(0),
        "kill(live pid, 0) is the Ok existence probe"
    );
    assert_eq_kernel!(
        signal::sys_kill(FAKE_LEADER, 0),
        Ok(0),
        "kill(live thread-group leader, 0) succeeds"
    );
    assert_eq_kernel!(
        signal::sys_kill(ABSENT, 0),
        Err(Errno::ESRCH),
        "kill(absent pid, 0) is ESRCH"
    );
    assert_eq_kernel!(
        signal::sys_kill((FAKE_GROUP as i64).wrapping_neg() as u64, 0),
        Ok(0),
        "kill(-pgid, 0) finds the synthetic group"
    );
    assert_eq_kernel!(
        signal::sys_kill((ABSENT as i64).wrapping_neg() as u64, 0),
        Err(Errno::ESRCH),
        "kill(-pgid, 0) with no such group is ESRCH"
    );
    assert_eq_kernel!(
        signal::sys_kill(FAKE_PID, 65),
        Err(Errno::EINVAL),
        "kill(pid, 65) is EINVAL"
    );
    assert_eq_kernel!(
        signal::sys_kill(FAKE_PID, u64::from(u32::MAX)),
        Err(Errno::EINVAL),
        "kill(pid, -1) decodes as a negative int and is EINVAL"
    );
    assert_eq_kernel!(
        signal::sys_kill(INT_MIN as u64, 0),
        Err(Errno::ESRCH),
        "kill(INT_MIN, 0) is the documented ESRCH quirk"
    );

    // ── Target resolution: exactly ONE thread per addressed group ───────
    let members = compat::group_pids(FAKE_GROUP);
    assert_eq_kernel!(
        members,
        alloc::vec![FAKE_LEADER, FAKE_MEMBER],
        "group snapshot lists both members ascending"
    );
    assert_eq_kernel!(
        signal::resolve_kill_targets(KillTarget::Group(FAKE_GROUP)),
        alloc::vec![FAKE_LEADER],
        "a group signal is queued once, on the leader"
    );
    assert_eq_kernel!(
        signal::resolve_kill_targets(KillTarget::Pid(FAKE_MEMBER)),
        alloc::vec![FAKE_MEMBER],
        "a positive pid is addressed exactly"
    );
    assert_kernel!(
        signal::resolve_kill_targets(KillTarget::Group(ABSENT)).is_empty(),
        "an absent group resolves to no target"
    );

    // ── Dispatcher level: nr 62 is gated in AND routed ──────────────────
    let call = |nr_raw: u64, a0: u64, a1: u64| -> u64 {
        let mut regs = SavedRegs::default();
        regs.rax = nr_raw;
        regs.rdi = a0;
        regs.rsi = a1;
        // The entry stub is what stores the dispatcher's return value into the
        crate::arch::x86_64::linux::linux_dispatch(&mut regs, 0)
    };
    assert_eq_kernel!(
        call(nr::KILL, FAKE_PID, 0),
        0,
        "dispatcher routes nr 62: kill(live pid, 0) -> 0"
    );
    assert_eq_kernel!(
        call(nr::KILL, ABSENT, 0),
        encode_errno(Errno::ESRCH),
        "dispatcher routes nr 62: kill(absent pid, 0) -> -ESRCH"
    );
    assert_eq_kernel!(
        call(nr::KILL, FAKE_PID, 65),
        encode_errno(Errno::EINVAL),
        "dispatcher routes nr 62: kill(pid, 65) -> -EINVAL"
    );
    assert_eq_kernel!(
        call(1000, 0, 0),
        encode_errno(Errno::ENOSYS),
        "a number outside SUPPORTED_SYSCALLS still returns -ENOSYS"
    );

    // ── tgkill (234): the (tgid, tid) PAIR is what is addressed ─────────
    // From the in-guest verification of issue #12 (finding f1): a nonexistent
    let member_tgid = compat::tgid_of(FAKE_MEMBER);
    assert_eq_kernel!(
        misc::sys_tgkill(me, me, 0),
        Ok(0),
        "tgkill(self tgid, self tid, 0) is the valid self-pair probe"
    );
    assert_eq_kernel!(
        misc::sys_tgkill(member_tgid, FAKE_MEMBER, 0),
        Ok(0),
        "tgkill(leader tgid, member tid, 0) is a valid pair"
    );
    assert_eq_kernel!(
        misc::sys_tgkill(me, ABSENT, 0),
        Err(Errno::ESRCH),
        "tgkill(<valid tgid>, nonexistent tid, 0) is ESRCH"
    );
    assert_eq_kernel!(
        misc::sys_tgkill(FAKE_PID, me, 0),
        Err(Errno::ESRCH),
        "tgkill(<foreign tgid>, existing tid, 0) is ESRCH (tgid mismatch)"
    );
    assert_eq_kernel!(
        misc::sys_tgkill(FAKE_GROUP + 999, FAKE_MEMBER, 0),
        Err(Errno::ESRCH),
        "tgkill(nonexistent tgid, existing tid, 0) is ESRCH"
    );
    assert_eq_kernel!(
        misc::sys_tgkill(me, (-1i64) as u64, 0),
        Err(Errno::ESRCH),
        "tgkill with a negative tid is ESRCH"
    );
    assert_eq_kernel!(
        misc::sys_tgkill(me, me, 65),
        Err(Errno::EINVAL),
        "tgkill with an invalid signal is EINVAL (before the pair check)"
    );

    // ── Cleanup: leave the registry exactly as found ────────────────────
    compat::remove_compat(me);
    compat::remove_compat(FAKE_PID);
    compat::remove_compat(FAKE_LEADER);
    compat::remove_compat(FAKE_MEMBER);
    assert_kernel!(
        !compat::compat_exists(FAKE_PID)
            && !compat::compat_exists(FAKE_LEADER)
            && !compat::compat_exists(FAKE_MEMBER),
        "synthetic compat states were removed"
    );
}
