//! Независимая побайтовая модель конфликтов F_SETLK и разбиения диапазонов.
use crate::errno::Errno;
use crate::record_lock::*;
use proptest::prelude::*;

fn request(owner: u64, kind: i16, start: u64, end: u64) -> Lock {
    Lock {
        owner,
        file: (1, 200, 1),
        pid: owner as i32 + 100,
        range: Range { kind, start, end },
    }
}

fn raw(whence: i16, start: i64, len: i64) -> [u8; FLOCK_SIZE] {
    let mut bytes = [0u8; FLOCK_SIZE];
    bytes[2..4].copy_from_slice(&whence.to_ne_bytes());
    bytes[8..16].copy_from_slice(&start.to_ne_bytes());
    bytes[16..24].copy_from_slice(&len.to_ne_bytes());
    bytes
}

#[test]
fn signed_ranges_and_getlk_abi() {
    let parse = |whence, start, len| Range::decode(&raw(whence, start, len), 10, 20);
    assert_eq!(parse(2, -2, -5).unwrap(), request(0, 0, 13, 18).range);
    assert_eq!(parse(1, -10, 1).unwrap(), request(0, 0, 0, 1).range);
    assert_eq!(parse(0, i64::MAX, 1).unwrap().end, 1u64 << 63);
    assert_eq!(parse(0, 1, -2), Err(Errno::EINVAL));
    assert_eq!(parse(2, i64::MAX, 0), Err(Errno::EOVERFLOW));
    assert_eq!(parse(0, i64::MAX, 2), Err(Errno::EOVERFLOW));
    assert_eq!(parse(0, 0, i64::MIN), Err(Errno::EINVAL));
    assert_eq!(parse(9, 0, 0), Err(Errno::EINVAL));
    let mut out = raw(1, 0, 1);
    report(&mut out, Some(request(2, F_WRLCK, 20, 1 << 63)));
    assert_eq!(
        Range::decode(&out, 90, 500).unwrap(),
        request(2, F_WRLCK, 20, 1 << 63).range
    );
    assert_eq!(&out[24..28], &102i32.to_ne_bytes());
    assert_eq!(&out[16..24], &[0u8; 8]);
    let prev = out;
    report(&mut out, None);
    assert_eq!(&out[..2], &F_UNLCK.to_ne_bytes());
    assert_eq!(out[2..], prev[2..]);
}

#[test]
fn sqlite_lock_bytes_and_inode_lifetimes() {
    let mut table = Locks::new();
    let shared = request(1, F_RDLCK, 0x40000002, 0x40000200);
    table.set(shared).unwrap();
    table.set(Lock { owner: 2, ..shared }).unwrap();
    let reserved = request(1, F_WRLCK, 0x40000001, 0x40000002);
    table.set(reserved).unwrap();
    assert_eq!(
        table.set(Lock {
            owner: 2,
            ..reserved
        }),
        Err(Errno::EAGAIN)
    );
    let exclusive = request(1, F_WRLCK, 0x40000002, 0x40000200);
    assert_eq!(table.set(exclusive), Err(Errno::EAGAIN));
    table.release(2, None);
    table.set(exclusive).unwrap();
    let probe = Lock { owner: 2, ..shared };
    let held = table.conflict(probe).unwrap();
    assert_eq!(
        (held.range.start, held.range.end),
        (reserved.range.start, exclusive.range.end)
    );
    for file in [(1, 200, 2), (2, 200, 1), (1, 201, 1)] {
        assert!(table.conflict(Lock { file, ..probe }).is_none());
        table.release(1, Some(file));
        assert!(table.conflict(probe).is_some());
    }
    table.release(1, Some(probe.file));
    assert!(table.conflict(probe).is_none());
}

proptest! {
    #[test]
    fn locks_follow_byte_model(ops in prop::collection::vec((0usize..3, 0i16..3, 0usize..16, 1usize..17), 1..65)) {
        let mut table = Locks::new();
        let mut bytes = [[F_UNLCK;16];3];
        for (who,kind,start,count) in ops {
            let end = (start+count).min(16);
            let blocked = kind != F_UNLCK && bytes.iter().enumerate().any(|(i,b)| i!=who && b[start..end].iter().any(|&k| k==F_WRLCK || (kind==F_WRLCK && k==F_RDLCK)));
            let result = table.set(request(who as u64, kind, start as u64, end as u64));
            prop_assert_eq!(result,if blocked {Err(Errno::EAGAIN)} else {Ok(())});
            if !blocked { bytes[who][start..end].fill(kind); }
            for i in 0..16 {
                for probe in [F_RDLCK,F_WRLCK] {
                    let hit = table.conflict(request(4,probe,i as u64,i as u64+1));
                    prop_assert_eq!(hit.is_some(), bytes.iter().any(|b| b[i]==F_WRLCK || (probe==F_WRLCK && b[i]==F_RDLCK)));
                    if let Some(l) = hit { prop_assert_eq!(bytes[l.owner as usize][i],l.range.kind); }
                }
            }
        }
    }
}
