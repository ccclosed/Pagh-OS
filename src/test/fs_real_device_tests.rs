use crate::drivers;
use crate::fs::ext2::Ext2Fs;
use alloc::vec;

/// Property 18 over the real device.
pub fn p18_fs_op_round_trip_real_device() {
    let blk = match drivers::get_block("virtio-blk0") {
        Some(b) => b,
        None => {
            assert_kernel!(true, "P18(real): no disk attached, skipped");
            return;
        }
    };
    let root = match Ext2Fs::mount(blk) {
        Ok(r) => r,
        Err(_) => {
            assert_kernel!(true, "P18(real): no ext2 filesystem, skipped");
            return;
        }
    };

    let name = "p18tmp.bin";
    // Clean any leftover from a prior interrupted run.
    let _ = root.remove(name);

    let content: &[u8] = b"property-18-real-device-roundtrip";
    let file = match root.create_file(name) {
        Ok(f) => f,
        Err(e) => {
            assert_kernel!(false, "P18(real): create_file failed");
            let _ = e;
            return;
        }
    };
    let n = file.write(0, content).unwrap_or(0);
    assert_eq_kernel!(n, content.len(), "P18(real): write returns full byte count");

    let mut buf = vec![0u8; content.len()];
    let r = file.read(0, &mut buf).unwrap_or(0);
    assert_eq_kernel!(r, content.len(), "P18(real): read returns full byte count");
    assert_kernel!(
        buf == content,
        "P18(real): file read-back equals written content"
    );

    // Remove to restore the filesystem to its prior state.
    let removed = root.remove(name).is_ok();
    assert_kernel!(removed, "P18(real): temp file removed");
    assert_kernel!(
        root.lookup(name).is_err(),
        "P18(real): removed file is gone"
    );
}
