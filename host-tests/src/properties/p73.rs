// Feature: hybrid IPC stage S4 (`src/ipc/window.rs`), property P73.
//
// Окно IPC выдаёт серверу VA под временные маппинги клиентских страниц.
// Модель здесь постраничная: та же последовательность alloc/free прогоняется
// против битовой карты, и аллокатор обязан совпасть с ней по first-fit,
// выравниванию и занятым байтам. Отдельно проверяется, что двойное
// освобождение и освобождение поверх свободной дыры отвергаются без порчи
// состояния.

use proptest::prelude::*;

use crate::ipc_window::RangeAllocator;

const PAGE: u64 = 4096;
const BASE: u64 = 0x7F00_0000_0000;

proptest! {
    /// Последовательность alloc/free совпадает с постраничной моделью:
    /// first-fit, без наложений, с корректным учётом занятых байт.
    #[test]
    fn alloc_free_matches_a_page_model(
        npages in 1usize..24,
        ops in prop::collection::vec((0u8..2, 0u8..24), 0..60),
    ) {
        let end = BASE + npages as u64 * PAGE;
        let mut a = RangeAllocator::new(BASE, end).unwrap();
        let mut model = vec![false; npages];
        let mut handed: Vec<(usize, usize)> = Vec::new();

        for (op, x) in ops {
            match op {
                0 => {
                    let n = (x as usize % npages) + 1;
                    let expected = (0..=npages - n)
                        .find(|&i| (i..i + n).all(|p| !model[p]));
                    let got = a.alloc(n as u64 * PAGE, PAGE);
                    prop_assert_eq!(got, expected.map(|i| BASE + i as u64 * PAGE));
                    if let Some(i) = expected {
                        for p in i..i + n {
                            model[p] = true;
                        }
                        handed.push((i, n));
                    }
                }
                _ => {
                    if !handed.is_empty() {
                        let idx = x as usize % handed.len();
                        let (i, n) = handed.remove(idx);
                        prop_assert!(a.free(BASE + i as u64 * PAGE, n as u64 * PAGE));
                        for p in i..i + n {
                            model[p] = false;
                        }
                    }
                }
            }
            let used = model.iter().filter(|&&b| b).count() as u64;
            prop_assert_eq!(a.used_bytes(), used * PAGE);
        }

        for (i, n) in handed {
            prop_assert!(a.free(BASE + i as u64 * PAGE, n as u64 * PAGE));
        }
        prop_assert!(a.is_empty());
        prop_assert_eq!(a.used_bytes(), 0);
    }

    /// Выравнивание соблюдается, а при нехватке дыры аллокация отказывает.
    #[test]
    fn alignment_and_exhaustion(
        pages in 1u64..16,
        align_pages in prop_oneof![Just(1u64), Just(2), Just(4), Just(8)],
    ) {
        let end = BASE + pages * PAGE;
        let mut a = RangeAllocator::new(BASE, end).unwrap();
        let align = align_pages * PAGE;
        let mut allocated = Vec::new();
        while let Some(va) = a.alloc(PAGE, align) {
            prop_assert_eq!(va % align, 0);
            prop_assert!(va >= BASE && va + PAGE <= end);
            allocated.push(va);
        }
        // BASE выровнен на 8 страниц: одностраничные выдачи встают на 0, align,
        // 2*align, ... — не больше ceil(pages/align_pages).
        prop_assert!(allocated.len() as u64 <= pages.div_ceil(align_pages));
        // Освобождение всего возвращает окно в исходное состояние.
        for va in allocated {
            prop_assert!(a.free(va, PAGE));
        }
        prop_assert!(a.is_empty());
    }

    /// Двойное освобождение и освобождение поверх уже свободной дыры
    /// отвергаются, не меняя раскладку.
    #[test]
    fn double_free_is_refused(n in 1u64..8) {
        let end = BASE + n * PAGE;
        let mut a = RangeAllocator::new(BASE, end).unwrap();
        let va = a.alloc(PAGE, PAGE).unwrap();
        prop_assert!(a.free(va, PAGE));
        let used_before = a.used_bytes();
        prop_assert!(!a.free(va, PAGE));
        prop_assert_eq!(a.used_bytes(), used_before);
        // Пересечение с уже свободной частью диапазона тоже отвергается.
        prop_assert!(!a.free(BASE, n * PAGE / 2 + PAGE));
    }

    /// Выдача не пересекается ни с одной свободной дырой и всегда внутри окна.
    #[test]
    fn allocations_stay_inside_the_window(
        ops in prop::collection::vec((0u8..3, 0u8..100), 0..40),
    ) {
        let mut a = RangeAllocator::new(BASE, BASE + 64 * PAGE).unwrap();
        let mut live: Vec<(u64, u64)> = Vec::new();
        for (op, x) in ops {
            if op == 0 {
                let n = (x as u64 % 8) + 1;
                if let Some(va) = a.alloc(n * PAGE, PAGE) {
                    prop_assert!(va >= BASE && va + n * PAGE <= BASE + 64 * PAGE);
                    for &(s, l) in &live {
                        prop_assert!(va + n * PAGE <= s || s + l <= va);
                    }
                    live.push((va, n * PAGE));
                }
            } else if !live.is_empty() {
                let i = x as usize % live.len();
                let (va, len) = live.remove(i);
                prop_assert!(a.free(va, len));
            }
        }
        for (va, len) in live {
            prop_assert!(a.free(va, len));
        }
        prop_assert!(a.is_empty());
    }
}
