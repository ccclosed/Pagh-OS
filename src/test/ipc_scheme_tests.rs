use alloc::sync::Arc;

use crate::arch::x86_64::linux::errno::Errno;
use crate::arch::x86_64::linux::mem::VmRegionSet;
use crate::ipc::scheme;
use crate::sync::spinlock::Spinlock;
use crate::task::compat::{self, CompatState};
use crate::task::fd::{FdTable, OpenObject};
use crate::task::scheduler;

pub fn scheme_create() {
    let me = scheduler::current_pid();
    let saved = compat::remove_compat(me);
    let state = CompatState::new(
        FdTable::with_standard_streams(),
        Arc::new(Spinlock::new(VmRegionSet::new(0, 0))),
        me,
    );
    compat::install_compat(me, state);

    assert_eq_kernel!(
        scheme::sys_scheme_create(1, 0, 0, 0),
        Err(Errno::EINVAL),
        "S5a: unknown scheme flags are refused"
    );

    match scheme::sys_scheme_create(0, 0, 0, 0) {
        Ok(fd) => {
            let id = compat::with_current_compat(|cs| match cs.fds.lock().get(fd as u32) {
                Some(OpenObject::Scheme(s)) => Some(s.id()),
                _ => None,
            })
            .flatten()
            .unwrap_or(0);
            assert_kernel!(id != 0, "S5a: the returned fd is a scheme capability");
            assert_kernel!(
                scheme::lookup(id).is_some(),
                "S5a: registry resolves the id"
            );
            let _ = compat::with_current_compat(|cs| cs.fds.lock().close(fd as u32));
            assert_kernel!(
                scheme::lookup(id).is_none(),
                "S5a: closing the last fd drops the scheme"
            );
        }
        Err(_) => assert_kernel!(false, "S5a: scheme create failed"),
    }

    assert_eq_kernel!(
        scheme::sys_scheme_create(0, 0x0000_8000_0000_0000, 0, 0),
        Err(Errno::EFAULT),
        "S5a: out pointer is validated"
    );
    assert_kernel!(
        compat::with_current_compat(|cs| cs.fds.lock().get(3).is_none()).unwrap_or(false),
        "S5a: a failed create rolls its fd back"
    );

    compat::remove_compat(me);
    if let Some(previous) = saved {
        compat::install_compat(me, previous);
    }
}
