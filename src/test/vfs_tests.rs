use crate::vfs::VfsNode;
struct Null;
impl VfsNode for Null {
    fn name(&self) -> &str {
        "null"
    }
    fn is_directory(&self) -> bool {
        false
    }
    fn read(&self, _: u64, _: &mut [u8]) -> crate::vfs::VfsResult<usize> {
        Ok(0)
    }
    fn write(&self, _: u64, b: &[u8]) -> crate::vfs::VfsResult<usize> {
        Ok(b.len())
    }
}
pub fn read_zero() {
    assert_eq_kernel!(Null.read(0, &mut [0u8; 16]).unwrap(), 0, "null read 0");
}
pub fn write_all() {
    assert_eq_kernel!(Null.write(0, &[1, 2, 3]).unwrap(), 3, "null write");
}
pub fn not_dir() {
    assert_kernel!(!Null.is_directory(), "not dir");
}
pub fn readdir_err() {
    assert_kernel!(Null.readdir().is_err(), "no readdir");
}
