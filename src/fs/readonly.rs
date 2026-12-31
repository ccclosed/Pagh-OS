//! Единый контракт неизменяемых томов. Явно возвращаем ReadOnly для всех
//! поддерживаемых этими драйверами мутаций, включая операции над именами.

macro_rules! read_only_node {
    () => {
        fn is_read_only(&self) -> bool {
            true
        }

        fn write(&self, _: u64, _: &[u8]) -> $crate::vfs::VfsResult<usize> {
            Err($crate::vfs::VfsError::ReadOnly)
        }

        fn truncate(&self, _: u64) -> $crate::vfs::VfsResult<()> {
            Err($crate::vfs::VfsError::ReadOnly)
        }

        fn set_mode(&self, _: u32) -> $crate::vfs::VfsResult<()> {
            Err($crate::vfs::VfsError::ReadOnly)
        }

        fn set_owner(&self, _: u32, _: u32) -> $crate::vfs::VfsResult<()> {
            Err($crate::vfs::VfsError::ReadOnly)
        }

        fn create_dir(
            &self,
            _: &str,
        ) -> $crate::vfs::VfsResult<::alloc::sync::Arc<dyn $crate::vfs::VfsNode>> {
            Err($crate::vfs::VfsError::ReadOnly)
        }

        fn create_file(
            &self,
            _: &str,
        ) -> $crate::vfs::VfsResult<::alloc::sync::Arc<dyn $crate::vfs::VfsNode>> {
            Err($crate::vfs::VfsError::ReadOnly)
        }

        fn create_symlink(
            &self,
            _: &str,
            _: &[u8],
        ) -> $crate::vfs::VfsResult<::alloc::sync::Arc<dyn $crate::vfs::VfsNode>> {
            Err($crate::vfs::VfsError::ReadOnly)
        }

        fn link(
            &self,
            _: &str,
            _: &::alloc::sync::Arc<dyn $crate::vfs::VfsNode>,
        ) -> $crate::vfs::VfsResult<::alloc::sync::Arc<dyn $crate::vfs::VfsNode>> {
            Err($crate::vfs::VfsError::ReadOnly)
        }

        fn remove(&self, _: &str) -> $crate::vfs::VfsResult<()> {
            Err($crate::vfs::VfsError::ReadOnly)
        }
    };
}

pub(crate) use read_only_node;
