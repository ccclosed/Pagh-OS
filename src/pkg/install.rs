//! Чистая нормализация установочных путей и host-тестируемая модель установки
//! R10.7/R10.8 (только regular files, skip-unsafe, last-writer-wins).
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
    SkipUnsafe,
}

/// Why the planner refused a member (F-x86n-1, F-r2-vfs-1).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum UnsafeKind {
    /// The member path descends through a symlink this archive creates.
    MemberBelowSymlink,
    /// The hard link's **target** path descends through such a symlink: resolving
    HardlinkTargetBelowSymlink,
    /// The hard link's target is itself a symlink this archive creates (or another
    HardlinkAliasesSymlink,
}

/// One member the planner refuses because its path would be materialized through
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct UnsafeMember {
    /// The refused root-relative path: a member path, or (see
    pub path: String,
    /// The archive path of the symlink the refused path would descend through (or,
    pub link: String,
    /// Which construct the planner refused.
    pub kind: UnsafeKind,
}

/// Does `path` descend through one of the root-relative `links`?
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
/// `usr/lib/evil`. Pure and panic-free.
pub fn descends_through(path: &str, dir: &str) -> bool {
    !dir.is_empty()
        && path.len() > dir.len()
        && path.starts_with(dir)
        && path.as_bytes().get(dir.len()) == Some(&b'/')
}

/// Normalize an archived tar path to a safe, root-relative path (R10.1, R10.8).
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
    Symlink { path: String, target: String },
    /// Create a hard link. `target` is a root-relative path that must exist when
    Hardlink { path: String, target: String },
}

/// One operation of the **metadata-only** plan used by the streaming installer
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum MetaOp {
    /// Create (or replace) a regular file; its content arrives in pass 2.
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
#[derive(Debug, PartialEq, Eq, Clone, Default)]
pub struct MetaPlan {
    /// Operations in execution order (files/symlinks in archive order, then hard
    pub ops: Vec<MetaOp>,
    /// Hard links whose target the archive does not create (see
    pub deferred: Vec<String>,
    /// Hard links in an unbreakable cycle (see [`InstallPlan::unresolved`]).
    pub unresolved: Vec<String>,
    /// Members refused for the F-x86n-1/F-r2-vfs-1 constructs; a non-empty list
    pub unsafe_members: Vec<UnsafeMember>,
    /// Members whose path escapes the install root (R10.8).
    pub skipped_unsafe: usize,
    /// Link members with an empty target.
    pub skipped_empty_target: usize,
    /// Members of a kind the installer does not create.
    pub skipped_other: usize,
}

/// The member view the planner needs, implemented by both the eager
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
/// относительной in-root ссылке. Пакет A оставлял `x/evil -> ../etc`, пакет B
/// ссылки (их не было), резолвер шёл по «pre-existing» ссылке и материализовал
pub const PROVISIONED_INSTALL_LINKS: &[(&str, &str)] = &[("lib64", "usr/lib64")];

/// Можно ли развернуть pre-existing ссылку `path` с целью `target`?
/// `path` — нормализованный root-relative путь самой ссылки (без ведущего `/`),
pub fn is_provisioned_in_root_link(path: &str, target: &str) -> bool {
    PROVISIONED_INSTALL_LINKS
        .iter()
        .any(|(link, link_target)| *link == path && *link_target == target)
}

/// What an archive's members mean for the installer, computed purely so the
/// ordering rules can be property-tested on the host (issue #18, `docs/EXT2-LINKS.md`
#[derive(Debug, PartialEq, Eq, Clone, Default)]
pub struct InstallPlan<'a> {
    /// Operations in execution order: regular files and symlinks in archive
    pub ops: Vec<InstallOp<'a>>,
    /// Hard links whose target is **not** provided by this archive: the target has
    pub deferred: Vec<String>,
    /// Hard links that reference each other in a cycle inside this archive and so
    pub unresolved: Vec<String>,
    /// Members dropped because an ancestor component of their path is a symlink
    pub unsafe_members: Vec<UnsafeMember>,
    /// Members dropped because their path escapes the install root (R10.8).
    pub skipped_unsafe: usize,
    /// Link members with an empty target: creating them would be meaningless.
    pub skipped_empty_target: usize,
    /// Members of a kind this installer does not create (device, fifo, ...).
    pub skipped_other: usize,
}

/// Turn tar members into the ordered operations a faithful install performs.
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
        let raw = entry.plan_path();
        // Debian archives commonly include a metadata-only `./` directory.
        // It creates no entry and must not be confused with a path escaping the
        // root. Only dots/separators qualify; `..` remains unsafe below.
        if entry.plan_kind() == TarType::Directory
            && !raw.is_empty()
            && raw.split('/').all(|part| part.is_empty() || part == ".")
        {
            plan.skipped_other += 1;
            continue;
        }
        let path = match normalize_entry_path(&raw) {
            NormPath::Keep(p) => p,
            NormPath::SkipUnsafe => {
                plan.skipped_unsafe += 1;
                continue;
            }
        };
        // A member below a symlink this archive creates would be materialized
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
                created.push(path);
            }
            TarType::Hardlink => {
                if entry.plan_link_target().is_empty() {
                    plan.skipped_empty_target += 1;
                    continue;
                }
                // Tar stores the target as the *archive* path of the first
                match normalize_entry_path(entry.plan_link_target()) {
                    NormPath::Keep(t) => {
                        // The hard-link target is resolved on the installed tree;
                        if let Some(link) = symlink_ancestor(&t, &own_links) {
                            plan.unsafe_members.push(UnsafeMember {
                                path: t,
                                link: String::from(link),
                                kind: UnsafeKind::HardlinkTargetBelowSymlink,
                            });
                            continue;
                        }
                        // F-r2-vfs-1: `t` is a symlink this archive creates (or an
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
    //   * otherwise the target must already exist in the filesystem (a member of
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
