// Feature: hybrid IPC stage S3 (`src/task/space.rs` + `CompatState.pml4`),
// property P71.
//
// Адресное пространство клиента публикуется в `CompatState` ради будущего
// `capture_user`: сервер ищет PML4 по pid и ходит по нему, не переключая CR3.
// Ошибка здесь не падает сразу. Нулевой или невыровненный «PML4» уводит обход в
// физический ноль и возвращает мусорные права; унаследованный от родителя слот
// заставляет пиннинг работать с чужим пространством, а выход одного процесса
// сносит таблицы другого. Поэтому свойство фиксирует ровно ту политику, которую
// исполняют `compat::compat_pml4`, `fork_current_compat`,
// `clone_current_compat` и `exec_linux_image`.

use proptest::prelude::*;

use crate::space::{execed, forked, published, thread_shared, PML4_ALIGN};

/// Ненулевые выровненные физические адреса (реальный PMM выдаёт только такие
/// кадры под PML4).
fn aligned_frame() -> impl Strategy<Value = u64> {
    (1u64..=(1 << 40) / PML4_ALIGN).prop_map(|n| n * PML4_ALIGN)
}

proptest! {
    /// Публикация пропускает ровно ненулевые адреса, кратные размеру страницы,
    /// и не меняет значение.
    #[test]
    fn publication_is_nonzero_page_aligned(raw in any::<u64>()) {
        let expected = raw != 0 && raw % PML4_ALIGN == 0;
        prop_assert_eq!(published(raw).is_some(), expected);
        if let Some(phys) = published(raw) {
            prop_assert_eq!(phys, raw);
        }
    }

    /// fork никогда не оставляет ребёнку родительский PML4: свежий слот
    /// публикуется, только если он действительно другой.
    #[test]
    fn fork_never_aliases_the_parent(parent in any::<u64>(), fresh in aligned_frame()) {
        prop_assert_eq!(forked(parent, fresh), (fresh != parent).then_some(fresh));
    }

    /// exec заменяет слот новым PML4 образа и отвергает совпадение со старым.
    #[test]
    fn exec_replaces_the_old_space(old in any::<u64>(), fresh in aligned_frame()) {
        prop_assert_eq!(execed(old, fresh), (fresh != old).then_some(fresh));
    }

    /// Ни один переход не публикует ноль или невыровненный адрес.
    #[test]
    fn transitions_never_publish_junk(old in any::<u64>(), fresh in any::<u64>()) {
        for slot in [forked(old, fresh), execed(old, fresh)] {
            if let Some(phys) = slot {
                prop_assert_eq!(published(phys), Some(phys));
            }
        }
    }

    /// `CLONE_VM`-поток делит ровно активный PML4 создателя. Неопубликованный
    /// родитель (синтетическое состояние тестов) остаётся неопубликованным,
    /// невыровненный или чужой активный адрес — отказ.
    #[test]
    fn thread_shares_only_the_active_space(parent in any::<u64>(), active in any::<u64>()) {
        let expected = if parent == 0 {
            Some(0)
        } else if published(parent) == Some(active) {
            Some(parent)
        } else {
            None
        };
        prop_assert_eq!(thread_shared(parent, active), expected);
    }
}
