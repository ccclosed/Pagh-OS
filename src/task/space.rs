//! Чистая политика адресного пространства `Compat_Process` (гибридный IPC, S3).

/// Выравнивание физического адреса PML4: одна страница 4 КиБ.
pub const PML4_ALIGN: u64 = 4096;

/// Опубликовать физический адрес PML4, если он годится в адресное пространство.
/// выдаёт кадры выровненными). Читатель обязан ответить отказом, а не
pub const fn published(phys: u64) -> Option<u64> {
    if phys != 0 && phys & (PML4_ALIGN - 1) == 0 {
        Some(phys)
    } else {
        None
    }
}

/// Слот адресного пространства после `fork(2)`.
/// Ребёнок обязан получить СВЕЖИЙ PML4: [`crate::memory::vmm::fork_user_space_cow`]
pub fn forked(parent: u64, fresh: u64) -> Option<u64> {
    replaced(parent, fresh)
}

/// Слот адресного пространства после успешного `execve(2)`.
/// (`CLONE_VM`), поэтому публикация обязана заменить слот, а не дополнить его.
pub fn execed(old: u64, fresh: u64) -> Option<u64> {
    replaced(old, fresh)
}

fn replaced(old: u64, fresh: u64) -> Option<u64> {
    let fresh = published(fresh)?;
    if fresh == old {
        return None;
    }
    Some(fresh)
}

/// Слот адресного пространства после `clone(CLONE_VM | CLONE_THREAD)`.
/// поэтому `active` обязан совпасть с уже опубликованным родительским адресом.
pub fn thread_shared(parent: u64, active: u64) -> Option<u64> {
    if parent == 0 {
        return Some(0);
    }
    let parent = published(parent)?;
    if active == parent {
        Some(parent)
    } else {
        None
    }
}
