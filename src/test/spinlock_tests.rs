use crate::sync::spinlock::Spinlock;
pub fn lock_unlock() {
    let l = Spinlock::new(42u64);
    {
        assert_eq_kernel!(*l.lock(), 42, "lock read");
    }
    assert_eq_kernel!(*l.lock(), 42, "relock");
}
pub fn try_lock() {
    let l = Spinlock::new(0u64);
    assert_kernel!(l.try_lock().is_some(), "try_lock free");
    let g = l.lock();
    assert_kernel!(l.try_lock().is_none(), "try_lock held");
    drop(g);
}
pub fn mutate() {
    let l = Spinlock::new(0u64);
    {
        *l.lock() = 99;
    }
    assert_eq_kernel!(*l.lock(), 99, "mutate");
}
