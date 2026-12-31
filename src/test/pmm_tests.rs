use crate::memory::pmm;
pub fn total_frames() {
    let n = pmm::total_frames();
    assert_kernel!(n > 0, "total_frames > 0");
}
pub fn alloc_free() {
    let before = pmm::free_frames();
    let f = pmm::alloc_frame().expect("alloc");
    assert_kernel!(pmm::free_frames() == before - 1, "alloc decreases free");
    pmm::free_frame(f);
    assert_kernel!(pmm::free_frames() == before, "free restores count");
}
pub fn alloc_many() {
    let before = pmm::free_frames();
    let mut frames = [0u64; 8];
    for i in 0..8 {
        frames[i] = pmm::alloc_frame().expect("alloc");
    }
    assert_kernel!(pmm::free_frames() == before - 8, "8 allocs");
    for f in frames {
        pmm::free_frame(f);
    }
    assert_kernel!(pmm::free_frames() == before, "free all");
}
