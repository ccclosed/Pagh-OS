// Feature: linux-binary-compat, Property 13: munmap planning unmaps exactly the covered pages or rejects

use crate::errno::Errno;
use crate::mem::{plan_mmap_base, plan_munmap, MmapBacking, MmapRegion, MunmapPlan, VmRegionSet};
use proptest::prelude::*;

const PAGE_SIZE: u64 = 4096;

/// Reference for "is this 4 KiB page covered by some region".
fn region_contains_page(r: &MmapRegion, page: u64) -> bool {
    match r.pages.checked_mul(PAGE_SIZE).and_then(|span| r.base.checked_add(span)) {
        Some(end) => page >= r.base && page < end,
        None => false,
    }
}

/// Independent reference implementation of the planner's decision.
fn expected(base: u64, len: u64, regions: &[MmapRegion]) -> MunmapPlan {
    if base & (PAGE_SIZE - 1) != 0 || len == 0 {
        return MunmapPlan::Reject(Errno::EINVAL);
    }
    let pages = match len.checked_add(PAGE_SIZE - 1) {
        Some(n) => n / PAGE_SIZE,
        None => return MunmapPlan::Reject(Errno::EINVAL),
    };
    for i in 0..pages {
        let page = match i.checked_mul(PAGE_SIZE).and_then(|off| base.checked_add(off)) {
            Some(p) => p,
            None => return MunmapPlan::Reject(Errno::EINVAL),
        };
        if !regions.iter().any(|r| region_contains_page(r, page)) {
            return MunmapPlan::Reject(Errno::EINVAL);
        }
    }
    MunmapPlan::Unmap { base, pages }
}

fn region() -> impl Strategy<Value = MmapRegion> {
    ((0u64..256).prop_map(|n| n * PAGE_SIZE), 1u64..8, any::<bool>(), any::<bool>())
        .prop_map(|(base, pages, writable, nx)| MmapRegion {
            base,
            pages,
            writable,
            nx,
            prot: 0o6,
            anon: true,
            backing: None,
        })
}

/// A base that is page-aligned most of the time, occasionally misaligned, kept in
/// the same small address window as the generated regions so coverage is frequent.
fn base() -> impl Strategy<Value = u64> {
    prop_oneof![
        (0u64..256).prop_map(|n| n * PAGE_SIZE),
        (0u64..256 * PAGE_SIZE),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn ordered_mappings_match_page_model(
        edits in prop::collection::vec((0usize..64, 1usize..12, 0u32..10), 1..60),
        need in 1usize..10,
    ) {
        let mut vm = VmRegionSet::new(0, 0);
        let mut model = [None; 64];
        for (start, len, op) in edits {
            let end = (start + len).min(model.len());
            let base = start as u64 * PAGE_SIZE;
            vm.edit_regions(base, end as u64 * PAGE_SIZE, (op < 8).then_some(op));
            if op == 9 {
                vm.insert_region(MmapRegion {
                    base, pages: (end - start) as u64, writable: true, nx: true,
                    prot: 3, anon: false,
                    backing: Some(MmapBacking { shared: None, image: None, path: "file".into(), ino: 1, file_offset: PAGE_SIZE }),
                });
            }
            for (i, old) in model[start..end].iter_mut().enumerate() {
                *old = match op {
                    9 => Some((3, (i as u64 + 1) * PAGE_SIZE)),
                    8 => None,
                    _ => old.map(|(_, offset)| (op, offset)),
                };
            }
            for (i, want) in model.iter().enumerate() {
                let addr = i as u64 * PAGE_SIZE;
                let got = vm.region_at(addr).map(|r| {
                    (r.prot, r.backing.as_ref().unwrap().file_offset + (addr - r.base))
                });
                prop_assert_eq!(got, *want);
            }
            let bytes = len as u64 * PAGE_SIZE;
            prop_assert_eq!(plan_munmap(base, bytes, vm.overlaps(base, base + bytes)),
                            expected(base, bytes, &vm.mmaps.iter().cloned().collect::<Vec<_>>()));
            let first = model.windows(need).position(|w| w.iter().all(Option::is_none));
            prop_assert_eq!(plan_mmap_base(&vm.mmaps, 0, need as u64, 64 * PAGE_SIZE),
                            first.map(|i| i as u64 * PAGE_SIZE));
        }
    }

    #[test]
    fn adjacent_private_pages_coalesce_and_protect_splits_again(
        pos in 1u64..63, len in 1u64..64,
    ) {
        let mut vm = VmRegionSet::new(0, 0);
        for i in (0..64).step_by(2).chain((1..64).step_by(2)) {
            vm.insert_region(MmapRegion {
                base: i * PAGE_SIZE, pages: 1, writable: true, nx: true,
                prot: 3, anon: true, backing: None,
            });
        }
        prop_assert_eq!(vm.mmaps.len(), 1);
        let end = (pos + len).min(63);
        vm.edit_regions(pos * PAGE_SIZE, end * PAGE_SIZE, Some(1));
        prop_assert_eq!(vm.mmaps.len(), 3);
        prop_assert!(!vm.region_at(pos * PAGE_SIZE).unwrap().writable);
        prop_assert!(vm.region_at(end * PAGE_SIZE).unwrap().writable);
        vm.edit_regions(pos * PAGE_SIZE, end * PAGE_SIZE, Some(3));
        prop_assert_eq!(vm.mmaps.len(), 1);
        prop_assert_eq!(vm.mmaps[0].pages, 64);
    }

    /// `plan_munmap` returns `Unmap{ pages }` when `base` is page-aligned and every
    /// referenced page lies within a previously-mapped region; otherwise it returns
    /// `Reject(EINVAL)`. The region set is never mutated (the planner takes it by
    /// shared reference).
    #[test]
    fn munmap_plan_matches_spec(
        regions in prop::collection::vec(region(), 0..6),
        base in base(),
        len in 0u64..(16 * PAGE_SIZE),
    ) {
        let before = regions.clone();
        let got = plan_munmap(base, len, &regions);

        prop_assert_eq!(got, expected(base, len, &regions));
        // Purity: the region set is unchanged.
        prop_assert_eq!(&regions, &before);
    }
}

proptest! {
    #[test]
    fn image_page_matches_byte_model(head in 0usize..4096, len in 0usize..16384, index in 0usize..6) {
        let data: Vec<u8> = (0..len+17).map(|i| (i % 251 + 1) as u8).collect();
        let source = crate::mem::ImageSource { bytes: std::sync::Arc::new(data.clone()), vaddr: head as u64, offset: 17, len };
        let mut dst = [0xcc;4096];
        prop_assert_eq!(source.fill((index * 4096) as u64, &mut dst), Some(()));
        for (i,b) in dst.iter().enumerate() {
            let pos = index * 4096 + i;
            prop_assert_eq!(*b, if (head..head+len).contains(&pos) { data[17+pos-head] } else { 0 });
        }
    }
}
