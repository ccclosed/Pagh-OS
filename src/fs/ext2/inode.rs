//! Чтение карты блоков inode. Транзакции используют тот же путь `runs::block_path`.

use super::runs::block_path;
use super::structs::{read_u32, Ext2Inode, BS};
use super::Ext2Fs;
use crate::fs::FsError;

/// Блок ext2 для смещения `off`. Дыра на любом уровне и смещение за
/// пределами тройной косвенной адресации дают `None` без лишнего I/O.
pub fn block_for_offset(fs: &Ext2Fs, inode: &Ext2Inode, off: u64) -> Result<Option<u32>, FsError> {
    let Some(path) = block_path::<BS>(off / BS as u64) else {
        return Ok(None);
    };
    let mut block = inode.i_block[path.root];
    for &slot in path.slots() {
        if block == 0 {
            return Ok(None);
        }
        let buf = fs.read_fs_block(block as u64)?;
        block = read_u32(&buf, slot * 4);
    }
    Ok((block != 0).then_some(block))
}
