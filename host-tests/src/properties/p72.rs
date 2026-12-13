// Feature: hybrid IPC stage S4 (`src/ipc/pin.rs`), property P72.
//
// План захвата решает три вещи, ошибка в которых видна только в QEMU и только
// как порча чужой памяти: какие страницы клиента охвачены, сколько байт в
// каждой из них и можно ли её отобразить серверу с запрошенными правами.
// Свойство фиксирует инварианты, на которых стоит эффектный `capture_user`:
// страницы разбивают диапазон без дыр и наложений, head/tail не выходят за
// страницу, bounce нужен ровно частичным страницам, а политика никогда не
// разрешает запись в COW/read-only/huge/чужой лист.

use proptest::prelude::*;

use crate::ipc_pin::{
    page_policy, pins_frame, CaptureAccess, CaptureError, LeafFacts, PinPlan, PAGE_SIZE,
    USER_ADDR_MAX,
};

fn leaf_facts() -> impl Strategy<Value = LeafFacts> {
    (
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(present, user, writable, huge, cow, ro, shared, mmio)| LeafFacts {
                present,
                user,
                writable,
                huge,
                cow,
                ro,
                shared,
                mmio,
            },
        )
}

fn access() -> impl Strategy<Value = CaptureAccess> {
    any::<bool>().prop_map(|w| if w { CaptureAccess::Write } else { CaptureAccess::Read })
}

proptest! {
    /// Страницы плана разбивают диапазон: сумма байт равна длине, каждая
    /// страница последовательна, смещение и длина не выходят за 4 КиБ.
    #[test]
    fn plan_partitions_the_range(start in 0u64..USER_ADDR_MAX, len in 1u64..(1 << 22)) {
        let Some(end) = start.checked_add(len) else { return Ok(()) };
        if end > USER_ADDR_MAX { return Ok(()); }
        let plan = PinPlan::new(start, len).unwrap().unwrap();
        let expected_pages = (end - 1) / PAGE_SIZE - start / PAGE_SIZE + 1;
        prop_assert_eq!(plan.pages, expected_pages);
        prop_assert_eq!(plan.end(), end);
        let mut sum = 0u64;
        for i in 0..plan.pages {
            let va = plan.page_va(i);
            prop_assert_eq!(va, plan.first_page + i * PAGE_SIZE);
            prop_assert_eq!(va & (PAGE_SIZE - 1), 0);
            let off = plan.page_offset(i);
            let n = plan.bytes_in_page(i);
            prop_assert!(off < PAGE_SIZE);
            prop_assert!(off + n <= PAGE_SIZE);
            prop_assert!(n > 0);
            sum += n;
            if plan.pages > 1 {
                prop_assert_eq!(plan.needs_bounce(i), n < PAGE_SIZE);
            }
        }
        prop_assert_eq!(sum, len);
        prop_assert_eq!(plan.bytes_in_page(plan.pages), 0);
        prop_assert!(!plan.needs_bounce(plan.pages));
    }

    /// Отказ ровно для диапазонов, которые отвергает `check_user_range`:
    /// граница user/kernel, переполнение и выход за неё. Пустой диапазон — Ok(None).
    #[test]
    fn out_of_range_is_refused(start in any::<u64>(), len in any::<u64>()) {
        let bad = len != 0
            && (start >= USER_ADDR_MAX
                || start
                    .checked_add(len)
                    .is_none_or(|end| end > USER_ADDR_MAX));
        let got = PinPlan::new(start, len);
        prop_assert_eq!(got.is_err(), bad);
        if len == 0 {
            prop_assert_eq!(got, Ok(None));
        }
        if bad {
            prop_assert_eq!(got, Err(CaptureError::Efault));
        }
    }

    /// Политика не пропускает отсутствующий/непользовательский/huge лист,
    /// частичный MMIO и запись в COW/RO/read-only; чтение всегда read-only.
    #[test]
    fn policy_never_allows_a_bad_leaf(
        facts in leaf_facts(),
        access in access(),
        partial in any::<bool>(),
    ) {
        let got = page_policy(facts, access, partial);
        if !facts.present || !facts.user {
            prop_assert_eq!(got, Err(CaptureError::Efault));
            return Ok(());
        }
        if facts.huge {
            prop_assert_eq!(got, Err(CaptureError::Einval));
            return Ok(());
        }
        if facts.mmio && partial {
            prop_assert_eq!(got, Err(CaptureError::Einval));
            return Ok(());
        }
        match (access, got) {
            (CaptureAccess::Read, Ok(map)) => {
                prop_assert!(!map.writable);
                prop_assert_eq!(map.mmio, facts.mmio);
            }
            (CaptureAccess::Write, Ok(map)) => {
                prop_assert!(facts.writable && !facts.cow && !facts.ro);
                prop_assert!(map.writable);
                prop_assert_eq!(map.mmio, facts.mmio);
            }
            (CaptureAccess::Write, Err(e)) => {
                prop_assert_eq!(e, CaptureError::Eacces);
                prop_assert!(!facts.writable || facts.cow || facts.ro);
            }
            (CaptureAccess::Read, Err(_)) => prop_assert!(false, "read refused after present checks"),
        }
        prop_assert_eq!(pins_frame(facts), !facts.mmio);
    }
}
