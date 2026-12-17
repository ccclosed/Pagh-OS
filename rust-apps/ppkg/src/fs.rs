//! Descriptor-relative filesystem access. Every traversed directory is opened
//! with O_NOFOLLOW; package members never select an absolute kernel pathname.
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub struct Dir(File);

fn cstr(bytes: &[u8]) -> io::Result<CString> {
    CString::new(bytes).map_err(|_| invalid("NUL in path"))
}
pub fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn result_fd(fd: libc::c_int) -> io::Result<File> {
    if fd < 0 {
        Err(io::Error::last_os_error())
    }
    // SAFETY: successful open/openat returned a new owned descriptor.
    else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}
impl Dir {
    pub fn open(path: &Path) -> io::Result<Self> {
        let name = cstr(path.as_os_str().as_bytes())?;
        // SAFETY: name is a live NUL-terminated string; no variadic mode needed.
        result_fd(unsafe {
            libc::open(
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        })
        .map(Self)
    }
    pub fn child(&self, name: &str, create: bool) -> io::Result<Self> {
        let name = component(name)?;
        if create {
            // SAFETY: self owns the base fd and name is a single component.
            let rc = unsafe { libc::mkdirat(self.0.as_raw_fd(), name.as_ptr(), 0o755) };
            if rc != 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EEXIST) {
                return Err(io::Error::last_os_error());
            }
        }
        // SAFETY: the base remains open; no symlink is followed.
        result_fd(unsafe {
            libc::openat(
                self.0.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        })
        .map(Self)
    }
    pub fn clone_dir(&self) -> io::Result<Self> {
        self.0.try_clone().map(Self)
    }
    pub fn parent(&self, relative: &str, create: bool) -> io::Result<(Self, String)> {
        let mut pieces = relative.split('/').peekable();
        let mut directory = self.clone_dir()?;
        while let Some(piece) = pieces.next() {
            component(piece)?;
            if pieces.peek().is_none() {
                return Ok((directory, piece.to_owned()));
            }
            directory = directory.child(piece, create)?;
        }
        Err(invalid("empty path"))
    }
    pub fn read_link(&self, name: &str) -> io::Result<String> {
        let name = component(name)?;
        let mut bytes = vec![0; 4096];
        // SAFETY: writable buffer has bytes.len() bytes, name and fd are live.
        let n = unsafe {
            libc::readlinkat(
                self.0.as_raw_fd(),
                name.as_ptr(),
                bytes.as_mut_ptr().cast(),
                bytes.len(),
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        if n as usize == bytes.len() {
            return Err(invalid("symlink target too long"));
        }
        bytes.truncate(n as usize);
        String::from_utf8(bytes).map_err(|_| invalid("non-UTF8 symlink"))
    }
    pub fn open_file(&self, name: &str, flags: i32, mode: u32) -> io::Result<File> {
        let name = component(name)?;
        // SAFETY: valid single component and fd; mode is supplied for O_CREAT.
        result_fd(unsafe {
            libc::openat(
                self.0.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                mode as libc::mode_t,
            )
        })
    }
    pub fn remove(&self, name: &str) -> io::Result<()> {
        let name = component(name)?;
        // SAFETY: unlinkat operates on a single entry of the owned directory.
        if unsafe { libc::unlinkat(self.0.as_raw_fd(), name.as_ptr(), 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    pub fn symlink(&self, name: &str, target: &str) -> io::Result<()> {
        let name = component(name)?;
        let target = cstr(target.as_bytes())?;
        // SAFETY: link target is stored verbatim; both C strings are live.
        if unsafe { libc::symlinkat(target.as_ptr(), self.0.as_raw_fd(), name.as_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    pub fn hardlink(&self, name: &str, source: &Dir, source_name: &str) -> io::Result<()> {
        let name = component(name)?;
        let source_name = component(source_name)?;
        // SAFETY: both descriptors are owned and both paths are single components.
        if unsafe {
            libc::linkat(
                source.0.as_raw_fd(),
                source_name.as_ptr(),
                self.0.as_raw_fd(),
                name.as_ptr(),
                0,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    pub fn read(&self, name: &str, max: usize) -> io::Result<Vec<u8>> {
        let file = self.open_file(name, libc::O_RDONLY, 0)?;
        if !file.metadata()?.is_file() {
            return Err(invalid("state is not a regular file"));
        }
        let mut bytes = Vec::new();
        file.take(max as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > max {
            return Err(invalid("state file exceeds limit"));
        }
        Ok(bytes)
    }
    pub fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        // Readers hold the same transaction lock. Remove before create so a
        // pre-existing hardlink cannot redirect writes into another file.
        match self.remove(name) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let mut file =
            self.open_file(name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o600)?;
        file.write_all(bytes)?;
        file.sync_all()
    }
    pub fn sync(&self) -> io::Result<()> {
        self.0.sync_all()
    }
}
fn component(name: &str) -> io::Result<CString> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(invalid("not a single path component"));
    }
    cstr(name.as_bytes())
}
