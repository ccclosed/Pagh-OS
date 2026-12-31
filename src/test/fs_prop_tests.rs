use super::mock_block::{MockBlockDevice, Op};
use crate::fs::ext2::alloc as ext2alloc;
use crate::fs::ext2::dir as ext2dir;
use crate::fs::ext2::structs::{self, BS, SECTORS_PER_BLOCK};
use crate::fs::ext2::Ext2Fs;
use crate::fs::journal::{Journal, JournalArea};
use crate::fs::FsError;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

struct XorShift64 {
    state: u64,
}
impl XorShift64 {
    fn new(seed: u64) -> Self {
        XorShift64 {
            state: if seed == 0 { 0x9E3779B97F4A7C15 } else { seed },
        }
    }
    fn next(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }
}

/// A 4096-byte block deterministically filled from `seed`.
fn filled(seed: u32) -> Vec<u8> {
    let mut v = vec![0u8; BS];
    let mut s = seed.wrapping_mul(2654435761).wrapping_add(1);
    for b in v.iter_mut() {
        s = s.wrapping_mul(1103515245).wrapping_add(12345);
        *b = (s >> 16) as u8;
    }
    v
}

/// CRC32 known-answer correctness (Task 4.2).
pub fn crc32_known_answer() {
    assert_eq_kernel!(
        structs::crc32(b"123456789"),
        0xCBF4_3926,
        "crc32 KAT 123456789"
    );
    assert_eq_kernel!(structs::crc32(b""), 0x0000_0000, "crc32 of empty input");
}

/// Build a fresh mock + empty journal. `fs_blocks` is the ext2 region size
/// (journal targets must be < fs_blocks); `log_blocks` is the log size.
fn make_journal(fs_blocks: u64, log_blocks: u64) -> (Arc<MockBlockDevice>, JournalArea) {
    let total = (fs_blocks + 1 + log_blocks) as usize;
    let dev = MockBlockDevice::with_fs_blocks(total);
    let area = JournalArea {
        super_block: fs_blocks,
        log_blocks,
        fs_blocks,
    };
    Journal::format(&*dev, area).expect("journal format");
    (dev, area)
}

/// Pick `k` distinct block numbers in `[lo, hi)` using `rng`. Used to
/// randomize the journal target set across iterations. `hi - lo` must be
fn distinct_targets(rng: &mut XorShift64, k: usize, lo: u64, hi: u64) -> Vec<u64> {
    let mut out: Vec<u64> = Vec::new();
    let span = hi - lo;
    let mut guard = 0u32;
    while out.len() < k && guard < 10_000 {
        let t = lo + (rng.next() % span);
        if !out.contains(&t) {
            out.push(t);
        }
        guard += 1;
    }
    out
}

/// Property 10: a committed transaction is fully replayed to the post-state,
/// 2*count+3]`, through checkpoint + super write). Recovery must reach the
pub fn p10_replay_committed_post_state() {
    let fs_blocks = 16u64;
    let log_blocks = 32u64;
    let mut rng = XorShift64::new(0x10_0000_0000_0010);

    for _iter in 0..128 {
        let k = ((rng.next() as usize) % 4) + 1; // 1..=4 targets
        let targets = distinct_targets(&mut rng, k, 2, fs_blocks);
        let count = targets.len() as u32;

        let (dev, area) = make_journal(fs_blocks, log_blocks);

        // Random pre/post state for each target block (distinct seeds so the
        let pre: Vec<Vec<u8>> = targets.iter().map(|_| filled(rng.next() as u32)).collect();
        let post: Vec<Vec<u8>> = targets
            .iter()
            .map(|_| filled(rng.next() as u32 ^ 0xA5A5_5A5A))
            .collect();
        for (i, &t) in targets.iter().enumerate() {
            dev.poke_block(t, &pre[i]);
        }

        let mut j = Journal::open(dev.clone(), area).expect("open");
        let mut txn = j.begin();
        for (i, &t) in targets.iter().enumerate() {
            j.log_block(&mut txn, t, &post[i]);
        }

        // Random crash point in the "commit record has landed" window.
        let lo = count + 2;
        let hi = 2 * count + 3;
        let crash_point = lo + (rng.next() as u32 % (hi - lo + 1));
        dev.set_crash_after(crash_point);
        let _ = j.commit(txn); // may be truncated mid-checkpoint

        // "Reboot": writes re-enabled, recover from the on-disk log.
        dev.clear_crash();
        let mut j2 = Journal::open(dev.clone(), area).expect("reopen");
        j2.recover().expect("recover");

        for (i, &t) in targets.iter().enumerate() {
            assert_kernel!(
                dev.peek_block(t) == post[i],
                "P10: committed txn replays to post-state for every target"
            );
        }
    }
}

/// Property 11: a transaction whose commit record never landed leaves every
/// never the commit record). Recovery must leave every target at pre-state.
pub fn p11_uncommitted_leaves_pre_state() {
    let fs_blocks = 16u64;
    let log_blocks = 32u64;
    let mut rng = XorShift64::new(0x11_0000_0000_0011);

    for _iter in 0..128 {
        let k = ((rng.next() as usize) % 4) + 1; // 1..=4 targets
        let targets = distinct_targets(&mut rng, k, 2, fs_blocks);
        let count = targets.len() as u32;

        let (dev, area) = make_journal(fs_blocks, log_blocks);

        let pre: Vec<Vec<u8>> = targets.iter().map(|_| filled(rng.next() as u32)).collect();
        let post: Vec<Vec<u8>> = targets
            .iter()
            .map(|_| filled(rng.next() as u32 ^ 0x5A5A_A5A5))
            .collect();
        for (i, &t) in targets.iter().enumerate() {
            dev.poke_block(t, &pre[i]);
        }

        let mut j = Journal::open(dev.clone(), area).expect("open");
        let mut txn = j.begin();
        for (i, &t) in targets.iter().enumerate() {
            j.log_block(&mut txn, t, &post[i]);
        }

        // Random crash point strictly before the commit record (0..=count+1).
        let crash_point = rng.next() as u32 % (count + 2);
        dev.set_crash_after(crash_point);
        let _ = j.commit(txn);

        dev.clear_crash();
        let mut j2 = Journal::open(dev.clone(), area).expect("reopen");
        j2.recover().expect("recover");

        for (i, &t) in targets.iter().enumerate() {
            assert_kernel!(
                dev.peek_block(t) == pre[i],
                "P11: uncommitted txn leaves every target at the pre-state"
            );
        }
    }
}

/// Property 12: running recover twice yields the same state as once.
pub fn p12_replay_idempotence() {
    let fs_blocks = 16u64;
    let log_blocks = 32u64;
    let mut rng = XorShift64::new(0x12_0000_0000_0012);

    for _iter in 0..128 {
        let k = ((rng.next() as usize) % 4) + 1; // 1..=4 targets
        let targets = distinct_targets(&mut rng, k, 2, fs_blocks);
        let count = targets.len() as u32;

        let (dev, area) = make_journal(fs_blocks, log_blocks);
        let pre: Vec<Vec<u8>> = targets.iter().map(|_| filled(rng.next() as u32)).collect();
        let post: Vec<Vec<u8>> = targets
            .iter()
            .map(|_| filled(rng.next() as u32 ^ 0x33CC_CC33))
            .collect();
        for (i, &t) in targets.iter().enumerate() {
            dev.poke_block(t, &pre[i]);
        }

        // Commit, crashing right after the commit record (no checkpoint), so
        let mut j = Journal::open(dev.clone(), area).expect("open");
        let mut txn = j.begin();
        for (i, &t) in targets.iter().enumerate() {
            j.log_block(&mut txn, t, &post[i]);
        }
        dev.set_crash_after(count + 2);
        let _ = j.commit(txn);
        dev.clear_crash();

        // First recover.
        let mut j2 = Journal::open(dev.clone(), area).expect("reopen1");
        j2.recover().expect("recover1");
        let after_once: Vec<Vec<u8>> = targets.iter().map(|&t| dev.peek_block(t)).collect();

        // Second recover.
        let mut j3 = Journal::open(dev.clone(), area).expect("reopen2");
        j3.recover().expect("recover2");
        let after_twice: Vec<Vec<u8>> = targets.iter().map(|&t| dev.peek_block(t)).collect();

        for i in 0..targets.len() {
            assert_kernel!(
                after_once[i] == post[i],
                "P12: first recover reaches post-state"
            );
            assert_kernel!(
                after_once[i] == after_twice[i],
                "P12: recover twice == recover once (idempotent)"
            );
        }
    }
}

/// Property 13: corrupting a committed txn (data or commit record) makes
/// data block, or the commit record's seq) is injected. Recovery must NOT
pub fn p13_corruption_detected() {
    let fs_blocks = 16u64;
    let log_blocks = 32u64;
    let log_start = fs_blocks + 1; // first log block
    let mut rng = XorShift64::new(0x13_0000_0000_0013);

    for _iter in 0..128 {
        let k = ((rng.next() as usize) % 4) + 1; // 1..=4 targets
        let targets = distinct_targets(&mut rng, k, 2, fs_blocks);
        let count = targets.len() as u64;
        let flavour = (rng.next() % 2) as u32;

        let (dev, area) = make_journal(fs_blocks, log_blocks);
        let pre: Vec<Vec<u8>> = targets.iter().map(|_| filled(rng.next() as u32)).collect();
        let post: Vec<Vec<u8>> = targets
            .iter()
            .map(|_| filled(rng.next() as u32 ^ 0x0F0F_F0F0))
            .collect();
        for (i, &t) in targets.iter().enumerate() {
            dev.poke_block(t, &pre[i]);
        }

        let mut j = Journal::open(dev.clone(), area).expect("open");
        let mut txn = j.begin();
        for (i, &t) in targets.iter().enumerate() {
            j.log_block(&mut txn, t, &post[i]);
        }
        // Land the commit record but NOT the checkpoint (count+2 writes).
        dev.set_crash_after(count as u32 + 2);
        let _ = j.commit(txn);
        dev.clear_crash();

        if flavour == 0 {
            // Corrupt a randomly chosen logged data block (positions 1..=count).
            let pos = 1 + (rng.next() % count);
            let data_fs_block = log_start + pos;
            let mut blk = dev.peek_block(data_fs_block);
            blk[0] ^= 0xFF;
            dev.poke_block(data_fs_block, &blk);
        } else {
            // Corrupt the commit record's seq (commit at log position
            let commit_fs_block = log_start + 1 + count;
            dev.poke_byte(commit_fs_block, 8, 0xAA);
            dev.poke_byte(commit_fs_block, 9, 0x55);
        }

        let mut j2 = Journal::open(dev.clone(), area).expect("reopen");
        j2.recover().expect("recover");

        for (i, &t) in targets.iter().enumerate() {
            assert_kernel!(
                dev.peek_block(t) == pre[i],
                "P13: corrupt committed txn is not applied (pre-state preserved)"
            );
        }
    }
}

/// Number of FS blocks a freshly formatted image + journal needs (matches
const FMT_TOTAL_BLOCKS: usize = 256 + 1 + 64;

fn fresh_formatted() -> Arc<MockBlockDevice> {
    let dev = MockBlockDevice::with_fs_blocks(FMT_TOTAL_BLOCKS + 8);
    Ext2Fs::format(dev.clone()).expect("format");
    dev
}

/// Property 18: filesystem operation round-trip (write/read, mkdir/readdir,
pub fn p18_fs_op_round_trip() {
    let dev = fresh_formatted();
    let fs = Ext2Fs::mount_fs(dev.clone()).expect("mount");
    let root_ino = 2u32;

    // write -> read back (small, single direct block).
    let content = b"hi there from the pagh ext2 + WAL journal layer";
    let ino = fs
        .create(root_ino, "hello.txt", false)
        .expect("create file");
    let n = fs.write_file(ino, 0, content).expect("write");
    assert_eq_kernel!(n, content.len(), "P18: write returns full byte count");
    let mut buf = vec![0u8; content.len()];
    let r = fs.read_file(ino, 0, &mut buf).expect("read");
    assert_eq_kernel!(r, content.len(), "P18: read returns full byte count");
    assert_kernel!(buf == content, "P18: file read-back equals written content");

    // Multi-block write (exercise several direct blocks).
    let big: Vec<u8> = (0..5000).map(|i| (i * 7 + 3) as u8).collect();
    let bino = fs.create(root_ino, "big.bin", false).expect("create big");
    fs.write_file(bino, 0, &big).expect("write big");
    let mut rb = vec![0u8; big.len()];
    fs.read_file(bino, 0, &mut rb).expect("read big");
    assert_kernel!(rb == big, "P18: multi-block file round-trips");

    // Round-trip through the VFS node API too.
    let root = fs.root_node();
    let node = root.lookup("hello.txt").expect("vfs lookup");
    // MAP_SHARED: независимые lookup одного inode возвращают один кадр.
    // Запись через отображение видна read, запись VFS видна отображению.
    if let (Ok(left), Ok(right)) = (
        node.pin_file_page(0),
        root.lookup("hello.txt").and_then(|n| n.pin_file_page(0)),
    ) {
        assert_eq_kernel!(left.0, right.0, "P18: shared ext2 aliases");
        let p = crate::memory::vmm::phys_to_virt(left.0) as *mut u8;
        // SAFETY: обе ссылки держат выделенный кадр, тест владеет mock-ФС.
        unsafe {
            core::ptr::write_volatile(p, b'H');
        }
        let mut first = [0u8];
        assert_kernel!(
            node.read(0, &mut first) == Ok(1) && first[0] == b'H',
            "P18: shared to read"
        );
        assert_kernel!(node.sync_file().is_ok(), "P18: shared writeback");
        let mut stored = [0u8];
        assert_kernel!(
            Ext2Fs::mount_fs(dev.clone()).and_then(|m| m.read_file(ino, 0, &mut stored)) == Ok(1)
                && stored == [b'H'],
            "P18: shared remount"
        );
        assert_kernel!(
            node.write(0, &content[..1]) == Ok(1),
            "P18: write to shared"
        );
        // SAFETY: ссылка right ещё жива, чтение из начала кадра.
        assert_eq_kernel!(
            unsafe { core::ptr::read_volatile(p) },
            content[0],
            "P18: write to shared visible"
        );
    } else {
        assert_kernel!(false, "P18: cannot pin shared file");
    }
    assert_kernel!(node.sync_file().is_ok(), "P18: unpinned writeback");

    // Cargo создаёт target под временным именем вместе с CACHEDIR.TAG.
    let links = root.nlink();
    if let Ok(dir) = root.create_dir("target.tmp") {
        assert_kernel!(
            dir.create_file("CACHEDIR.TAG").is_ok()
                && root.rename_new("target.tmp", "hello.txt").is_err()
                && root.rename_new("target.tmp", "target").is_ok()
                && root.lookup("target.tmp").is_err()
                && root.lookup("target").is_ok_and(|d| {
                    d.is_directory()
                        && d.fs_ino() == dir.fs_ino()
                        && d.lookup("CACHEDIR.TAG").is_ok()
                        && d.lookup("..").is_ok_and(|p| p.fs_ino() == root.fs_ino())
                })
                && root.nlink() == links + 1,
            "P18: Cargo directory rename preserves children and parent"
        );
        assert_kernel!(
            dir.remove("CACHEDIR.TAG").is_ok()
                && root.remove("target").is_ok()
                && root.nlink() == links,
            "P18: remove renamed directory"
        );
    } else {
        assert_kernel!(false, "P18: create temporary directory");
    }

    // rust-lld: вывод через MAP_SHARED, затем публикация временного ELF.
    // Проверяем переход между транзакциями, неполную страницу и метаданные.
    if let Ok(tmp) = root.create_file("ld.tmp") {
        let len = 64 * BS + 13;
        assert_kernel!(
            tmp.write(0, &vec![0; len]) == Ok(len)
                && tmp.set_owner(123, 456).is_ok()
                && tmp.set_mode(0o751).is_ok(),
            "P18: prepare linker output"
        );
        for i in 0..=64 {
            if let Ok(page) = tmp.pin_file_page(i) {
                // SAFETY: page удерживает кадр mock-ФС, пишем первый байт.
                unsafe {
                    (crate::memory::vmm::phys_to_virt(page.0) as *mut u8).write(i as u8 + 1);
                }
            } else {
                assert_kernel!(false, "P18: pin linker output");
            }
        }
        assert_kernel!(
            tmp.sync_file().is_ok()
                && root.rename_new("ld.tmp", "hello.txt").is_err()
                && root.rename_new("ld.tmp", "program").is_ok()
                && root.lookup("ld.tmp").is_err(),
            "P18: publish without replacing another name"
        );
        let loaded = Ext2Fs::mount_fs(dev.clone())
            .ok()
            .and_then(|fs| fs.root_node().lookup("program").ok());
        assert_kernel!(
            loaded.is_some_and(|file| {
                let mut bytes = vec![0; len];
                file.fs_ino() == tmp.fs_ino()
                    && file.owner() == (123, 456)
                    && file.mode() & 0o777 == 0o751
                    && file.size() == len as u64
                    && file.read(0, &mut bytes) == Ok(len)
                    && (0..=64).all(|i| bytes[i * BS] == i as u8 + 1)
            }),
            "P18: remounted ELF retains inode, mode and all shared pages"
        );
        assert_kernel!(root.remove("program").is_ok(), "P18: remove executable");
    } else {
        assert_kernel!(false, "P18: create linker output");
    }

    if let Some(key) = root.watch_key() {
        let queue = crate::vfs::notify::Instance::new();
        assert_kernel!(
            queue.add(key, root.clone(), 0x302).is_ok(),
            "P18: add directory watch"
        );
        if let Ok(file) = root.create_file("notify") {
            let _ = file.write(0, b"x");
            let _ = root.remove("notify");
            assert_kernel!(
                queue.take(16).is_some_and(|v| v.is_empty()) && queue.ready(),
                "P18: short read keeps event"
            );
            let events = queue.take(256).unwrap_or_default();
            assert_kernel!(
                events.len() == 96
                    && events[4] == 0
                    && events[5] == 1
                    && events[36] == 2
                    && events[69] == 2
                    && &events[16..23] == b"notify\0"
                    && !queue.ready(),
                "P18: inotify create/modify/delete"
            );
        } else {
            assert_kernel!(false, "P18: create watched file");
        }
    } else {
        assert_kernel!(false, "P18: missing directory watch identity");
    }
    let mut vbuf = vec![0u8; content.len()];
    let vn = node.read(0, &mut vbuf).expect("vfs read");
    assert_kernel!(
        vn == content.len() && vbuf == content,
        "P18: VFS read round-trips"
    );

    // nano save primitive: truncate frees old content, then a shorter rewrite
    node.truncate(0).expect("vfs truncate");
    assert_eq_kernel!(node.size(), 0, "P18: truncate resets size");
    let mut empty_probe = [0u8; 8];
    assert_eq_kernel!(
        node.read(0, &mut empty_probe).expect("read truncated"),
        0,
        "P18: truncated file reads EOF"
    );
    node.write(0, b"nano").expect("rewrite after truncate");
    assert_eq_kernel!(node.size(), 4, "P18: shorter rewrite has exact size");

    // mkdir -> readdir lists it.
    fs.create(root_ino, "subdir", true).expect("mkdir");
    let entries = root.readdir().expect("readdir");
    let mut has_sub = false;
    let mut has_hello = false;
    for e in &entries {
        if e.name() == "subdir" {
            has_sub = true;
            assert_kernel!(e.is_directory(), "P18: mkdir entry is a directory");
        }
        if e.name() == "hello.txt" {
            has_hello = true;
        }
    }
    assert_kernel!(has_sub, "P18: readdir lists the new directory");
    assert_kernel!(has_hello, "P18: readdir lists the written file");

    // rm -> lookup NotFound.
    fs.unlink(root_ino, "hello.txt").expect("unlink");
    match fs.lookup_entry(root_ino, "hello.txt") {
        Err(FsError::NotFound) => {}
        _ => assert_kernel!(false, "P18: removed file lookup returns NotFound"),
    }
    // And via VFS lookup.
    assert_kernel!(
        root.lookup("hello.txt").is_err(),
        "P18: removed file is gone from the VFS view"
    );

    // Randomized round-trip: ≥100 iterations of create/write/read/unlink
    let mut rng = XorShift64::new(0x18_5EED_0000_0018);
    for iter in 0..128u64 {
        let name = alloc::format!("rt{:x}.bin", iter.wrapping_mul(2654435761));
        let size = ((rng.next() as usize) % 6000) + 1; // 1..=6000 bytes
        let mut content = vec![0u8; size];
        let mut s = rng.next();
        for b in content.iter_mut() {
            s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *b = (s >> 33) as u8;
        }
        let rino = fs.create(root_ino, &name, false).expect("create rt");
        let wn = fs.write_file(rino, 0, &content).expect("write rt");
        assert_eq_kernel!(
            wn,
            content.len(),
            "P18: randomized write returns full byte count"
        );
        let mut rbuf = vec![0u8; content.len()];
        let rn = fs.read_file(rino, 0, &mut rbuf).expect("read rt");
        assert_eq_kernel!(
            rn,
            content.len(),
            "P18: randomized read returns full byte count"
        );
        assert_kernel!(rbuf == content, "P18: randomized file round-trips");
        fs.unlink(root_ino, &name).expect("unlink rt");
    }

    // Remount: the journaled state persists across a fresh mount.
    let fs2 = Ext2Fs::mount_fs(dev.clone()).expect("remount");
    let mut rb2 = vec![0u8; big.len()];
    let bino2 = fs2
        .lookup_entry(root_ino, "big.bin")
        .expect("lookup big after remount");
    fs2.read_file(bino2, 0, &mut rb2)
        .expect("read big after remount");
    assert_kernel!(
        rb2 == big,
        "P18: data survives a remount (journal checkpointed)"
    );
}

/// `lookup_entry` that records a failed check instead of panicking.
/// The kernel is built with `panic = "abort"`: an `.expect()` on a lookup a
fn lookup_checked(fs: &Ext2Fs, dir: u32, name: &str) -> Option<u32> {
    match fs.lookup_entry(dir, name) {
        Ok(ino) => Some(ino),
        Err(_) => {
            crate::test::record_failure();
            crate::kprintln!("FAIL: {}:{}: lookup '{}' not found", file!(), line!(), name);
            None
        }
    }
}

/// Run an operation the test expects to succeed, recording a failed check
/// instead of panicking. The kernel uses `panic = "abort"`, so a regression
/// must show up as `FAIL: ...` plus a non-zero summary, never as a machine
fn check_ok<T>(r: Result<T, FsError>, what: &str) -> Option<T> {
    match r {
        Ok(v) => Some(v),
        Err(e) => {
            crate::test::record_failure();
            crate::kprintln!("FAIL: {}: {} → {:?}", file!(), what, e);
            None
        }
    }
}

/// `vfs::lookup_path_walk` without panicking (see `check_ok`): a walk error is
fn walk_ok(path: &str, follow: bool) -> Option<Arc<dyn crate::vfs::VfsNode>> {
    match crate::vfs::lookup_path_walk(path, follow) {
        Ok(n) => Some(n),
        Err(e) => {
            crate::test::record_failure();
            crate::kprintln!("FAIL: {}: walk {} → {:?}", file!(), path, e);
            None
        }
    }
}

/// Inverse of [`walk_ok`]: expects the walk to fail and returns why.
fn walk_err(path: &str, follow: bool) -> Option<crate::vfs::link_walk::WalkError> {
    match crate::vfs::lookup_path_walk(path, follow) {
        Ok(_) => {
            crate::test::record_failure();
            crate::kprintln!("FAIL: {}: walk {} unexpectedly resolved", file!(), path);
            None
        }
        Err(e) => Some(e),
    }
}

/// Link resolution over the **mounted** ext2 tree (issue #18, contract
pub fn ext2_link_walk_resolution() {
    let mnt = match crate::vfs::lookup_path("/mnt") {
        Ok(n) => n,
        Err(_) => {
            crate::test::record_failure();
            crate::kprintln!("FAIL: {}: /mnt is not mounted", file!());
            return;
        }
    };
    // Scratch names must survive a *persistent* disk: `tools/e2e.py` copies
    let purge = |name: &str| {
        if let Ok(node) = mnt.lookup(name) {
            if node.is_directory() {
                if let Ok(children) = node.readdir() {
                    for child in children {
                        let cname = alloc::string::String::from(child.name());
                        if cname == "." || cname == ".." {
                            continue;
                        }
                        let _ = node.remove(&cname);
                    }
                }
            }
        }
        let _ = mnt.remove(name);
    };
    for name in [
        "lxwalk_rel",
        "lxwalk_abs",
        "lxwalk_mid",
        "lxwalk_dirlink",
        "lxwalk_dang",
        "lxwalk_loop_a",
        "lxwalk_loop_b",
        "lxwalk_dir",
        "lxwalk_target",
    ] {
        purge(name);
    }

    let mk = |name: &str, target: &[u8]| -> bool {
        let _ = mnt.remove(name);
        mnt.create_symlink(name, target).is_ok()
    };
    let mkdir = |name: &str| -> Option<Arc<dyn crate::vfs::VfsNode>> {
        let _ = mnt.remove(name);
        mnt.create_dir(name).ok()
    };
    let mkfile = |name: &str, data: &[u8]| -> Option<Arc<dyn crate::vfs::VfsNode>> {
        let _ = mnt.remove(name);
        let n = mnt.create_file(name).ok()?;
        let _ = n.write(0, data);
        Some(n)
    };

    // Filesystem under test on the real mount.
    let payload = b"walk-payload";
    let target = match mkfile("lxwalk_target", payload) {
        Some(n) => n,
        None => {
            crate::test::record_failure();
            crate::kprintln!("FAIL: {}: cannot create the target file", file!());
            return;
        }
    };
    let dir = match mkdir("lxwalk_dir") {
        Some(d) => d,
        None => {
            crate::test::record_failure();
            crate::kprintln!("FAIL: {}: cannot create the scratch directory", file!());
            return;
        }
    };
    // A file *inside* the scratch directory (a name containing '/' is
    let inner_ok = match dir.create_file("inner") {
        Ok(f) => f.write(0, b"inner").is_ok(),
        Err(_) => false,
    };
    assert_kernel!(inner_ok, "links: the scratch directory holds a file");
    assert_kernel!(
        dir.create_file("bad/name").is_err(),
        "links: a name containing '/' is refused (unreachable entry)"
    );

    let ok = mk("lxwalk_rel", b"lxwalk_target")
        && mk("lxwalk_abs", b"/mnt/lxwalk_target")
        && mk("lxwalk_mid", b"lxwalk_dir")
        && mk("lxwalk_dirlink", b"/mnt/lxwalk_dir")
        && mk("lxwalk_dang", b"/mnt/lxwalk_absent")
        && mk("lxwalk_loop_a", b"/mnt/lxwalk_loop_b")
        && mk("lxwalk_loop_b", b"/mnt/lxwalk_loop_a");
    assert_kernel!(ok, "links: all scratch links were created");
    let _ = dir;

    // ── stat/open follow, lstat/readlink do not ───────────────────────
    if let Some(node) = walk_ok("/mnt/lxwalk_rel", true) {
        assert_kernel!(
            node.fs_ino() == target.fs_ino(),
            "links: a relative link resolves to its target's inode"
        );
        assert_eq_kernel!(
            node.size() as usize,
            payload.len(),
            "links: the followed node reports the target's size"
        );
    }
    if let Some(node) = walk_ok("/mnt/lxwalk_rel", false) {
        assert_kernel!(
            node.is_symlink(),
            "links: the unfollowed walk stops at the link itself"
        );
        assert_eq_kernel!(
            node.size() as usize,
            "lxwalk_target".len(),
            "links: lstat reports the target *length* as the size"
        );
        assert_eq_kernel!(
            node.read_link().as_deref(),
            Some("lxwalk_target"),
            "links: readlink returns the stored target verbatim"
        );
    }
    if let Some(node) = walk_ok("/mnt/lxwalk_abs", true) {
        assert_kernel!(
            node.fs_ino() == target.fs_ino(),
            "links: an absolute target resolves to its target's inode"
        );
    }

    // ── intermediate link (the `lib64 -> usr/lib64` case) ────────────
    if let Some(node) = walk_ok("/mnt/lxwalk_mid/inner", true) {
        assert_kernel!(
            node.size() == 5 && node.read_link().is_none(),
            "links: a path through a linked directory reaches the file"
        );
    }

    // ── `..` after a jump belongs to the target ──────────────────────
    if let Some(node) = walk_ok("/mnt/lxwalk_dirlink/../lxwalk_rel", true) {
        assert_kernel!(
            node.fs_ino() == target.fs_ino(),
            "links: '..' after a link jump is applied to the target's directory"
        );
    }
    // A link to a *file* with components after it is ENOTDIR (not a silent
    assert_eq_kernel!(
        walk_err("/mnt/lxwalk_abs/..", true),
        Some(crate::vfs::link_walk::WalkError::NotDir),
        "links: a component below a file link is NotDir (ENOTDIR)"
    );

    // ── dangling link ────────────────────────────────────────────────
    if let Some(link) = walk_ok("/mnt/lxwalk_dang", false) {
        assert_kernel!(link.is_symlink(), "links: lstat sees a dangling link");
    }
    assert_eq_kernel!(
        walk_err("/mnt/lxwalk_dang", true),
        Some(crate::vfs::link_walk::WalkError::NotFound),
        "links: following a dangling link is NotFound (ENOENT)"
    );

    // ── cycle: budget, not a hang ────────────────────────────────────
    assert_eq_kernel!(
        walk_err("/mnt/lxwalk_loop_a", true),
        Some(crate::vfs::link_walk::WalkError::TooManyLinks),
        "links: a link cycle spends the SYMLOOP_MAX budget (ELOOP)"
    );
    if let Some(link) = walk_ok("/mnt/lxwalk_loop_a", false) {
        assert_kernel!(
            link.is_symlink(),
            "links: lstat of a cyclic link still describes the link"
        );
    }

    // ── cleanup: leave the mounted tree as it was ────────────────────
    for name in [
        "lxwalk_rel",
        "lxwalk_abs",
        "lxwalk_mid",
        "lxwalk_dirlink",
        "lxwalk_dang",
        "lxwalk_loop_a",
        "lxwalk_loop_b",
        "lxwalk_dir",
        "lxwalk_target",
    ] {
        let _ = mnt.remove(name);
    }
    assert_kernel!(
        crate::vfs::lookup_path("/mnt/lxwalk_target").is_err(),
        "links: the scratch tree was removed"
    );
    mnt.sync();
}

/// Переходы direct → single → double на разреженном файле. При усечении
/// блок указателей возвращается только после удаления последнего потомка.
pub fn ext2_sparse_indirect_truncate() {
    let Some(fs) = check_ok(Ext2Fs::mount_fs(fresh_formatted()), "mount sparse test") else {
        return;
    };
    let Some(ino) = check_ok(fs.create(2, "sparse", false), "create sparse file") else {
        return;
    };
    let free = fs.superblock().s_free_blocks_count;
    let bs = BS as u64;
    let double = 12 + bs / 4;
    let positions = [11, 12, double - 1, double, double + 1];
    for (i, lbn) in positions.into_iter().enumerate() {
        assert_eq_kernel!(
            check_ok(fs.write_file(ino, lbn * bs, &[i as u8 + 1]), "sparse write"),
            Some(1),
            "sparse: write one byte"
        );
    }
    for (i, lbn) in positions.into_iter().enumerate() {
        let mut byte = [0];
        assert_eq_kernel!(
            check_ok(fs.read_file(ino, lbn * bs, &mut byte), "sparse read"),
            Some(1),
            "sparse: read one byte"
        );
        assert_eq_kernel!(byte[0], i as u8 + 1, "sparse: correct leaf");
    }
    // Пять блоков данных и три блока указателей. Удаление одного из двух
    // соседних листьев двойной адресации сохраняет оба уровня указателей.
    for (size, used) in [
        ((double + 1) * bs + 1, 8),
        ((double + 1) * bs, 7),
        (double * bs, 4),
        (12 * bs, 1),
        (0, 0),
    ] {
        if check_ok(fs.truncate_file(ino, size), "sparse truncate").is_none() {
            return;
        }
        let Some(inode) = check_ok(fs.read_inode(ino), "read truncated inode") else {
            return;
        };
        assert_eq_kernel!(
            inode.i_blocks,
            used * (BS / 512) as u32,
            "sparse: sector count"
        );
        assert_eq_kernel!(
            fs.superblock().s_free_blocks_count + used,
            free,
            "sparse: block balance"
        );
    }
}

pub fn ext2_sequential_read_limits() {
    use crate::drivers::{partition::PartitionSlice, BlockDevice};

    struct LargeReads(Arc<MockBlockDevice>);
    impl BlockDevice for LargeReads {
        fn name(&self) -> &str {
            self.0.name()
        }
        fn read_block(&self, block: u64, buf: &mut [u8]) -> Result<usize, ()> {
            self.0.read_block(block, buf)
        }
        fn write_block(&self, block: u64, buf: &[u8]) -> Result<usize, ()> {
            self.0.write_block(block, buf)
        }
        fn sector_count(&self) -> u64 {
            self.0.sector_count()
        }
        fn sequential_read_len(&self, buf: &[u8]) -> usize {
            buf.len().min(256 * BS)
        }
    }

    let dev = MockBlockDevice::with_fs_blocks(1024);
    let Some(()) = check_ok(Ext2Fs::format(dev.clone()), "format read test") else {
        return;
    };
    let Some(fs) = check_ok(Ext2Fs::mount_fs(dev.clone()), "mount read test") else {
        return;
    };
    let Ok(node) = fs.root_node().create_file("runs") else {
        assert_kernel!(false, "create file for sequential reads");
        return;
    };
    // Start at the single-indirect leaf. Another file occupies a block between
    // two consecutive logical blocks of `runs`; a later logical block is a hole.
    let start = 12 * BS;
    let mut expected = vec![0x42; 258 * BS];
    let other = fs.root_node().create_file("other");
    assert_kernel!(
        node.write(start as u64, &expected) == Ok(expected.len())
            && other.is_ok_and(|file| file.write(0, &[0x99; BS]) == Ok(BS))
            && node.write((start + expected.len()) as u64, &[0x53; BS]) == Ok(BS)
            && node.write((start + expected.len() + 2 * BS) as u64, &[0x64; 17]) == Ok(17),
        "prepare contiguous run, disk discontinuity, hole and partial EOF"
    );
    expected.extend_from_slice(&[0x53; BS]);
    expected.extend_from_slice(&[0; BS]);
    expected.extend_from_slice(&[0x64; 17]);
    let mut buf = vec![0x77; expected.len() + 37];
    dev.take_largest_read();
    assert_eq_kernel!(
        node.read(start as u64, &mut buf),
        Ok(expected.len()),
        "read to EOF"
    );
    assert_eq_kernel!(dev.take_largest_read(), 32 * BS, "default read limit");

    let part = Arc::new(PartitionSlice::new(
        "read-test".into(),
        Arc::new(LargeReads(dev.clone())),
        0,
        dev.sector_count(),
        "linux".into(),
    ));
    let Some(fs) = check_ok(Ext2Fs::mount_fs(part), "mount device allowing 1 MiB reads") else {
        return;
    };
    let Ok(node) = fs.root_node().lookup("runs") else {
        assert_kernel!(false, "open file for sequential reads");
        return;
    };
    buf.fill(0x77);
    dev.take_largest_read();
    assert_eq_kernel!(
        node.read(start as u64, &mut buf),
        Ok(expected.len()),
        "large reads to EOF"
    );
    assert_eq_kernel!(
        dev.take_largest_read(),
        256 * BS,
        "partition forwards 1 MiB read limit"
    );
    assert_kernel!(
        buf[..expected.len()] == expected[..] && buf[expected.len()..] == [0x77; 37],
        "large reads preserve contents and leave bytes past EOF untouched"
    );

    let shared = 130 * BS;
    let Ok(page) = node.pin_file_page(((start + shared) / BS) as u64) else {
        assert_kernel!(false, "pin shared page inside long run");
        return;
    };
    // SAFETY: the page is pinned and belongs to this private mock filesystem.
    unsafe { (crate::memory::vmm::phys_to_virt(page.0) as *mut u8).write(0x88) };
    expected[shared] = 0x88;
    let end = expected.len() - 5;
    buf.fill(0x77);
    dev.take_largest_read();
    assert_eq_kernel!(
        node.read((start + 3) as u64, &mut buf[3..end]),
        Ok(end - 3),
        "unaligned read inside request"
    );
    assert_eq_kernel!(
        dev.take_largest_read(),
        129 * BS,
        "disk run stops before cached page"
    );
    assert_kernel!(
        buf[3..end] == expected[3..end],
        "read uses the current shared page"
    );
    assert_kernel!(
        buf[..3] == [0x77; 3] && buf[end..].iter().all(|&b| b == 0x77),
        "read stays inside the requested slice"
    );
}

/// Замена содержимого короткой строкой должна убрать старый хвост файла.
pub fn ext2_replace_contents_truncates() {
    let mnt = match crate::vfs::lookup_path("/mnt") {
        Ok(n) => n,
        Err(_) => {
            crate::test::record_failure();
            crate::kprintln!("FAIL: {}: /mnt is not mounted", file!());
            return;
        }
    };
    let name = "selftest_replace";
    let _ = mnt.remove(name);
    let node = match mnt.create_file(name) {
        Ok(n) => n,
        Err(e) => {
            crate::test::record_failure();
            crate::kprintln!("FAIL: {}: create_file: {:?}", file!(), e);
            return;
        }
    };

    let long = b"AAAAAAAAAAAAAAAAAAAA";
    assert_kernel!(
        crate::vfs::replace_contents(&node, long).is_ok(),
        "replace: the first (long) write failed"
    );
    assert_eq_kernel!(node.size(), 20, "replace: the long write has the full size");

    assert_kernel!(
        crate::vfs::replace_contents(&node, b"BBB").is_ok(),
        "replace: the shorter write failed"
    );
    assert_eq_kernel!(
        node.size(),
        3,
        "replace: a shorter write must truncate the old tail"
    );
    let mut buf = [0u8; 8];
    let n = node.read(0, &mut buf).unwrap_or(0);
    assert_eq_kernel!(&buf[..n], &b"BBB"[..], "replace: read-back is the new text");

    node.sync();
    let _ = mnt.remove(name);
    mnt.sync();
}

/// ext2 symbolic links and hard links (issue #18; contract `docs/EXT2-LINKS.md`
/// the last name, the `rmdir` path still freeing a directory, the safety
pub fn ext2_symlink_hardlink_round_trip() {
    use crate::fs::ext2::symlink as symlink_pure;
    let dev = fresh_formatted();
    let fs = Ext2Fs::mount_fs(dev.clone()).expect("mount");
    let root = 2u32;
    let free_blocks0 = fs.superblock().s_free_blocks_count;
    let free_inodes0 = fs.superblock().s_free_inodes_count;

    // ── fast symlink: target ≤ 59 bytes lives in i_block ──────────────
    let fast_target: &[u8] = b"/usr/bin/real";
    let fast_ino = check_ok(
        fs.create_symlink(root, "fast.link", fast_target),
        "create fast symlink",
    )
    .unwrap_or(0);
    let fi = check_ok(fs.read_inode(fast_ino), "read fast inode")
        .unwrap_or_else(structs::Ext2Inode::zeroed);
    assert_kernel!(fi.is_symlink(), "symlink: fast inode carries S_IFLNK");
    assert_eq_kernel!(
        fi.i_mode & 0xF000,
        structs::S_IFLNK,
        "symlink: fast i_mode type bits are S_IFLNK"
    );
    assert_eq_kernel!(
        fi.i_mode & 0o777,
        0o777,
        "symlink: ext2 symlinks are created 0777"
    );
    assert_eq_kernel!(fi.i_blocks, 0, "symlink: fast link has i_blocks == 0");
    assert_eq_kernel!(
        fi.i_size as usize,
        fast_target.len(),
        "symlink: fast i_size is the target length"
    );
    assert_eq_kernel!(
        fi.i_links_count,
        1,
        "symlink: fresh symlink has exactly one link"
    );
    assert_eq_kernel!(
        check_ok(fs.read_symlink(fast_ino), "read fast target").unwrap_or_default(),
        fast_target.to_vec(),
        "symlink: fast target round-trips byte-for-byte"
    );
    assert_kernel!(
        fs.read_symlink(1).is_err(),
        "symlink: read_symlink refuses a non-symlink inode"
    );

    // Boundaries: 59 bytes still fast, 60 bytes already slow (the NUL has to
    let t59: Vec<u8> = core::iter::repeat(b'a').take(59).collect();
    let t60: Vec<u8> = core::iter::repeat(b'b').take(60).collect();
    let ino59 = check_ok(
        fs.create_symlink(root, "edge59.link", &t59),
        "create 59-byte symlink",
    )
    .unwrap_or(0);
    let ino60 = check_ok(
        fs.create_symlink(root, "edge60.link", &t60),
        "create 60-byte symlink",
    )
    .unwrap_or(0);
    assert_eq_kernel!(
        check_ok(fs.read_inode(ino59), "inode59")
            .unwrap_or_else(structs::Ext2Inode::zeroed)
            .i_blocks,
        0,
        "symlink: a 59-byte target stays inline (fast)"
    );
    assert_eq_kernel!(
        check_ok(fs.read_inode(ino60), "inode60")
            .unwrap_or_else(structs::Ext2Inode::zeroed)
            .i_blocks,
        (BS / 512) as u32,
        "symlink: a 60-byte target needs a data block (slow)"
    );
    assert_kernel!(
        check_ok(fs.read_symlink(ino59), "read59").as_deref() == Some(&t59[..])
            && check_ok(fs.read_symlink(ino60), "read60").as_deref() == Some(&t60[..]),
        "symlink: both layouts round-trip"
    );

    // ── slow symlink: raw bytes, including non-UTF-8 ones ─────────────
    let slow_target: Vec<u8> = b"/opt/very/long/target/"
        .iter()
        .copied()
        .chain(core::iter::repeat(0xFE).take(symlink_pure::FAST_MAX_TARGET + 20))
        .collect();
    let slow_ino = check_ok(
        fs.create_symlink(root, "slow.link", &slow_target),
        "create slow symlink",
    )
    .unwrap_or(0);
    let si = check_ok(fs.read_inode(slow_ino), "read slow inode")
        .unwrap_or_else(structs::Ext2Inode::zeroed);
    assert_eq_kernel!(
        si.i_blocks,
        (BS / 512) as u32,
        "symlink: slow link owns exactly one data block"
    );
    assert_kernel!(si.i_block[0] != 0, "symlink: slow link has a data block");
    assert_eq_kernel!(
        check_ok(fs.read_symlink(slow_ino), "read slow target").unwrap_or_default(),
        slow_target,
        "symlink: slow target round-trips byte-for-byte (verbatim, non-UTF-8 ok)"
    );

    // ── a symlink inode is never a regular file ───────────────────────
    assert_kernel!(
        fs.create_symlink(root, "empty.link", b"").is_err(),
        "symlink: an empty target is refused"
    );
    assert_kernel!(
        fs.write_file(fast_ino, 0, b"x").is_err(),
        "symlink: write_file refuses a fast symlink inode"
    );
    assert_kernel!(
        fs.truncate_file(fast_ino, 0).is_err(),
        "symlink: truncate_file refuses a fast symlink inode"
    );
    assert_kernel!(
        fs.write_file(slow_ino, 0, b"x").is_err(),
        "symlink: write_file refuses a slow symlink inode"
    );
    assert_eq_kernel!(
        check_ok(fs.read_symlink(fast_ino), "re-read fast").unwrap_or_default(),
        fast_target.to_vec(),
        "symlink: refused writes leave the target intact"
    );
    // The VFS node for a symlink must not expose readable content either:
    let root_node = fs.root_node();
    match root_node.lookup("fast.link") {
        Ok(link_node) => {
            assert_kernel!(!link_node.is_directory(), "symlink: node is not a dir");
            assert_eq_kernel!(
                link_node.size() as usize,
                fast_target.len(),
                "symlink: node size is the target length"
            );
            assert_kernel!(
                link_node.read(0, &mut [0u8; 8]).is_err(),
                "symlink: reading the node itself is refused (no block-map walk)"
            );
        }
        Err(_) => {
            crate::test::record_failure();
            crate::kprintln!("FAIL: {}: vfs lookup of fast.link", file!());
        }
    }

    // ── hard links: two names, one inode, no copy ─────────────────────
    let content = b"shared hard-link payload";
    let a_ino = check_ok(fs.create(root, "a.txt", false), "create a.txt").unwrap_or(0);
    let _ = check_ok(fs.write_file(a_ino, 0, content), "write a.txt");
    // Measured immediately before the link: `link` must not allocate a block
    // exactly what "no new block for the link itself" must not hide).
    let free_before_link = fs.superblock().s_free_blocks_count;
    let _ = check_ok(fs.link(root, "b.txt", a_ino), "link b.txt");
    assert_eq_kernel!(
        lookup_checked(&fs, root, "b.txt"),
        Some(a_ino),
        "hardlink: both names resolve to the same inode"
    );
    assert_eq_kernel!(
        check_ok(fs.read_inode(a_ino), "inode a")
            .unwrap_or_else(structs::Ext2Inode::zeroed)
            .i_links_count,
        2,
        "hardlink: i_links_count reaches 2"
    );
    assert_eq_kernel!(
        fs.superblock().s_free_blocks_count,
        free_before_link,
        "hardlink: linking allocates no data block"
    );
    let mut hbuf = vec![0u8; content.len()];
    if let Some(b_ino) = lookup_checked(&fs, root, "b.txt") {
        let _ = check_ok(fs.read_file(b_ino, 0, &mut hbuf), "read via b.txt");
    }
    assert_kernel!(
        hbuf == content,
        "hardlink: the second name reads the same content"
    );
    let ino_a = root_node.lookup("a.txt").ok().map(|n| n.fs_ino());
    let ino_b = root_node.lookup("b.txt").ok().map(|n| n.fs_ino());
    assert_kernel!(
        ino_a.is_some() && ino_a == ino_b,
        "hardlink: both VFS nodes report the same st_ino"
    );
    // A directory is not linkable, and a duplicate name is refused.
    let _ = check_ok(fs.create(root, "adir", true), "mkdir adir");
    if let Some(adir_ino) = lookup_checked(&fs, root, "adir") {
        assert_kernel!(
            fs.link(root, "adir2", adir_ino).is_err(),
            "hardlink: a directory target is refused"
        );
    }
    assert_kernel!(
        fs.link(root, "b.txt", a_ino).is_err(),
        "hardlink: a duplicate name is refused"
    );

    // ── unlink one of two names: the survivor keeps its data ──────────
    let free_blocks_before_drop = fs.superblock().s_free_blocks_count;
    let _ = check_ok(fs.unlink(root, "a.txt"), "unlink a.txt");
    assert_eq_kernel!(
        check_ok(fs.read_inode(a_ino), "inode a after drop")
            .unwrap_or_else(structs::Ext2Inode::zeroed)
            .i_links_count,
        1,
        "hardlink: unlinking one name only decrements the count"
    );
    assert_eq_kernel!(
        fs.superblock().s_free_blocks_count,
        free_blocks_before_drop,
        "hardlink: unlinking one name frees nothing"
    );
    let mut sbinv = vec![0u8; content.len()];
    match lookup_checked(&fs, root, "b.txt") {
        Some(live) => {
            assert_eq_kernel!(live, a_ino, "hardlink: survivor points at the inode");
            let _ = check_ok(fs.read_file(live, 0, &mut sbinv), "read survivor");
        }
        None => {}
    }
    assert_kernel!(sbinv == content, "hardlink: survivor still reads its data");

    // ── unlink the last name: inode + blocks are released ─────────────
    let free_before_last = fs.superblock().s_free_blocks_count;
    if check_ok(fs.unlink(root, "b.txt"), "unlink b.txt").is_some() {
        assert_kernel!(
            fs.lookup_entry(root, "b.txt").is_err(),
            "hardlink: the last name is gone"
        );
        assert_eq_kernel!(
            check_ok(fs.read_inode(a_ino), "inode a freed")
                .unwrap_or_else(structs::Ext2Inode::zeroed)
                .i_links_count,
            0,
            "hardlink: the released inode has i_links_count == 0"
        );
        assert_eq_kernel!(
            fs.superblock().s_free_blocks_count,
            free_before_last + 1,
            "hardlink: the last unlink returns the file's data block"
        );
    }

    // ── slow symlink unlink frees its data block ─────────────────────
    let free_before = fs.superblock().s_free_blocks_count;
    let inodes_before = fs.superblock().s_free_inodes_count;
    if check_ok(fs.unlink(root, "slow.link"), "unlink slow.link").is_some() {
        assert_eq_kernel!(
            fs.superblock().s_free_blocks_count,
            free_before + 1,
            "symlink: unlinking a slow link frees its data block"
        );
        assert_eq_kernel!(
            fs.superblock().s_free_inodes_count,
            inodes_before + 1,
            "symlink: unlinking frees the inode"
        );
    }

    // ── fast symlink unlink must free NOTHING ────────────────────────
    let free_before_fast = fs.superblock().s_free_blocks_count;
    let inodes_before_fast = fs.superblock().s_free_inodes_count;
    if check_ok(fs.unlink(root, "fast.link"), "unlink fast.link").is_some() {
        assert_eq_kernel!(
            fs.superblock().s_free_blocks_count,
            free_before_fast,
            "symlink: unlinking a fast link frees no block (i_block holds target text)"
        );
        assert_eq_kernel!(
            fs.superblock().s_free_inodes_count,
            inodes_before_fast + 1,
            "symlink: unlinking a fast link frees only its inode"
        );
    }
    // The freed inode slot is reusable and the filesystem still allocates.
    let reuse = check_ok(
        fs.create(root, "reuse.bin", false),
        "allocate after unlinks",
    )
    .unwrap_or(0);
    let _ = check_ok(
        fs.write_file(reuse, 0, b"still working"),
        "write after unlinking links",
    );

    // ── rmdir still releases a directory whole ────────────────────────
    // must not be applied to it: that would leak the inode and its block).
    let free_before_dir = fs.superblock().s_free_blocks_count;
    let inodes_before_dir = fs.superblock().s_free_inodes_count;
    if check_ok(fs.unlink(root, "adir"), "rmdir adir").is_some() {
        assert_kernel!(
            fs.lookup_entry(root, "adir").is_err(),
            "rmdir: the directory entry is gone"
        );
        assert_eq_kernel!(
            fs.superblock().s_free_blocks_count,
            free_before_dir + 1,
            "rmdir: the directory's data block is freed"
        );
        assert_eq_kernel!(
            fs.superblock().s_free_inodes_count,
            inodes_before_dir + 1,
            "rmdir: the directory inode is freed"
        );
    }

    // ── remount: the journaled state persists ────────────────────────
    // and edge60 (slow) — one of each layout must survive the remount.
    match Ext2Fs::mount_fs(dev.clone()) {
        Ok(fs2) => {
            if let Some(fast2) = lookup_checked(&fs2, root, "edge59.link") {
                assert_eq_kernel!(
                    check_ok(fs2.read_symlink(fast2), "re-read fast").unwrap_or_default(),
                    t59,
                    "symlink: fast target survives a remount"
                );
            }
            if let Some(edge2) = lookup_checked(&fs2, root, "edge60.link") {
                assert_kernel!(
                    check_ok(fs2.read_symlink(edge2), "re-read edge60").as_deref()
                        == Some(&t60[..]),
                    "symlink: slow target survives a remount"
                );
            }
            assert_kernel!(
                fs2.superblock().s_free_inodes_count <= free_inodes0,
                "links: the test never leaks inodes (accounting stays consistent)"
            );
        }
        Err(e) => {
            crate::test::record_failure();
            crate::kprintln!("FAIL: {}: remount after links → {:?}", file!(), e);
        }
    }
}

/// Property 19: ext2 directory entry rec_len/name_len round-trip and the
/// rec_len tiling invariant over insert/remove sequences.
pub fn p19_dir_entry_roundtrip_and_tiling() {
    // Single-entry round-trip across a spread of name lengths.
    for &nl in &[1usize, 2, 3, 4, 5, 8, 16, 100, 200, 255] {
        let mut block = vec![0u8; BS];
        ext2dir::init_empty_block(&mut block);
        let name: String = core::iter::repeat('a').take(nl).collect();
        let ok = ext2dir::insert_into_block(&mut block, &name, 42).expect("insert");
        assert_kernel!(ok, "P19: name fits in an empty block");

        let entries = ext2dir::iter_entries(&block).expect("tiling");
        let mut found = false;
        for e in &entries {
            if e.inode != 0 && e.name == name {
                found = true;
                assert_eq_kernel!(e.name_len as usize, nl, "P19: name_len equals name length");
                assert_kernel!(e.rec_len % 4 == 0, "P19: rec_len is a multiple of 4");
                assert_kernel!(
                    e.rec_len as usize >= ext2dir::min_rec_len(nl),
                    "P19: rec_len >= align4(8 + name_len)"
                );
                assert_kernel!(e.pos + e.rec_len as usize <= BS, "P19: entry within block");
            }
        }
        assert_kernel!(found, "P19: inserted name decodes back identically");
    }

    // Names longer than 255 bytes are rejected.
    let toolong: String = core::iter::repeat('z').take(256).collect();
    let mut block = vec![0u8; BS];
    ext2dir::init_empty_block(&mut block);
    match ext2dir::insert_into_block(&mut block, &toolong, 7) {
        Err(FsError::NameTooLong) => {}
        _ => assert_kernel!(false, "P19: name > 255 bytes is rejected (NameTooLong)"),
    }

    // Randomized insert/remove sequence: the rec_len chain must always tile
    let mut rng = XorShift64::new(0xD15EA5E_0000_0007);
    let mut block = vec![0u8; BS];
    ext2dir::init_empty_block(&mut block);
    let mut live: Vec<String> = Vec::new();
    let mut counter: u64 = 0;

    for _ in 0..300 {
        // Invariant check every iteration.
        assert_kernel!(
            ext2dir::iter_entries(&block).is_ok(),
            "P19: rec_len chain tiles [0, BS) after every op"
        );

        let do_insert = (rng.next() & 1) == 1 || live.is_empty();
        if do_insert {
            counter += 1;
            // Unique, variable-length name (hex of a scrambled counter).
            let name = alloc::format!("f{:x}", counter.wrapping_mul(2654435761));
            match ext2dir::insert_into_block(&mut block, &name, (counter as u32) + 100) {
                Ok(true) => live.push(name),
                Ok(false) => {} // block full; skip
                Err(_) => assert_kernel!(false, "P19: insert errored unexpectedly"),
            }
        } else {
            let idx = (rng.next() as usize) % live.len();
            let name = live.swap_remove(idx);
            let removed = ext2dir::remove_from_block(&mut block, &name).expect("remove");
            assert_kernel!(removed.is_some(), "P19: removing a live entry succeeds");
        }
    }
    assert_kernel!(
        ext2dir::iter_entries(&block).is_ok(),
        "P19: final rec_len chain still tiles [0, BS)"
    );
}

/// Property 20: a freshly formatted superblock is valid and self-consistent.
/// re-validating every superblock/group-descriptor invariant. Format is
pub fn p20_formatted_superblock_valid() {
    let mut rng = XorShift64::new(0x20_F00D_0000_0020);

    for _iter in 0..100 {
        let pad = (rng.next() as usize) % 16;
        let dev = MockBlockDevice::with_fs_blocks(FMT_TOTAL_BLOCKS + 8 + pad);
        Ext2Fs::format(dev.clone()).expect("format");
        let fs = Ext2Fs::mount_fs(dev.clone()).expect("mount");
        let sb = fs.superblock();
        let gd = fs.group_desc();

        assert_eq_kernel!(sb.s_magic, structs::EXT2_MAGIC, "P20: s_magic == 0xEF53");
        assert_kernel!(
            (1024usize << sb.s_log_block_size) == BS,
            "P20: (1024 << s_log_block_size) == BS"
        );
        assert_kernel!(
            sb.s_free_blocks_count <= sb.s_blocks_count,
            "P20: free blocks <= total blocks"
        );
        assert_kernel!(
            sb.s_free_inodes_count <= sb.s_inodes_count,
            "P20: free inodes <= total inodes"
        );

        // Group-descriptor free counts agree with the bitmaps.
        let bbm = fs
            .read_fs_block(gd.bg_block_bitmap as u64)
            .expect("block bitmap");
        let used_blocks = ext2alloc::count_set_bits(&bbm, sb.s_blocks_count);
        assert_eq_kernel!(
            gd.bg_free_blocks_count as u32,
            sb.s_blocks_count - used_blocks,
            "P20: bg_free_blocks_count agrees with the block bitmap"
        );
        let ibm = fs
            .read_fs_block(gd.bg_inode_bitmap as u64)
            .expect("inode bitmap");
        let used_inodes = ext2alloc::count_set_bits(&ibm, sb.s_inodes_count);
        assert_eq_kernel!(
            gd.bg_free_inodes_count as u32,
            sb.s_inodes_count - used_inodes,
            "P20: bg_free_inodes_count agrees with the inode bitmap"
        );

        // Root inode 2 is a directory containing "." and "..".
        let root = fs.read_inode(2).expect("root inode");
        assert_kernel!(root.is_dir(), "P20: root inode 2 is a directory");
        let entries = fs.read_dir_entries(2).expect("root entries");
        let mut has_dot = false;
        let mut has_dotdot = false;
        for (name, ino) in &entries {
            if name == "." {
                has_dot = true;
                assert_eq_kernel!(*ino, 2, "P20: '.' points at inode 2");
            }
            if name == ".." {
                has_dotdot = true;
            }
        }
        assert_kernel!(has_dot && has_dotdot, "P20: root contains '.' and '..'");
    }
}

/// Property 21 (issue #15): the journal places a durability barrier exactly
pub fn p21_journal_flushes_at_transaction_boundaries() {
    let fs_blocks = 16u64;
    let log_blocks = 32u64;
    let (dev, area) = make_journal(fs_blocks, log_blocks);
    // The mock records the *sector* index the `BlockDevice` trait uses, so
    let s = SECTORS_PER_BLOCK as u64;
    let super_block = area.super_block * s;
    dev.record_trace();

    let mut j = Journal::open(dev.clone(), area).expect("open");
    let mut txn = j.begin();
    j.log_block(&mut txn, 5, &filled(0xA1));
    j.log_block(&mut txn, 7, &filled(0xB2));
    j.commit(txn).expect("commit");

    // desc + 2 data + commit in the log, then the barrier, then the two
    let expected = alloc::vec![
        Op::Write(super_block + s),     // descriptor
        Op::Write(super_block + 2 * s), // data 1
        Op::Write(super_block + 3 * s), // data 2
        Op::Write(super_block + 4 * s), // commit record
        Op::Flush,
        Op::Write(5 * s), // checkpoint images
        Op::Write(7 * s),
        Op::Flush,
        Op::Write(super_block), // head advance
    ];
    assert_eq_kernel!(
        dev.trace(),
        expected,
        "P21: flush separates the commit record, the checkpoint and the head advance"
    );

    // Recovery of a transaction that was committed but never checkpointed
    // (power loss between the two barriers) must also flush the replayed
    let mut txn = j.begin();
    j.log_block(&mut txn, 9, &filled(0xC3));
    dev.set_crash_after(3); // drop the checkpoint and the head advance
    let _ = j.commit(txn);
    dev.clear_crash();

    dev.reset_trace();
    let mut j2 = Journal::open(dev.clone(), area).expect("reopen");
    let replayed = j2.recover().expect("recover");
    // The first transaction is still in the log (its head advance was the
    assert_kernel!(replayed >= 1, "P21: the committed transaction replayed");

    let trace = dev.trace();
    assert_eq_kernel!(
        trace.last(),
        Some(&Op::Write(super_block)),
        "P21: recovery persists the emptied log last"
    );
    // `get(len - 2)`, not `trace[len - 2]`: a short trace (recovery replayed
    // nothing) would underflow the index and, with `panic = "abort"`, kill
    assert_eq_kernel!(
        trace.get(trace.len().wrapping_sub(2)),
        Some(&Op::Flush),
        "P21: replayed images are flushed before the log is declared empty"
    );
    assert_kernel!(
        trace.contains(&Op::Write(9 * s)),
        "P21: the replayed block was rewritten to its final location"
    );
}

/// Property 24 (issue #15, review of the flush PR): the barriers are what a
pub fn p24_volatile_cache_cannot_tear_or_lose_a_commit() {
    let fs_blocks = 16u64;
    let log_blocks = 32u64;
    let t1 = 5u64;
    let t2 = 7u64;
    let pre = filled(0x11_0000);
    let post = filled(0x22_0000);

    // ── 1. crash inside `commit` × surviving suffix ──────────────────────
    // end simply means "no crash", which must be equally consistent.
    for crash_at in 1..=8u32 {
        for keep in 0..=8usize {
            let (dev, area) = make_journal(fs_blocks, log_blocks);
            dev.poke_block(t1, &pre);
            dev.poke_block(t2, &pre);
            dev.enable_volatile_cache();

            let mut j = Journal::open(dev.clone(), area).expect("open");
            let mut txn = j.begin();
            j.log_block(&mut txn, t1, &post);
            j.log_block(&mut txn, t2, &post);
            dev.set_crash_after(crash_at);
            let _ = j.commit(txn);
            dev.power_loss(keep);

            let mut j2 = Journal::open(dev.clone(), area).expect("reopen");
            let _ = j2.recover();

            let all_pre = dev.peek_block(t1) == pre && dev.peek_block(t2) == pre;
            let all_post = dev.peek_block(t1) == post && dev.peek_block(t2) == post;
            assert_kernel!(
                all_pre || all_post,
                "P24: a crashed commit never leaves a half-applied transaction"
            );
        }
    }

    // ── 2. `commit` returned, then the power goes ────────────────────────
    for keep in 0..=4usize {
        let (dev, area) = make_journal(fs_blocks, log_blocks);
        dev.poke_block(t1, &pre);
        dev.poke_block(t2, &pre);
        dev.enable_volatile_cache();

        let mut j = Journal::open(dev.clone(), area).expect("open");
        let mut txn = j.begin();
        j.log_block(&mut txn, t1, &post);
        j.log_block(&mut txn, t2, &post);
        j.commit(txn).expect("commit");
        dev.power_loss(keep);

        let mut j2 = Journal::open(dev.clone(), area).expect("reopen");
        let _ = j2.recover();
        assert_kernel!(
            dev.peek_block(t1) == post && dev.peek_block(t2) == post,
            "P24: an acknowledged transaction survives any cache loss"
        );
    }
}

/// Property 22 (issue #35): recovery decides liveness from the persisted
///    head advance — must be replayed even though the on-disk head/tail still
///    and must never be replayed, or an older image lands on top of newer
pub fn p22_recovery_keys_liveness_off_the_persisted_seq() {
    let fs_blocks = 16u64;
    // Large enough that the third transaction below cannot wrap onto the
    let log_blocks = 16u64;

    // ── direction 1: head advance lost, log holds the committed txn ──────
    let (dev, area) = make_journal(fs_blocks, log_blocks);
    let mut j = Journal::open(dev.clone(), area).expect("open");
    let mut txn = j.begin();
    j.log_block(&mut txn, 5, &filled(0x11));
    // Descriptor + data + commit record land; the checkpoint and the head
    dev.set_crash_after(3);
    let _ = j.commit(txn);
    dev.clear_crash();

    let mut j2 = Journal::open(dev.clone(), area).expect("reopen");
    let replayed = j2.recover().expect("recover");
    assert_eq_kernel!(
        replayed,
        1,
        "P22: a committed txn is replayed even though the on-disk head == tail"
    );
    assert_kernel!(
        dev.peek_block(5) == filled(0x11),
        "P22: the lost transaction's post-state is reached"
    );

    // ── direction 2: acknowledged records are never replayed ─────────────
    let (dev, area) = make_journal(fs_blocks, log_blocks);
    let mut j = Journal::open(dev.clone(), area).expect("open");
    let mut txn = j.begin();
    j.log_block(&mut txn, 5, &filled(0xA1));
    j.commit(txn).expect("commit A");
    assert_kernel!(dev.peek_block(5) == filled(0xA1), "P22: A checkpointed");

    let mut txn = j.begin();
    j.log_block(&mut txn, 5, &filled(0xB2));
    j.commit(txn).expect("commit B");
    assert_kernel!(dev.peek_block(5) == filled(0xB2), "P22: B checkpointed");

    let mut txn = j.begin();
    j.log_block(&mut txn, 6, &filled(0xC3));
    dev.set_crash_after(3);
    let _ = j.commit(txn);
    dev.clear_crash();

    let mut j3 = Journal::open(dev.clone(), area).expect("reopen2");
    let replayed = j3.recover().expect("recover2");
    assert_eq_kernel!(
        replayed,
        1,
        "P22: only the un-acknowledged transaction is replayed"
    );
    assert_kernel!(
        dev.peek_block(5) == filled(0xB2),
        "P22: the stale record for block 5 was skipped, not replayed over B"
    );
    assert_kernel!(
        dev.peek_block(6) == filled(0xC3),
        "P22: the crashed transaction's block was replayed"
    );

    // A second recovery has nothing left to do — the stale records are still
    // in the ring, and must still be ignored.
    let mut j4 = Journal::open(dev.clone(), area).expect("reopen3");
    let replay_again = j4.recover().expect("recover3");
    assert_eq_kernel!(
        replay_again,
        0,
        "P22: a log whose records are all acknowledged replays nothing"
    );
    assert_kernel!(
        dev.peek_block(5) == filled(0xB2),
        "P22: re-recovery leaves the acknowledged state alone"
    );
}

/// Property 23 (review of #35/#38): stale ring content can never be mistaken
pub fn p23_stale_ring_cannot_resurrect_records() {
    let fs_blocks = 16u64;
    let log_blocks = 16u64;

    // ── direction 1: reclaim, then a crash inside the wrapped commit ─────
    let (dev, area) = make_journal(fs_blocks, log_blocks);
    let mut j = Journal::open(dev.clone(), area).expect("open");
    // Five single-target transactions fill the ring to head == 15, tail == 0,
    for (i, target) in [2u64, 3, 4, 5, 6].iter().enumerate() {
        let mut txn = j.begin();
        j.log_block(&mut txn, *target, &filled(0x100 + i as u32));
        j.commit(txn).expect("filling commit");
    }
    // Two targets: the durable reclaimed tail (1 write), descriptor + 2 data
    let mut txn = j.begin();
    j.log_block(&mut txn, 7, &filled(0x77));
    j.log_block(&mut txn, 8, &filled(0x88));
    dev.set_crash_after(5);
    let _ = j.commit(txn);
    dev.clear_crash();

    let mut j2 = Journal::open(dev.clone(), area).expect("reopen after the reclaim crash");
    let replayed = j2.recover().expect("recover after the reclaim crash");
    assert_eq_kernel!(
        replayed,
        1,
        "P23: a wrapped, committed transaction is replayed across a reclaim"
    );
    assert_kernel!(
        dev.peek_block(7) == filled(0x77),
        "P23: the wrapped transaction's first checkpoint is replayed"
    );
    assert_kernel!(
        dev.peek_block(8) == filled(0x88),
        "P23: the wrapped transaction's second checkpoint is replayed"
    );

    // ── direction 2: a reformat must not replay the previous ring ────────
    let (dev, area) = make_journal(fs_blocks, log_blocks);
    let mut j = Journal::open(dev.clone(), area).expect("open again");
    let mut txn = j.begin();
    j.log_block(&mut txn, 5, &filled(0xAA));
    j.commit(txn).expect("commit before the reformat");
    assert_kernel!(
        dev.peek_block(5) == filled(0xAA),
        "P23: pre-reformat state is checkpointed"
    );

    // Reformat the device, then let the fresh filesystem put its own content
    Journal::format(&*dev, area).expect("reformat");
    dev.poke_block(5, &filled(0x55));

    let mut j3 = Journal::open(dev.clone(), area).expect("reopen after the reformat");
    let replayed = j3.recover().expect("recover after the reformat");
    assert_eq_kernel!(
        replayed,
        0,
        "P23: a reformatted journal replays nothing from the previous ring"
    );
    assert_kernel!(
        dev.peek_block(5) == filled(0x55),
        "P23: no stale image was written over the fresh filesystem"
    );
}
