//! Пути в карте блоков inode и серии смежных блоков в пределах одного листа.

/// `root` — индекс в `i_block`, затем до трёх индексов в блоках указателей.
/// Прямой блок не требует переходов. Даже при truncate путь помещается на стеке.
pub(super) struct BlockPath {
    pub root: usize,
    slots: [usize; 3],
    depth: usize,
}

impl BlockPath {
    pub fn slots(&self) -> &[usize] {
        &self.slots[..self.depth]
    }
}

/// Один расчёт для чтения, выделения и освобождения блоков. Внутри каждого
/// поддерева номер блока задаёт цифры по основанию BS / sizeof(u32).
pub(super) fn block_path<const BS: usize>(mut index: u64) -> Option<BlockPath> {
    let mut slots = [0; 3];
    if index < 12 {
        return Some(BlockPath {
            root: index as usize,
            slots,
            depth: 0,
        });
    }
    index -= 12;
    let fanout = (BS / 4) as u64;
    let mut span = 1u64;
    for depth in 1..=3 {
        span = span.checked_mul(fanout)?;
        if index < span {
            for slot in slots[..depth].iter_mut().rev() {
                *slot = (index % fanout) as usize;
                index /= fanout;
            }
            return Some(BlockPath {
                root: 11 + depth,
                slots,
                depth,
            });
        }
        index -= span;
    }
    None
}

/// Не заглядывать за границу запроса, листа, дыры или разрыва на диске.
fn prefix(limit: usize, mut at: impl FnMut(usize) -> u32) -> Option<(u32, usize)> {
    if limit == 0 {
        return None;
    }
    let first = at(0);
    if first == 0 {
        return None;
    }
    let mut count = 1;
    while count < limit && first.checked_add(count as u32) == Some(at(count)) {
        count += 1;
    }
    Some((first, count))
}

/// `load` читает блок указателей целиком. Все уровни делят один буфер на стеке.
pub fn lookup<const BS: usize, E>(
    roots: &[u32; 15],
    index: u64,
    limit: usize,
    mut load: impl FnMut(u32, &mut [u8; BS]) -> Result<(), E>,
) -> Result<Option<(u32, usize)>, E> {
    if limit == 0 {
        return Ok(None);
    }
    let Some(path) = block_path::<BS>(index) else {
        return Ok(None);
    };
    let Some((&leaf, parents)) = path.slots().split_last() else {
        let start = path.root;
        return Ok(prefix(limit.min(12 - start), |i| roots[start + i]));
    };
    let mut buf = [0; BS];
    let word = |buf: &[u8; BS], i: usize| {
        let off = i * 4;
        u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
    };
    let mut block = roots[path.root];
    if block == 0 {
        return Ok(None);
    }
    load(block, &mut buf)?;
    for &slot in parents {
        block = word(&buf, slot);
        if block == 0 {
            return Ok(None);
        }
        load(block, &mut buf)?;
    }
    Ok(prefix(limit.min(BS / 4 - leaf), |i| word(&buf, leaf + i)))
}

#[cfg(test)]
mod tests {
    use super::{block_path, lookup};
    use proptest::prelude::*;

    const BS: usize = 16;

    #[test]
    fn paths_cross_each_indirect_boundary() {
        for (index, root, slots) in [
            (11, 11, &[][..]),
            (12, 12, &[0]),
            (15, 12, &[3]),
            (16, 13, &[0, 0]),
            (31, 13, &[3, 3]),
            (32, 14, &[0, 0, 0]),
            (95, 14, &[3, 3, 3]),
        ] {
            let path = block_path::<BS>(index).unwrap();
            assert_eq!((path.root, path.slots()), (root, slots));
        }
        assert!(block_path::<BS>(96).is_none());
        assert!(block_path::<4096>(u64::MAX).is_none());
    }

    proptest! {
        #[test]
        fn paths_round_trip_in_4k_blocks(index in prop_oneof![
            0u64..12, 12u64..1036, 1036u64..1_049_612, 1_049_612u64..1_074_791_436, any::<u64>()
        ]) {
            if let Some(path) = block_path::<4096>(index) {
                let (start, depth) = match path.root {
                    0..=11 => (path.root as u64, 0),
                    12 => (12, 1),
                    13 => (1036, 2),
                    14 => (1_049_612, 3),
                    _ => unreachable!(),
                };
                prop_assert_eq!(path.slots().len(), depth);
                prop_assert!(path.slots().iter().all(|&s| s < 1024));
                let offset = path.slots().iter().fold(0u64, |n, &s| n * 1024 + s as u64);
                prop_assert_eq!(start + offset, index);
            } else {
                prop_assert!(index >= 1_074_791_436);
            }
        }
    }

    #[test]
    fn direct_runs_stop_at_a_hole_gap_or_request_limit() {
        let roots = [40, 41, 0, 52, 53, 60, 61, 62, 63, 0, 70, 71, 4, 0, 0];
        let read = |index, limit| {
            lookup::<BS, ()>(&roots, index, limit, |_, _| {
                panic!("a direct lookup must not read an indirect block")
            })
        };

        assert_eq!(read(0, 0), Ok(None));
        assert_eq!(read(0, 12), Ok(Some((40, 2))));
        assert_eq!(read(2, 12), Ok(None));
        assert_eq!(read(3, 12), Ok(Some((52, 2))));
        assert_eq!(read(5, 2), Ok(Some((60, 2))));
        assert_eq!(read(10, 12), Ok(Some((70, 2))));
    }

    #[test]
    fn indirect_lookup_reads_only_the_path_to_its_leaf() {
        // По четыре указателя в блоке: прямые блоки 0..12, далее одинарная
        // косвенная адресация 12..16, двойная 16..32 и тройная 32..96.
        let roots = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 5, 6];
        let read = |index, path: &[u32]| {
            let mut loads = path.iter();
            let result = lookup::<BS, ()>(&roots, index, 20, |block, buf| {
                assert_eq!(Some(&block), loads.next());
                let words: [u32; BS / 4] = match block {
                    4 => [100, 101, 102, 103],
                    5 => [7, 8, 0, 0],
                    6 => [0, 9, 0, 0],
                    7 => [104, 105, 106, 107],
                    8 => [108, 109, 0, 120],
                    9 => [0, 10, 0, 0],
                    10 => [0, 130, 131, 0],
                    _ => unreachable!(),
                };
                for (dst, word) in buf.chunks_exact_mut(4).zip(words) {
                    dst.copy_from_slice(&word.to_le_bytes());
                }
                Ok(())
            });
            assert_eq!(loads.next(), None);
            result
        };

        assert_eq!(read(15, &[4]), Ok(Some((103, 1))));
        assert_eq!(read(18, &[5, 7]), Ok(Some((106, 2))));
        assert_eq!(read(20, &[5, 8]), Ok(Some((108, 2))));
        assert_eq!(read(22, &[5, 8]), Ok(None));
        assert_eq!(read(24, &[5]), Ok(None));
        assert_eq!(read(53, &[6, 9, 10]), Ok(Some((130, 2))));
        assert_eq!(read(96, &[]), Ok(None));
    }

    #[test]
    fn indirect_load_failure_is_returned() {
        let roots = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0];
        assert_eq!(
            lookup::<BS, _>(&roots, 12, 1, |_, _| Err("I/O")),
            Err("I/O")
        );
    }
}
