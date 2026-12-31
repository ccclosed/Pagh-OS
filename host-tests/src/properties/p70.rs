// Feature: hybrid IPC stage S2 (`src/memory/pte_walk.rs` + `vmm::page_flags_in`),
// property P70.
//
// Обход таблиц страниц для чужого PML4 нужен IPC-пиннингу: сервер должен
// понять, какие права у страницы клиента, не переключая CR3. Ошибка в
// классификации huge page или в пересечении флагов не падает сразу — она тихо
// отдаёт «права есть», которых на самом деле нет. Свойство фиксирует ровно
// чистую половину: уровень листа (4 КиБ/2 МиБ/1 ГиБ), границы страницы и
// `AND`-семантику `effective_flags`.

use proptest::prelude::*;

use crate::pte_walk::{
    effective_flags, leaf_for_entry, page_base, page_offset, LeafLevel, PRESENT,
};
use crate::pte_walk::{walk_flags, HUGE_PAGE};

#[test]
fn flag_walk_stops_at_the_leaf_and_keeps_raw_bits() {
    let virt = (1u64 << 39) | (2 << 30) | (3 << 21) | (4 << 12) | 5;
    for depth in 0..4 {
        let mut seen = 0;
        let result = walk_flags(virt, |index| {
            seen += 1;
            assert_eq!(index, seen);
            if seen == depth + 1 {
                PRESENT | HUGE_PAGE | 2
            } else {
                PRESENT
            }
        });
        assert_eq!(seen, depth + 1);
        if depth == 0 {
            assert!(result.is_none());
        } else {
            let flags = result.unwrap();
            assert_eq!(flags.raw, PRESENT | HUGE_PAGE | 2);
            assert_eq!(flags.effective, (depth != 3).then_some(PRESENT));
        }
    }
}

fn leaf() -> impl Strategy<Value = LeafLevel> {
    prop_oneof![
        Just(LeafLevel::Page4K),
        Just(LeafLevel::Page2M),
        Just(LeafLevel::Page1G),
    ]
}

proptest! {
    #[test]
    fn flag_walk_matches_present_prefix(entries in any::<[u64; 4]>()) {
        let mut reads = entries.into_iter();
        let found = walk_flags(0, |_| reads.next().unwrap());
        let end = entries.iter().position(|bits| bits & PRESENT == 0 || bits & HUGE_PAGE != 0).unwrap_or(3);
        prop_assert_eq!(reads.len(), 3 - end);
        if end == 0 || entries[end] & PRESENT == 0 {
            prop_assert!(found.is_none());
        } else {
            let flags = found.unwrap();
            prop_assert_eq!(flags.raw, entries[end]);
            let expected = if end == 3 && entries[end] & HUGE_PAGE != 0 { None }
                else { effective_flags(&entries[..=end]) };
            prop_assert_eq!(flags.effective, expected);
        }
    }
    /// 4 КиБ — лист на PT независимо от PAT. Бит 7 задаёт размер страницы
    /// только в PD и PDPT, в PML4 он зарезервирован.
    #[test]
    fn leaf_classification_is_exact(depth in 0u8..=3, huge in any::<bool>()) {
        let expected = match (depth, huge) {
            (3, _) => Some(LeafLevel::Page4K),
            (2, true) => Some(LeafLevel::Page2M),
            (1, true) => Some(LeafLevel::Page1G),
            _ => None,
        };
        prop_assert_eq!(leaf_for_entry(depth, huge), expected);
    }

    /// Размер шага ровно 12/21/30, а маска снимает только смещение.
    #[test]
    fn leaf_geometry_is_consistent(l in leaf()) {
        let shift = match l {
            LeafLevel::Page4K => 12,
            LeafLevel::Page2M => 21,
            LeafLevel::Page1G => 30,
        };
        prop_assert_eq!(l.shift(), shift);
        prop_assert_eq!(l.size(), 1u64 << shift);
        prop_assert_eq!(l.base_mask(), !((1u64 << shift) - 1));
    }

    /// База + смещение восстанавливают адрес, база выровнена по размеру
    /// страницы, смещение строго меньше размера.
    #[test]
    fn page_base_and_offset_cover_address(virt in any::<u64>(), l in leaf()) {
        let base = page_base(virt, l);
        let offset = page_offset(virt, l);
        prop_assert_eq!(base + offset, virt);
        prop_assert_eq!(base & (l.size() - 1), 0);
        prop_assert!(offset < l.size());
    }

    /// `effective_flags` — ровно `AND` всех записей, и `None` тогда и только
    /// тогда, когда хотя бы одна запись не `PRESENT`. Пустой путь даёт все биты
    /// (нейтральный элемент), но обход всегда передаёт непустой.
    #[test]
    fn effective_flags_is_and_of_present_path(entries in prop::collection::vec(any::<u64>(), 1..8)) {
        let expected = entries.iter().fold(!0u64, |acc, &e| acc & e);
        let all_present = entries.iter().all(|&e| e & PRESENT != 0);
        prop_assert_eq!(effective_flags(&entries), if all_present { Some(expected) } else { None });
    }

    /// Явное отсутствие `PRESENT` на любом уровне делает весь путь непокрытым,
    /// даже если лист выглядит полностью валидным.
    #[test]
    fn missing_present_kills_the_path(
        before in prop::collection::vec(any::<u64>(), 0..4),
        after in prop::collection::vec(any::<u64>(), 0..4),
        missing in any::<u64>().prop_map(|v| v & !PRESENT),
    ) {
        let mut path = before;
        path.push(missing);
        path.extend(after);
        prop_assert_eq!(effective_flags(&path), None);
    }

    /// Добавление присутствующей записи может только сузить набор прав —
    /// никогда не выдать бит, которого не было выше по пути.
    #[test]
    fn adding_a_level_never_widens_rights(
        path in prop::collection::vec(any::<u64>(), 1..6),
        extra in any::<u64>().prop_map(|v| v | PRESENT),
    ) {
        let mut extended = path.clone();
        extended.push(extra);
        if let (Some(short), Some(long)) = (effective_flags(&path), effective_flags(&extended)) {
            prop_assert_eq!(short & long, long);
        }
    }
}
