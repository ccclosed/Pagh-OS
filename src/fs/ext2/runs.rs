//! Серии смежных блоков ext2 в пределах одного листа карты inode. Ноль означает дыру.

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
    mut index: u64,
    limit: usize,
    mut load: impl FnMut(u32, &mut [u8; BS]) -> Result<(), E>,
) -> Result<Option<(u32, usize)>, E> {
    if limit == 0 {
        return Ok(None);
    }
    if index < 12 {
        let start = index as usize;
        return Ok(prefix(limit.min(12 - start), |i| roots[start + i]));
    }
    index -= 12;
    let fanout = (BS / 4) as u64;
    let mut stride = 1;
    let mut buf = [0; BS];
    let word = |buf: &[u8; BS], i: usize| {
        let off = i * 4;
        u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
    };
    for &root in &roots[12..] {
        let span = stride * fanout;
        if index < span {
            let mut block = root;
            while block != 0 {
                load(block, &mut buf)?;
                let slot = (index / stride) as usize;
                if stride == 1 {
                    return Ok(prefix(limit.min(fanout as usize - slot), |i| {
                        word(&buf, slot + i)
                    }));
                }
                block = word(&buf, slot);
                index %= stride;
                stride /= fanout;
            }
            return Ok(None);
        }
        index -= span;
        stride = span;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::lookup;

    const BS: usize = 16;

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
