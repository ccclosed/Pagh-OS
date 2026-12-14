//! Чистый host-тестируемый резолвер путей с симлинками.
//! ссылка следуется только если syscall этого просит, промежуточные — всегда.
//! Пересечённая ссылка вставляет цель **перед** оставшимися компонентами: для
//! на **каждом** компоненте, включая компоненты подставленной цели ссылки, а не
#![allow(dead_code)]

use alloc::string::String;
use alloc::vec::Vec;

/// Максимум симлинков, пересекаемых при резолве одного пути.
pub const SYMLOOP_MAX: u32 = 40;

/// Предел длины разросшегося пути за один резолв (дальше `ENAMETOOLONG`).
/// Каждая цель ссылки приходит с диска и может управляться атакующим, поэтому
/// список ожидания не должен расти без предела: иначе 40 целей по `PATH_MAX`
pub const MAX_EXPANDED_BYTES: usize = 4096;

/// Компоненты гостевых путей, резолвящиеся от корня VFS, а не перенаправляемые
pub const ROOT_KEEPING_COMPONENTS: [&str; 5] = ["mnt", "dev", "proc", "sys", "tmp"];

/// Резолвится ли абсолютный гостевой путь от корня VFS (а не под `/mnt`)?
pub fn guest_path_keeps_root(abs: &str) -> bool {
    let first = abs.trim_start_matches('/').split('/').next().unwrap_or("");
    ROOT_KEEPING_COMPONENTS.contains(&first) || is_usb_root(first)
}

fn is_usb_root(component: &str) -> bool {
    let Some(rest) = component.strip_prefix("usb") else {
        return false;
    };
    let (device, partition) = match rest.split_once('p') {
        Some((device, partition)) => (device, Some(partition)),
        None => (rest, None),
    };
    valid_decimal(device, true) && partition.map_or(true, |part| valid_decimal(part, false))
}

fn valid_decimal(value: &str, allow_zero: bool) -> bool {
    if value.is_empty()
        || !value.bytes().all(|byte| byte.is_ascii_digit())
        || (value.len() > 1 && value.starts_with('0'))
    {
        return false;
    }
    match value.parse::<u32>() {
        Ok(number) => number <= 999_999 && (allow_zero || number != 0),
        Err(_) => false,
    }
}

/// Почему путь не разрешился. Syscall-слой отображает это в `ENOENT`,
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum WalkError {
    /// Какой-то компонент не существует (включая висячую ссылку, по которой
    NotFound,
    /// Промежуточный компонент — не каталог.
    NotDir,
    /// Пересечено больше [`SYMLOOP_MAX`] ссылок.
    TooManyLinks,
    /// Разросшийся путь превысил [`MAX_EXPANDED_BYTES`].
    TooLong,
    /// Вызывающему нельзя искать в одном из каталогов пути (POSIX требует бит
    AccessDenied,
}

/// Цель симлинка в том виде, в каком её должен интерпретировать walker.
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct LinkTarget {
    /// Цель в пространстве walker. Абсолютная цель уже отображена в
    /// каталога, где лежит ссылка.
    pub path: String,
    /// True для абсолютной цели: обход начинается с корня дерева.
    pub absolute: bool,
}

/// Отображает цель ссылки (*гостевой* путь, хранимый на диске дословно) в
/// резолвятся от каталога ссылки). Голый `/` — корень гостя, то есть корень
/// `resolve_path` в слое сисколлов, поэтому ссылка на `/` и `statvfs("/")`
/// схлопывается: стек каталогов walker обязан его увидеть, поэтому `/a/link/..`
pub fn map_guest_target(target: &str) -> LinkTarget {
    if !target.starts_with('/') {
        return LinkTarget {
            path: String::from(target),
            absolute: false,
        };
    }
    if target == "/" {
        return LinkTarget {
            path: String::from("/mnt"),
            absolute: true,
        };
    }
    let path = if guest_path_keeps_root(target) {
        String::from(target)
    } else {
        let mut s = String::with_capacity(target.len() + 4);
        s.push_str("/mnt");
        s.push_str(target);
        s
    };
    LinkTarget {
        path,
        absolute: true,
    }
}

/// Режет путь на компоненты, выбрасывая пустые и `.` и сохраняя `..`
pub fn components(path: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for comp in path.split('/') {
        match comp {
            "" | "." => {}
            other => out.push(other),
        }
    }
    out
}

/// ФС глазами walker: непрозрачные хендлы узлов плюс три вопроса, нужные
pub trait LinkTree {
    /// Узел, с которого начинается резолв (корневой каталог дерева).
    fn root(&self) -> usize;
    /// Ищет `name` в каталоге `id`; `None`, если его нет.
    fn lookup(&mut self, id: usize, name: &str) -> Option<usize>;
    /// Является ли `id` каталогом?
    fn is_dir(&self, id: usize) -> bool;
    /// [`LinkTarget`], когда `id` — симлинк, иначе `None`. Ссылка с нечитаемой
    fn link_target(&self, id: usize) -> Option<LinkTarget>;

    /// Можно ли вызывающему искать (находить имя) в каталоге `id`?
    fn may_search(&self, _id: usize) -> bool {
        true
    }
}

/// Резолвит `path` в `tree` и возвращает id названного узла.
/// промежуточные ссылки следуются всегда.
pub fn resolve<T: LinkTree>(
    tree: &mut T,
    path: &str,
    follow_final: bool,
) -> Result<usize, WalkError> {
    let mut pending: Vec<String> = components(path).iter().map(|c| String::from(*c)).collect();
    pending.reverse(); // LIFO: следующий компонент — в конце.
    let mut expanded = path.len();
    let mut links: u32 = 0;
    let mut stack: Vec<usize> = alloc::vec![tree.root()];

    loop {
        let Some(comp) = pending.pop() else {
            // Путь израсходован: результат — текущий каталог ("/"
            return Ok(*stack.last().expect("the stack always holds the root"));
        };
        if comp == ".." {
            // Никогда выше корня: "/.." — это "/".
            if stack.len() > 1 {
                stack.pop();
            }
            continue;
        }
        let dir = *stack.last().expect("the stack always holds the root");
        // Право поиска проверяется на каталоге, в котором ищется компонент, то
        // переходом по ссылке.
        if !tree.may_search(dir) {
            return Err(WalkError::AccessDenied);
        }
        let child = tree.lookup(dir, &comp).ok_or(WalkError::NotFound)?;
        let is_last = pending.is_empty();

        if let Some(target) = tree.link_target(child) {
            if follow_final || !is_last {
                links += 1;
                if links > SYMLOOP_MAX {
                    return Err(WalkError::TooManyLinks);
                }
                if target.path.is_empty() {
                    // Ссылка с нечитаемой целью: `ENOENT`, а не молчаливый
                    // откат к узлу ссылки.
                    return Err(WalkError::NotFound);
                }
                expanded += target.path.len();
                if expanded > MAX_EXPANDED_BYTES {
                    return Err(WalkError::TooLong);
                }
                if target.absolute {
                    // Абсолютная цель начинает обход с корня: стек каталогов
                    // забывает, где была ссылка. Компоненты *pending* после
                    // ссылки сохраняются — `/a/link/..` обязан применить `..` к
                    stack.truncate(1);
                }
                // LIFO: компоненты цели расходуются раньше того, что шло после
                // ссылки.
                for c in components(&target.path).iter().rev() {
                    pending.push(String::from(*c));
                }
                continue;
            }
        }

        if !is_last && !tree.is_dir(child) {
            return Err(WalkError::NotDir);
        }
        stack.push(child);
    }
}
