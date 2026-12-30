//! Execute the shared metadata plan using only descriptor-relative operations.
use crate::fs::{invalid, Dir};
use pagh_pkg_core::install::{is_provisioned_in_root_link, MetaOp, MetaPlan};
use pagh_pkg_core::tar::{TarMeta, TarType};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

pub type InstallError = io::Error;
struct Current {
    parent: Dir,
    name: String,
    file: File,
    expected: u64,
    written: u64,
    mode: u32,
    committed: bool,
}
impl Drop for Current {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.parent.remove(&self.name);
        }
    }
}
pub struct StreamingInstall {
    root: Dir,
    ops: BTreeMap<usize, MetaOp>,
    links: Vec<(String, String)>,
    current: Option<Current>,
    installed: usize,
    created_links: BTreeSet<String>,
}

impl StreamingInstall {
    pub fn prepare(plan: &MetaPlan, root: &Path) -> Result<Self, InstallError> {
        Self::prepare_in(plan, &Dir::open(root)?)
    }
    pub fn prepare_in(plan: &MetaPlan, root: &Dir) -> Result<Self, InstallError> {
        if !plan.unsafe_members.is_empty()
            || plan.skipped_unsafe != 0
            || plan.skipped_empty_target != 0
            || !plan.unresolved.is_empty()
        {
            return Err(invalid("unsafe package paths or unresolved hard links"));
        }
        let root = root.clone_dir()?;
        let mut ops = BTreeMap::new();
        let mut links = Vec::new();
        let mut planned_links = BTreeSet::new();
        let mut paths = Vec::new();
        // Preflight before the first mkdir/unlink/write. A single permitted
        // provisioned alias is resolved explicitly, never by the OS pathname walker.
        for op in &plan.ops {
            let path = canonical(&root, op.path())?;
            preflight(&root, &path)?;
            paths.push(path.clone());
            match op {
                MetaOp::File {
                    member, mode, size, ..
                } => {
                    ops.insert(
                        *member,
                        MetaOp::File {
                            member: *member,
                            path,
                            mode: *mode,
                            size: *size,
                        },
                    );
                }
                MetaOp::Symlink { member, target, .. } => {
                    planned_links.insert(path.clone());
                    ops.insert(
                        *member,
                        MetaOp::Symlink {
                            member: *member,
                            path,
                            target: target.clone(),
                        },
                    );
                }
                MetaOp::Hardlink { target, .. } => {
                    let target = canonical(&root, target)?;
                    preflight(&root, &target)?;
                    paths.push(target.clone());
                    links.push((path, target));
                }
            }
        }
        for path in &paths {
            if planned_links
                .iter()
                .any(|link| path.starts_with(&format!("{link}/")))
            {
                return Err(invalid(
                    "resolved package member descends through package symlink",
                ));
            }
        }
        for (_, target) in &links {
            if planned_links.contains(target) {
                return Err(invalid("hardlink aliases a symlink"));
            }
            match root.parent(target, false) {
                Ok((parent, leaf)) => match parent.read_link(&leaf) {
                    Ok(_) => return Err(invalid("hardlink target is a symlink")),
                    Err(e)
                        if e.raw_os_error() == Some(libc::EINVAL)
                            || e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                },
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(Self {
            root,
            ops,
            links,
            current: None,
            installed: 0,
            created_links: BTreeSet::new(),
        })
    }
    pub fn accept_entry(&mut self, meta: &TarMeta) -> Result<(), InstallError> {
        self.complete()?;
        let Some(op) = self.ops.get(&meta.index).cloned() else {
            return Ok(());
        };
        match op {
            MetaOp::File {
                path, mode, size, ..
            } if meta.kind == TarType::Regular => {
                let (parent, name) = self.root.parent(&path, true)?;
                remove_optional(&parent, &name)?;
                let file = parent.open_file(
                    &name,
                    libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
                    0o600,
                )?;
                self.current = Some(Current {
                    parent,
                    name,
                    file,
                    expected: size,
                    written: 0,
                    mode,
                    committed: false,
                });
            }
            MetaOp::Symlink { path, target, .. } if meta.kind == TarType::Symlink => {
                let (parent, name) = self.root.parent(&path, true)?;
                remove_optional(&parent, &name)?;
                parent.symlink(&name, &target)?;
                self.created_links.insert(path);
                self.installed += 1;
            }
            _ => return Err(invalid("archive changed between metadata and extraction")),
        }
        Ok(())
    }
    pub fn accept_chunk(&mut self, bytes: &[u8]) -> Result<(), InstallError> {
        if let Some(file) = self.current.as_mut() {
            if bytes.len() as u64 > file.expected - file.written {
                return Err(invalid("overlong member"));
            }
            // Record progress only after successful writes. Drop removes partial files.
            file.file.write_all(bytes)?;
            file.written += bytes.len() as u64;
        }
        Ok(())
    }
    fn complete(&mut self) -> Result<(), InstallError> {
        if let Some(mut file) = self.current.take() {
            if file.written != file.expected {
                return Err(invalid("truncated member"));
            }
            file.file
                .set_permissions(std::fs::Permissions::from_mode(file.mode & 0o7777))?;
            file.file.sync_all()?;
            file.committed = true;
            self.installed += 1;
        }
        Ok(())
    }
    pub fn finish(mut self) -> Result<usize, InstallError> {
        self.complete()?;
        let mut links = std::mem::take(&mut self.links);
        while !links.is_empty() {
            let before = links.len();
            let mut deferred = Vec::new();
            for (path, target) in links {
                if self.created_links.contains(&target) {
                    return Err(invalid("hardlink target is a symlink"));
                }
                let (source, source_name) = match self.root.parent(&target, false) {
                    Ok(value) => value,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        deferred.push((path, target));
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                // Check the source without following links, then verify the new
                // name refers to that same open inode after linkat.
                let file = match source.open_file(&source_name, libc::O_RDONLY, 0) {
                    Ok(file) => file,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        deferred.push((path, target));
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                if !file.metadata()?.is_file() {
                    return Err(invalid("hardlink target is not a regular file"));
                }
                let (parent, name) = self.root.parent(&path, true)?;
                remove_optional(&parent, &name)?;
                parent.hardlink(&name, &source, &source_name)?;
                let checked = (|| {
                    let destination = parent.open_file(&name, libc::O_RDONLY, 0)?;
                    let expected = file.metadata()?;
                    let actual = destination.metadata()?;
                    if (actual.dev(), actual.ino()) != (expected.dev(), expected.ino()) {
                        return Err(invalid("hardlink source changed during installation"));
                    }
                    Ok(())
                })();
                if let Err(error) = checked {
                    let _ = parent.remove(&name);
                    return Err(error);
                }
                self.installed += 1;
            }
            if deferred.len() == before {
                return Err(invalid("hardlink target missing"));
            }
            links = deferred;
        }
        self.root.sync()?;
        Ok(self.installed)
    }
}

fn remove_optional(dir: &Dir, name: &str) -> io::Result<()> {
    match dir.remove(name) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}
fn canonical(root: &Dir, path: &str) -> io::Result<String> {
    if path.starts_with("lib64/") {
        match root.read_link("lib64") {
            Ok(target) if is_provisioned_in_root_link("lib64", &target) => {
                return Ok(format!("{target}/{}", &path[6..]))
            }
            Ok(_) => return Err(invalid("unapproved pre-existing symlink")),
            Err(e)
                if e.kind() == io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(libc::EINVAL) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(path.to_owned())
}
fn preflight(root: &Dir, path: &str) -> io::Result<()> {
    match root.parent(path, false) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}
