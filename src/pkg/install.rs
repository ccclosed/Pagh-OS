//! Чистая нормализация установочных путей и host-тестируемая модель установки
//! (компонент дизайна 10, `Package_Installer`).
//!
//! Модуль выносит *семантику выбора* пакетного инсталлятора в чистую логику
//! `core` + `alloc` (R11.6), чтобы тот же исходник проверялся на хосте property-
//! тестом P26 и одинаково компилировался `#![no_std]`-ядром. Эффектная ext2-
//! установка (`install_data_tar`) подключается отдельно и переиспользует
//! [`normalize_entry_path`] отсюда.
//!
//! [`normalize_entry_path`] превращает путь из tar-архива либо в безопасный
//! root-relative путь, либо в вердикт `SkipUnsafe` для записей, которые вышли бы за
//! установочный корень через `..` (R10.1, R10.8). [`install_model`] — *чистая*
//! модель эффектной установки: она сводит срез записей [`TarEntry`] в карту
//! `path -> content`, которую дала бы честная установка, фиксируя R10.5/R10.6/
//! R10.7/R10.8 (только regular files, skip-unsafe, last-writer-wins).
//!
//! ## Межкрейтовый путь модуля
//!
//! [`TarEntry`]/[`TarType`] импортируются через `super::tar`, который разрешается в
//! ОБОИХ крейтах: в ядре модуль — `crate::pkg::install`, так что `super` — `crate::pkg`
//! (объявляющий `pub mod tar;`); в `host-tests` он включён в корень крейта как
//! `crate::install`, так что `super` — корень крейта (тоже объявляющий `pub mod tar;`).
//! Один исходник, два крейта, без шима.
#![allow(dead_code)]

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

use super::tar::{effective_path, TarEntry, TarType};

/// The outcome of normalizing an archived tar path against the installation root.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum NormPath {
    /// A safe, root-relative path (components joined with `/`).
    Keep(String),
    /// The entry must be skipped: its path escapes the root via `..`, or it
    /// normalizes to the empty path (R10.8).
    SkipUnsafe,
}

/// Why the planner refused a member (F-x86n-1, F-r2-vfs-1).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum UnsafeKind {
    /// The member path descends through a symlink this archive creates.
    MemberBelowSymlink,
    /// The hard link's **target** path descends through such a symlink: resolving
    /// it on the installed tree would traverse the link.
    HardlinkTargetBelowSymlink,
    /// The hard link's target is itself a symlink this archive creates (or another
    /// such alias): `link(2)` does not follow the final component, so the new name
    /// becomes a second name for the **symlink inode** (F-r2-vfs-1).
    HardlinkAliasesSymlink,
}

/// One member the planner refuses because its path would be materialized through
/// a symbolic link the same archive creates (F-x86n-1), or because it would create
/// a second name for such a link (F-r2-vfs-1).
///
/// A member written through a link the archive itself planted lands wherever that
/// link points, not where the member's path says: `./y -> /etc` followed by
/// `./y/autorun` used to write `/mnt/etc/autorun`, which the shell executes as
/// root at boot. The effectful installer refuses the **whole package** when this
/// list is non-empty, before it writes anything.
///
/// F-r2-vfs-1 (round-2 audit) is the same escape through an unmarked alias: a
/// hard link to an archive symlink (`./d/h -> ./d/y`) is a second directory entry
/// for the *link inode*, so `./d/h/autorun` was materialized at `../etc/autorun`
/// even though `d/h` was never a symlink member and `d/y` itself was never
/// traversed by name. The planner therefore tracks hard-link aliases as links
/// too, and refuses the alias member outright.
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct UnsafeMember {
    /// The refused root-relative path: a member path, or (see
    /// [`UnsafeKind::HardlinkTargetBelowSymlink`]) a hard link's target.
    pub path: String,
    /// The archive path of the symlink the refused path would descend through (or,
    /// for [`UnsafeKind::HardlinkAliasesSymlink`], the symlink/alias being linked).
    pub link: String,
    /// Which construct the planner refused.
    pub kind: UnsafeKind,
}

/// Does `path` descend through one of the root-relative `links`?
///
/// Only real path components are compared: `x/y` descends through `x`, never
/// through `xy`. The input is a normalized root-relative path (no `..`, no empty
/// components), so a plain ancestor scan is exact. Pure and panic-free.
pub fn symlink_ancestor<'a>(path: &str, links: &'a BTreeSet<String>) -> Option<&'a str> {
    let mut start = 0usize;
    while let Some(pos) = path[start..].find('/') {
        let end = start + pos;
        if let Some(link) = links.get(&path[..end]) {
            return Some(link.as_str());
        }
        start = end + 1;
    }
    None
}

/// Does the normalized root-relative `path` descend through the directory
/// `dir`? Component-exact: `usr/lib/evil2` does **not** descend through
/// `usr/lib/evil`. Pure and panic-free.
///
/// F-r3-vfs-1: when a planned symlink is materialized at a path other than its
/// archive spelling (a pre-existing in-root redirector is followed), a later
/// member spelled through the materialized path would traverse the link. The
/// effectful layer checks the planned members against that resolved spelling
/// with this predicate before writing anything.
pub fn descends_through(path: &str, dir: &str) -> bool {
    !dir.is_empty()
        && path.len() > dir.len()
        && path.starts_with(dir)
        && path.as_bytes().get(dir.len()) == Some(&b'/')
}

/// Normalize an archived tar path to a safe, root-relative path (R10.1, R10.8).
///
/// The archived path is first stripped of any leading `./` and `/` components,
/// repeatedly, so the result is interpreted relative to the installation root. The
/// remainder is split on `/`; empty and `.` components are dropped. Each `..`
/// component pops the most recent kept component; if a `..` would pop above the root
/// (the component stack is empty) the path escapes and the entry is rejected with
/// [`NormPath::SkipUnsafe`]. An empty result (e.g. `"."` or `"/"`) is likewise
/// [`NormPath::SkipUnsafe`]. Otherwise the kept components are rejoined with `/` and
/// returned as [`NormPath::Keep`]. Pure and panic-free.
pub fn normalize_entry_path(archived: &str) -> NormPath {
    // Strip leading "./" and "/" repeatedly so the path is root-relative.
    let mut s = archived;
    loop {
        if let Some(rest) = s.strip_prefix("./") {
            s = rest;
        } else if let Some(rest) = s.strip_prefix('/') {
            s = rest;
        } else {
            break;
        }
    }

    // Resolve components, rejecting any `..` that would escape above the root.
    let mut stack: Vec<&str> = Vec::new();
    for comp in s.split('/') {
        match comp {
            "" | "." => continue,
            ".." => {
                if stack.pop().is_none() {
                    // Escapes above the installation root.
                    return NormPath::SkipUnsafe;
                }
            }
            other => stack.push(other),
        }
    }

    if stack.is_empty() {
        return NormPath::SkipUnsafe;
    }

    // Rejoin the surviving components with '/'.
    let mut out = String::new();
    for (i, comp) in stack.iter().enumerate() {
        if i > 0 {
            out.push('/');
        }
        out.push_str(comp);
    }
    NormPath::Keep(out)
}

/// One planned install operation, in execution order (issue #18).
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum InstallOp<'a> {
    /// Create (or replace) a regular file with this content and mode.
    File {
        path: String,
        content: &'a [u8],
        mode: u32,
    },
    /// Create a symbolic link. `target` is the archive string **verbatim** — the
    /// extractor never normalizes or resolves it, so a link keeps working the way
    /// its author wrote it.
    Symlink { path: String, target: String },
    /// Create a hard link. `target` is a root-relative path that must exist when
    /// the operation runs (it may come from this archive or from an earlier
    /// package).
    Hardlink { path: String, target: String },
}

/// One operation of the **metadata-only** plan used by the streaming installer
/// (W1, apt-fast): everything [`InstallPlan`] carries except the file bytes.
///
/// The two-pass `.deb` install first decompresses `data.tar` once and collects
/// [`TarMeta`](super::tar::TarMeta) per member — with no content — plans over
/// those, and only then decompresses a second time, writing each regular file
/// as its bytes stream past. Resident memory is therefore bounded by the
/// metadata (paths, modes, link targets), not by the decompressed archive.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum MetaOp {
    /// Create (or replace) a regular file; its content arrives in pass 2.
    ///
    /// `member` is the source member's ordinal in the archive stream: pass 2
    /// matches the arriving [`TarMeta`](super::tar::TarMeta) by it, so only the
    /// members this plan accepted can ever be written.
    File {
        member: usize,
        path: String,
        mode: u32,
        size: u64,
    },
    /// Create a symbolic link; `target` is verbatim, as in [`InstallOp::Symlink`].
    Symlink {
        member: usize,
        path: String,
        target: String,
    },
    /// Create a hard link, as in [`InstallOp::Hardlink`]. Hard links carry no
    /// content, so they need no member ordinal; they run after the content pass.
    Hardlink { path: String, target: String },
}

impl MetaOp {
    /// The root-relative path this operation materializes.
    pub fn path(&self) -> &str {
        match self {
            MetaOp::File { path, .. }
            | MetaOp::Symlink { path, .. }
            | MetaOp::Hardlink { path, .. } => path,
        }
    }
}

/// [`InstallPlan`] without file contents: the pure planner's verdict over a
/// metadata stream, consumed by the effectful streaming installer.
#[derive(Debug, PartialEq, Eq, Clone, Default)]
pub struct MetaPlan {
    /// Operations in execution order (files/symlinks in archive order, then hard
    /// links in dependency order).
    pub ops: Vec<MetaOp>,
    /// Hard links whose target the archive does not create (see
    /// [`InstallPlan::deferred`]).
    pub deferred: Vec<String>,
    /// Hard links in an unbreakable cycle (see [`InstallPlan::unresolved`]).
    pub unresolved: Vec<String>,
    /// Members refused for the F-x86n-1/F-r2-vfs-1 constructs; a non-empty list
    /// makes the effectful installer refuse the whole package before any write.
    pub unsafe_members: Vec<UnsafeMember>,
    /// Members whose path escapes the install root (R10.8).
    pub skipped_unsafe: usize,
    /// Link members with an empty target.
    pub skipped_empty_target: usize,
    /// Members of a kind the installer does not create.
    pub skipped_other: usize,
}

/// The member view the planner needs, implemented by both the eager
/// [`TarEntry`](super::tar::TarEntry) (tests, in-memory callers) and the owned
/// [`TarMeta`](super::tar::TarMeta) (the streaming two-pass installer).
///
/// Sharing this trait keeps ONE implementation of the security-relevant planning
/// rules (F-x86n-1/F-r2-vfs-1/F-r3-vfs-1) behind both entry points, so the
/// metadata plan cannot drift from the plan the property tests exercise.
pub trait PlanMember {
    /// The member's effective root-relative path (`prefix` already joined).
    fn plan_path(&self) -> String;
    /// The member kind.
    fn plan_kind(&self) -> TarType;
    /// The permission bits.
    fn plan_mode(&self) -> u32;
    /// The declared content size.
    fn plan_size(&self) -> u64;
    /// The verbatim link target (empty for non-link members).
    fn plan_link_target(&self) -> &str;
}

impl PlanMember for TarEntry<'_> {
    fn plan_path(&self) -> String {
        effective_path(self)
    }
    fn plan_kind(&self) -> TarType {
        self.kind
    }
    fn plan_mode(&self) -> u32 {
        self.mode
    }
    fn plan_size(&self) -> u64 {
        self.size
    }
    fn plan_link_target(&self) -> &str {
        self.link_target
    }
}

impl PlanMember for super::tar::TarMeta {
    fn plan_path(&self) -> String {
        String::from(&self.path)
    }
    fn plan_kind(&self) -> TarType {
        self.kind
    }
    fn plan_mode(&self) -> u32 {
        self.mode
    }
    fn plan_size(&self) -> u64 {
        self.size
    }
    fn plan_link_target(&self) -> &str {
        &self.link_target
    }
}

/// One planner operation before its content type is attached.
#[derive(Debug, PartialEq, Eq, Clone)]
enum CoreOp<C> {
    File {
        member: usize,
        path: String,
        mode: u32,
        size: u64,
        content: C,
    },
    Symlink {
        member: usize,
        path: String,
        target: String,
    },
    Hardlink {
        path: String,
        target: String,
    },
}

/// The planner's output over a generic member list, before it is mapped onto
/// [`InstallPlan`] (content borrowed from the archive) or [`MetaPlan`]
/// (no content).
struct CorePlan<C> {
    ops: Vec<CoreOp<C>>,
    deferred: Vec<String>,
    unresolved: Vec<String>,
    unsafe_members: Vec<UnsafeMember>,
    skipped_unsafe: usize,
    skipped_empty_target: usize,
    skipped_other: usize,
}

/// Провижиненные ссылки установочного корня, которые эффектный резолвер имеет
/// право разворачивать, даже когда они созданы НЕ этим пакетом.
///
/// F-r4-vfs-1: `resolve_confined` раньше следовал любой существующей
/// относительной in-root ссылке. Пакет A оставлял `x/evil -> ../etc`, пакет B
/// писал `x/evil/autorun` — preflight пакета B видел только его собственные
/// ссылки (их не было), резолвер шёл по «pre-existing» ссылке и материализовал
/// `/etc/autorun`, который shell исполняет root'ом при следующей загрузке.
/// Поэтому теперь разворачиваются ТОЛЬКО перечисленные здесь пары.
///
/// Пара точная: проверять один путь мало — `lib64 -> etc` материализовал бы
/// член `lib64/autorun` в `/etc/autorun` при том же spelling. Документированный
/// случай — Debian usr-merge, который pagh поддерживает для поиска ELF-
/// интерпретатора (`/lib64/ld-linux-x86-64.so.2`).
pub const PROVISIONED_INSTALL_LINKS: &[(&str, &str)] = &[("lib64", "usr/lib64")];

/// Можно ли развернуть pre-existing ссылку `path` с целью `target`?
///
/// `path` — нормализованный root-relative путь самой ссылки (без ведущего `/`),
/// `target` — её сохранённая цель дословно. Разрешены только точные пары из
/// [`PROVISIONED_INSTALL_LINKS`]; всё остальное — `UnsafePath` до записи.
pub fn is_provisioned_in_root_link(path: &str, target: &str) -> bool {
    PROVISIONED_INSTALL_LINKS
        .iter()
        .any(|(link, link_target)| *link == path && *link_target == target)
}

/// What an archive's members mean for the installer, computed purely so the
/// ordering rules can be property-tested on the host (issue #18, `docs/EXT2-LINKS.md`
/// §5).
#[derive(Debug, PartialEq, Eq, Clone, Default)]
pub struct InstallPlan<'a> {
    /// Operations in execution order: regular files and symlinks in archive
    /// order, then hard links in dependency order.
    pub ops: Vec<InstallOp<'a>>,
    /// Hard links whose target is **not** provided by this archive: the target has
    /// to exist in the filesystem already (an earlier package, or a member the
    /// parser skipped). They are still emitted (last) for the effectful installer
    /// to try; anything left is reported and skipped, never copied.
    pub deferred: Vec<String>,
    /// Hard links that reference each other in a cycle inside this archive and so
    /// can never be created; skipped with one diagnostic each.
    pub unresolved: Vec<String>,
    /// Members dropped because an ancestor component of their path is a symlink
    /// **this archive** creates (F-x86n-1). They never reach [`InstallPlan::ops`];
    /// a non-empty list makes the effectful installer refuse the whole package.
    pub unsafe_members: Vec<UnsafeMember>,
    /// Members dropped because their path escapes the install root (R10.8).
    pub skipped_unsafe: usize,
    /// Link members with an empty target: creating them would be meaningless.
    pub skipped_empty_target: usize,
    /// Members of a kind this installer does not create (device, fifo, ...).
    pub skipped_other: usize,
}

/// Turn tar members into the ordered operations a faithful install performs.
///
/// This is the eager flavour ([`InstallPlan`] keeps a borrowed content slice per
/// file); it is the API the host property tests and the in-memory installer use.
/// [`plan_install_meta`] applies the exact same rules to a content-free metadata
/// list for the streaming two-pass install.
///
/// The rules (`docs/EXT2-LINKS.md` §5.6):
///
///   * only `Regular`, `Symlink` and `Hardlink` members produce operations;
///     directories are created implicitly as parents and other kinds are skipped;
///   * a **symlink** is planned where it appears — a dangling target is legal and
///     common (`alternatives`-style aliases), so nothing is deferred for it;
///   * a **hard link** needs its target to exist first, so hard links are planned
///     *after* every file and symlink and ordered among themselves by a fixpoint
///     over the paths this archive creates (chains `a -> b -> c` work);
///   * hard links that reference each other in a cycle, or that no member
///     provides, are collected in [`InstallPlan::unresolved`] /
///     [`InstallPlan::deferred`] instead of being silently turned into copies;
///   * paths escaping the root (`..`), and link members with an empty target, are
///     counted and dropped;
///   * a member (or hard-link target) whose **ancestor component is a symlink this
///     archive creates** is collected in [`InstallPlan::unsafe_members`] and
///     dropped: following that link would write wherever it points, not at the
///     planned path (F-x86n-1). The check is made against every symlink the
///     archive plans, regardless of archive order, because hard links execute
///     after all file/symlink operations;
///   * a **hard link whose target is such a symlink** is refused as well
///     ([`UnsafeKind::HardlinkAliasesSymlink`]): `link(2)` does not follow the
///     final component, so it would create a second name for the symlink inode —
///     an alias that no later name-based check would recognize (F-r2-vfs-1). The
///     equivalence closure is computed up front, so aliases of aliases and of
///     `..`-normalized targets are refused too.
///
/// Pure and allocation-bounded. The symlink-ancestry refusal deliberately
/// over-approximates: a pathological archive that both creates `x` as a directory
/// tree and later replaces `x` with a symlink is refused entirely instead of
/// relying on install order. Refusing a hard link to an archive symlink is
/// likewise deliberate: Debian package builders do not emit hard links for symlink
/// members, while the alias is exactly the primitive F-r2-vfs-1 needs.
pub fn plan_install<'a>(entries: &'a [TarEntry<'a>]) -> InstallPlan<'a> {
    let core = plan_core(entries, |entry| entry.content);
    InstallPlan {
        ops: core
            .ops
            .into_iter()
            .map(|op| match op {
                CoreOp::File {
                    path,
                    mode,
                    content,
                    ..
                } => InstallOp::File {
                    path,
                    content,
                    mode,
                },
                CoreOp::Symlink { path, target, .. } => InstallOp::Symlink { path, target },
                CoreOp::Hardlink { path, target } => InstallOp::Hardlink { path, target },
            })
            .collect(),
        deferred: core.deferred,
        unresolved: core.unresolved,
        unsafe_members: core.unsafe_members,
        skipped_unsafe: core.skipped_unsafe,
        skipped_empty_target: core.skipped_empty_target,
        skipped_other: core.skipped_other,
    }
}

/// Plan a **metadata-only** member list for the streaming two-pass installer.
///
/// Same rules and same result shape as [`plan_install`] minus the file bytes:
/// each `MetaOp::File` keeps the declared size instead of a content slice, so the
/// plan's resident size is the metadata (paths/modes/targets), not the archive.
/// Pass 2 feeds the actual bytes as they decompress; see
/// [`crate::pkg::install_fs::StreamingInstall`].
pub fn plan_install_meta(entries: &[super::tar::TarMeta]) -> MetaPlan {
    let core = plan_core(entries, |_| ());
    MetaPlan {
        ops: core
            .ops
            .into_iter()
            .map(|op| match op {
                CoreOp::File {
                    member,
                    path,
                    mode,
                    size,
                    ..
                } => MetaOp::File {
                    member,
                    path,
                    mode,
                    size,
                },
                CoreOp::Symlink {
                    member,
                    path,
                    target,
                } => MetaOp::Symlink {
                    member,
                    path,
                    target,
                },
                CoreOp::Hardlink { path, target } => MetaOp::Hardlink { path, target },
            })
            .collect(),
        deferred: core.deferred,
        unresolved: core.unresolved,
        unsafe_members: core.unsafe_members,
        skipped_unsafe: core.skipped_unsafe,
        skipped_empty_target: core.skipped_empty_target,
        skipped_other: core.skipped_other,
    }
}

/// The one implementation of the planning rules, shared by [`plan_install`] and
/// [`plan_install_meta`] (and therefore by every security test).
fn plan_core<'a, M, C>(entries: &'a [M], content_of: impl Fn(&'a M) -> C) -> CorePlan<C>
where
    M: PlanMember,
{
    let mut plan: CorePlan<C> = CorePlan {
        ops: Vec::new(),
        deferred: Vec::new(),
        unresolved: Vec::new(),
        unsafe_members: Vec::new(),
        skipped_unsafe: 0,
        skipped_empty_target: 0,
        skipped_other: 0,
    };
    // Paths this archive creates, used to order hard links.
    let mut created: Vec<String> = Vec::new();
    // Hard links still to be ordered: (member path, normalized target).
    let mut pending: Vec<(String, String)> = Vec::new();

    // F-x86n-1: the symlinks this archive plans to create, collected up front so a
    // member is judged against every link in the archive (hard links are executed
    // after all links, so archive order alone would miss `file x/y` + `link x`).
    let mut own_links: BTreeSet<String> = BTreeSet::new();
    for entry in entries {
        if entry.plan_kind() != TarType::Symlink || entry.plan_link_target().is_empty() {
            continue;
        }
        if let NormPath::Keep(p) = normalize_entry_path(&entry.plan_path()) {
            own_links.insert(p);
        }
    }

    // F-r2-vfs-1: a hard link whose target is one of those symlinks is a second
    // *name for the link inode*, so it is a link for every later ancestry check
    // too. The audit's construct is `./d/y -> ../etc`, `./d/h -> ./d/y`,
    // `./d/h/autorun -> ./d/pwn`: the planner used to see only `d/y` as a link,
    // accepted `d/h` as a harmless hard link and wrote the member named
    // `d/h/autorun` to `/mnt/etc/autorun`.
    //
    // Compute the equivalence closure up front because a hard link may alias
    // another alias (`h2 -> h1`, `h1 -> y`) and because the target may be written
    // with harmless `..` components. A single ordered pass would miss `h2` when it
    // appears before `h1` in the archive; the fixpoint terminates because it only
    // ever adds paths.
    let mut hardlink_pairs: Vec<(String, String)> = Vec::new();
    for entry in entries {
        if entry.plan_kind() != TarType::Hardlink || entry.plan_link_target().is_empty() {
            continue;
        }
        let NormPath::Keep(path) = normalize_entry_path(&entry.plan_path()) else {
            continue;
        };
        let NormPath::Keep(target) = normalize_entry_path(entry.plan_link_target()) else {
            continue;
        };
        hardlink_pairs.push((path, target));
    }
    loop {
        let mut changed = false;
        for (path, target) in hardlink_pairs.iter() {
            if own_links.contains(target) && own_links.insert(path.clone()) {
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    for (member, entry) in entries.iter().enumerate() {
        // Long paths arrive through the GNU `'L'` header or the ustar `prefix`
        // field; the member view exposes the joined effective path.
        let raw = entry.plan_path();
        let path = match normalize_entry_path(&raw) {
            NormPath::Keep(p) => p,
            NormPath::SkipUnsafe => {
                plan.skipped_unsafe += 1;
                continue;
            }
        };
        // A member below a symlink this archive creates would be materialized
        // through that link (F-x86n-1): refuse it here and let the effectful
        // installer refuse the whole package.
        if let Some(link) = symlink_ancestor(&path, &own_links) {
            plan.unsafe_members.push(UnsafeMember {
                path,
                link: String::from(link),
                kind: UnsafeKind::MemberBelowSymlink,
            });
            continue;
        }
        match entry.plan_kind() {
            TarType::Regular => {
                plan.ops.push(CoreOp::File {
                    member,
                    path: path.clone(),
                    mode: entry.plan_mode(),
                    size: entry.plan_size(),
                    content: content_of(entry),
                });
                created.push(path);
            }
            TarType::Symlink => {
                if entry.plan_link_target().is_empty() {
                    plan.skipped_empty_target += 1;
                    continue;
                }
                // Verbatim: no normalization, no existence check, no deferral.
                plan.ops.push(CoreOp::Symlink {
                    member,
                    path: path.clone(),
                    target: String::from(entry.plan_link_target()),
                });
                // A symlink is a directory entry too, so a hard link may reference
                // it (Linux `link(2)` does not follow the final component).
                created.push(path);
            }
            TarType::Hardlink => {
                if entry.plan_link_target().is_empty() {
                    plan.skipped_empty_target += 1;
                    continue;
                }
                // Tar stores the target as the *archive* path of the first
                // occurrence, so it is normalized like any other member path.
                match normalize_entry_path(entry.plan_link_target()) {
                    NormPath::Keep(t) => {
                        // The hard-link target is resolved on the installed tree;
                        // if it descends through a link this archive creates, the
                        // link would be materialized outside its planned path.
                        if let Some(link) = symlink_ancestor(&t, &own_links) {
                            plan.unsafe_members.push(UnsafeMember {
                                path: t,
                                link: String::from(link),
                                kind: UnsafeKind::HardlinkTargetBelowSymlink,
                            });
                            continue;
                        }
                        // F-r2-vfs-1: `t` is a symlink this archive creates (or an
                        // alias of one). Creating this hard link would make `path`
                        // a second name for the link inode, which the effectful
                        // resolver would then traverse as if it were the archive
                        // path. Refuse the alias member; the whole package is
                        // rejected atomically by the installer.
                        if own_links.contains(&t) {
                            plan.unsafe_members.push(UnsafeMember {
                                path,
                                link: t,
                                kind: UnsafeKind::HardlinkAliasesSymlink,
                            });
                            continue;
                        }
                        pending.push((path, t));
                    }
                    NormPath::SkipUnsafe => {
                        plan.skipped_unsafe += 1;
                        continue;
                    }
                }
            }
            TarType::Directory | TarType::Other => {
                plan.skipped_other += 1;
            }
        }
    }

    // Fixpoint over the pending hard links: emit one whose target already exists,
    // then treat its own path as created (so chains resolve). No progress in a
    // round means the rest form cycles.
    loop {
        let mut progressed = false;
        let mut remaining: Vec<(String, String)> = Vec::new();
        for (path, target) in pending {
            if created.iter().any(|c| *c == target) {
                created.push(path.clone());
                plan.ops.push(CoreOp::Hardlink { path, target });
                progressed = true;
            } else {
                remaining.push((path, target));
            }
        }
        pending = remaining;
        if !progressed {
            break;
        }
    }

    // Everything left references a path this archive does not create. Two cases:
    //
    //   * the target is another *pending hard link's* path — a cycle inside the
    //     archive (a -> b -> a): it can never be satisfied and is reported;
    //   * otherwise the target must already exist in the filesystem (a member of
    //     an earlier package), which only the effectful installer can decide, so
    //     the operation is emitted last and recorded as deferred.
    for (path, target) in pending.iter() {
        let in_cycle = pending
            .iter()
            .any(|(other, _)| other != path && *other == *target);
        if in_cycle {
            plan.unresolved.push(path.clone());
        } else {
            plan.deferred.push(path.clone());
        }
    }
    for (path, target) in pending {
        plan.ops.push(CoreOp::Hardlink { path, target });
    }
    plan
}

/// Pure model of the effectful package install (R10.5/R10.6/R10.7/R10.8).
///
/// Folds the tar entries into the `path -> content` map that a faithful install onto
/// a fresh filesystem root would produce, capturing the installer's *selection*
/// semantics without touching any real filesystem (the effectful ext2 install lives
/// in task 14.3):
///
///   * Only [`TarType::Regular`] entries are installed; directories and other entry
///     kinds are skipped (R10.6).
///   * Each path is normalized via [`normalize_entry_path`]; [`NormPath::SkipUnsafe`]
///     entries (escaping `..` or empty) are skipped (R10.8).
///   * Content is preserved byte-for-byte and keyed by the normalized path (R10.5).
///   * When several entries normalize to the same path, the LAST entry wins (R10.7),
///     because entries are processed in order and each insert overwrites the prior.
///
/// The resulting [`BTreeMap`] is the model filesystem property test P26 asserts over.
///
/// The model deliberately covers only the regular-file selection semantics: a
/// package that would be refused by the symlink-ancestry rule (F-x86n-1) has no
/// `path -> content` image at all, so this map describes member selection, not
/// whether [`plan_install`] accepts the archive. Pure and panic-free.
pub fn install_model<'a>(entries: &[TarEntry<'a>]) -> BTreeMap<String, Vec<u8>> {
    let mut model: BTreeMap<String, Vec<u8>> = BTreeMap::new();

    for entry in entries {
        // Only regular files are installed (R10.6).
        if entry.kind != TarType::Regular {
            continue;
        }
        // Skip entries whose normalized path escapes the root or is empty (R10.8).
        match normalize_entry_path(entry.path) {
            NormPath::Keep(path) => {
                // Last writer wins (R10.7); content preserved verbatim (R10.5).
                model.insert(path, entry.content.to_vec());
            }
            NormPath::SkipUnsafe => continue,
        }
    }

    model
}
