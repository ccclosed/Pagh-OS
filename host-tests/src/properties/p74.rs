// Feature: hybrid IPC stage S4 (`src/memory/pin_table.rs`), property P74.
//
// Пинн держит кадр клиента живым, пока сервер его отображает. Ошибка в учёте
// двух видов: освободить кадр под живым отображением (use-after-free,
// сервер читает чужую переаллокацию) или никогда не освободить после
// последнего release (утечка на каждом IPC-вызове). Свойство гоняет
// произвольную последовательность acquire/defer_free/release против модели
// «владельцы + запрошено освобождение» и требует ровно одного освобождения,
// когда владельцев не осталось.

use proptest::prelude::*;

use crate::pin_table::PinTable;

const FRAMES: usize = 4;

proptest! {
    #[test]
    fn pin_lifecycle_matches_owner_model(
        ops in prop::collection::vec((0u8..3, 0u8..FRAMES as u8), 0..80),
    ) {
        let mut t = PinTable::new();
        let mut owners = [0u32; FRAMES];
        let mut pending = [false; FRAMES];

        for (op, f) in ops {
            let f = f as usize;
            match op {
                0 => {
                    t.acquire(f as u64);
                    owners[f] += 1;
                }
                1 => {
                    let deferred = t.defer_free(f as u64);
                    prop_assert_eq!(deferred, owners[f] > 0);
                    if deferred {
                        pending[f] = true;
                    }
                }
                _ => {
                    let expect_free = owners[f] == 1 && pending[f];
                    if owners[f] > 0 {
                        owners[f] -= 1;
                    }
                    let freed = t.release(f as u64);
                    // Никогда не освобождать, пока остались владельцы.
                    prop_assert!(!freed || owners[f] == 0);
                    if expect_free {
                        prop_assert!(freed, "last pin with a pending free must free");
                        pending[f] = false;
                    }
                    if owners[f] > 0 {
                        prop_assert!(!freed);
                    }
                }
            }
            prop_assert_eq!(t.refs(f as u64), owners[f]);
            prop_assert_eq!(t.is_pinned(f as u64), owners[f] > 0);
        }
        // После всех релизов таблица пуста.
        for f in 0..FRAMES {
            while owners[f] > 0 {
                owners[f] -= 1;
                let _ = t.release(f as u64);
            }
            prop_assert_eq!(t.refs(f as u64), 0);
        }
        prop_assert_eq!(t.tracked(), 0);
    }

    /// Освобождение кадра, который никто не пиннил, не откладывается и
    /// разрешается вызывающему (обычный путь PMM).
    #[test]
    fn untracked_frame_is_not_deferred(frame in any::<u64>()) {
        let mut t = PinTable::new();
        prop_assert!(!t.defer_free(frame));
        prop_assert!(!t.is_pinned(frame));
        prop_assert!(t.release(frame));
    }
}
