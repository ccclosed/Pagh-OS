//! Repository verification and install orchestration run entirely in this process.
use crate::fs::{invalid, Dir};
use crate::install_fs::StreamingInstall;
use crate::progress::Progress;
use crate::progress_model::{Phase, ProgressMode};
use pagh_pkg_core::{
    apt_index::{PackageIndex, PackageIndexBuilder, StanzaParser},
    apt_resolve,
    deb::{self, Compression},
    install::plan_install_meta,
    mirror, openpgp,
    openpgp_crypto::sha256,
    release_file::{self, DateField, Release},
    tar,
};
use std::collections::BTreeSet;
use std::io::{self, Write};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const MAX_SNAPSHOT: usize = pagh_http::MAX_BODY + 2 * 1024 * 1024;
const SNAPSHOT: &str = "repository-v1.bin";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub host: String,
    pub base: String,
    pub port: u16,
    pub tls: bool,
    pub suite: String,
    pub component: String,
    pub arch: String,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            host: "deb.debian.org".into(),
            base: "/debian".into(),
            port: 443,
            tls: true,
            suite: "stable".into(),
            component: "main".into(),
            arch: "amd64".into(),
        }
    }
}
impl Config {
    pub fn load(state: &Dir) -> Result<Self> {
        let bytes = match state.read("config-v1", 4096) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        let text = std::str::from_utf8(&bytes)?;
        let fields: Vec<&str> = text.lines().collect();
        if fields.len() != 8 || fields[0] != "PPKG-CONFIG-1" {
            return Err(invalid("bad ppkg configuration").into());
        }
        let cfg = Self {
            host: fields[1].into(),
            base: fields[2].into(),
            port: fields[3].parse()?,
            tls: match fields[4] {
                "https" => true,
                "http" => false,
                _ => return Err(invalid("bad URL scheme").into()),
            },
            suite: fields[5].into(),
            component: fields[6].into(),
            arch: fields[7].into(),
        };
        cfg.validate()?;
        Ok(cfg)
    }
    pub fn save(&self, state: &Dir) -> Result<()> {
        self.validate()?;
        state.write(
            "config-v1",
            format!(
                "PPKG-CONFIG-1\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
                self.host,
                self.base,
                self.port,
                if self.tls { "https" } else { "http" },
                self.suite,
                self.component,
                self.arch
            )
            .as_bytes(),
        )?;
        Ok(())
    }
    pub fn set_mirror(&mut self, host: &str, base: Option<&str>) -> Result<()> {
        let spec = mirror::parse_mirror_arg(host);
        self.host = spec.host.into();
        if let Some(tls) = spec.tls {
            self.tls = tls;
            self.port = if tls { 443 } else { 80 };
        }
        if let Some(port) = spec.port {
            self.port = port;
        }
        if let Some(base) = base {
            self.base = base.trim_end_matches('/').into();
        }
        self.validate()
    }
    fn validate(&self) -> Result<()> {
        let token = |s: &str| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        };
        if !token(&self.suite)
            || !token(&self.component)
            || !token(&self.arch)
            || self.host.is_empty()
            || self.port == 0
            || self.host.bytes().any(|b| b <= 32 || b >= 127 || b == b'/')
            || (!self.base.is_empty() && !self.base.starts_with('/'))
            || self.base.bytes().any(|b| b <= 32 || b == 127)
        {
            return Err(invalid("invalid repository configuration").into());
        }
        Ok(())
    }
    fn fetch(&self, path: &str) -> std::result::Result<Vec<u8>, pagh_http::FetchError> {
        pagh_http::get(&self.host, self.port, path, self.tls)
    }
}

pub fn state_dir(root: &Dir) -> io::Result<Dir> {
    root.child("var", true)?
        .child("lib", true)?
        .child("ppkg", true)
}
pub struct Lock<'a>(&'a Dir);
impl<'a> Lock<'a> {
    pub fn acquire(state: &'a Dir) -> io::Result<Self> {
        let mut file = state.open_file(
            "transaction.lock",
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )?;
        let lock = Self(state);
        writeln!(file, "{}", std::process::id())?;
        file.sync_all()?;
        Ok(lock)
    }
}
impl Drop for Lock<'_> {
    fn drop(&mut self) {
        let _ = self.0.remove("transaction.lock");
    }
}
pub fn invalidate(state: &Dir) -> io::Result<()> {
    match state.remove(SNAPSHOT) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}
fn keys() -> &'static [openpgp::PinnedKey] {
    #[cfg(feature = "test-repo")]
    {
        &pagh_pkg_core::openpgp_test_keys::TEST_TRUST_ANCHORS
    }
    #[cfg(not(feature = "test-repo"))]
    {
        &pagh_pkg_core::openpgp_keys::DEBIAN_KEYRING
    }
}
fn now() -> Result<i64> {
    let value = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let value = i64::try_from(value)?;
    if value < openpgp::CLOCK_FLOOR {
        return Err(invalid("system clock is unset").into());
    }
    Ok(value)
}
fn signature_error(e: openpgp::OpenPgpError) -> Box<dyn std::error::Error> {
    let (stage, cause) = e.diagnostic();
    invalid(&format!("verify FAIL stage={stage} cause={cause}")).into()
}
fn signed_text(signature: &[u8], text: &[u8], clearsigned: bool, time: i64) -> Result<Vec<u8>> {
    if clearsigned {
        let (body, _) =
            openpgp::verify_clearsigned(keys(), signature, time).map_err(signature_error)?;
        Ok(body.text.to_vec())
    } else {
        openpgp::verify_detached(keys(), signature, text, time).map_err(signature_error)?;
        Ok(text.to_vec())
    }
}
fn policy(cfg: &Config, release: &Release, time: i64) -> Result<()> {
    if release.truncated
        || !release.matches_suite(&cfg.suite)
        || (!release.architectures.is_empty()
            && !release
                .architectures
                .iter()
                .any(|a| a == &cfg.arch || a == "all"))
    {
        return Err(invalid("signed Release does not describe this repository").into());
    }
    match release.date {
        DateField::Malformed => return Err(invalid("unreadable Release Date").into()),
        DateField::Parsed(date) if date > time + openpgp::MAX_SKEW => {
            return Err(invalid("Release is from the future").into())
        }
        _ => {}
    }
    match release.valid_until {
        DateField::Malformed => return Err(invalid("unreadable Valid-Until").into()),
        DateField::Parsed(date) if time > date => return Err(invalid("Release has expired").into()),
        _ => {}
    }
    Ok(())
}
fn verify(bytes: &[u8], size: u64, digest: &[u8; 32], stage: &str) -> Result<()> {
    if bytes.len() as u64 != size {
        return Err(invalid(&format!("verify FAIL stage={stage} cause=SizeMismatch")).into());
    }
    if sha256(bytes) != *digest {
        return Err(invalid(&format!("verify FAIL stage={stage} cause=HashMismatch")).into());
    }
    Ok(())
}
fn parse_index(bytes: &[u8], compression: Compression) -> Result<PackageIndex> {
    let mut parser = StanzaParser::new();
    let mut builder = PackageIndexBuilder::new();
    deb::decompress_stream(bytes, compression, deb::MAX_INDEX_STREAM_BYTES, |chunk| {
        parser.push_view(chunk, &mut builder);
        Ok(())
    })
    .map_err(|e| invalid(&format!("index decompression failed: {e:?}")))?;
    parser.finish_view(&mut builder);
    Ok(PackageIndex::from_builder(builder))
}

/// Persist original signed metadata and the exact compressed index. Each later
/// invocation re-verifies the chain, including expiry and the index digest.
pub fn update(cfg: &Config, state: &Dir) -> Result<usize> {
    invalidate(state)?;
    let time = now()?;
    let base = format!("{}/dists/{}", cfg.base, cfg.suite);
    let (signature, text, clearsigned) = match cfg.fetch(&format!("{base}/InRelease")) {
        Ok(bytes) => (bytes, Vec::new(), true),
        Err(pagh_http::FetchError::Status(404)) => (
            cfg.fetch(&format!("{base}/Release.gpg"))?,
            cfg.fetch(&format!("{base}/Release"))?,
            false,
        ),
        Err(e) => return Err(e.into()),
    };
    if signature.len() > 1024 * 1024 || text.len() > 1024 * 1024 {
        return Err(invalid("oversized repository signature").into());
    }
    let verified = signed_text(&signature, &text, clearsigned, time)?;
    let release = release_file::parse_release(&verified);
    policy(cfg, &release, time)?;
    let dir = format!("{}/binary-{}", cfg.component, cfg.arch);
    for (suffix, compression) in [
        (".gz", Compression::Gzip),
        (".xz", Compression::Xz),
        ("", Compression::None),
    ] {
        let relative = format!("{dir}/Packages{suffix}");
        let Some(entry) = release.sha256_for(&relative) else {
            continue;
        };
        let bytes = match cfg.fetch(&format!("{base}/{relative}")) {
            Ok(bytes) => bytes,
            Err(pagh_http::FetchError::Status(404)) => continue,
            Err(e) => return Err(e.into()),
        };
        verify(&bytes, entry.size, &entry.sha256, "index")?;
        let index = parse_index(&bytes, compression)?;
        let snapshot = pack(&[
            if clearsigned { b"clear" } else { b"detached" },
            relative.as_bytes(),
            &signature,
            &text,
            &bytes,
        ]);
        if snapshot.len() > MAX_SNAPSHOT {
            return Err(invalid("repository snapshot exceeds limit").into());
        }
        state.write(SNAPSHOT, &snapshot)?;
        println!(
            "ppkg: verify OK release={} index={relative}",
            if clearsigned {
                "InRelease"
            } else {
                "Release.gpg"
            }
        );
        println!("ppkg: index ready - {} packages", index.len());
        return Ok(index.len());
    }
    Err(invalid("no usable Packages entry in signed Release").into())
}
fn pack(parts: &[&[u8]]) -> Vec<u8> {
    let mut bytes = b"PPKG-SNAPSHOT-1\n".to_vec();
    for part in parts {
        bytes.extend_from_slice(&(part.len() as u64).to_le_bytes());
        bytes.extend_from_slice(part);
    }
    bytes
}
fn unpack(mut bytes: &[u8]) -> Result<Vec<&[u8]>> {
    bytes = bytes
        .strip_prefix(b"PPKG-SNAPSHOT-1\n")
        .ok_or_else(|| invalid("bad snapshot magic"))?;
    let mut parts = Vec::new();
    for _ in 0..5 {
        let length = bytes
            .get(..8)
            .ok_or_else(|| invalid("truncated snapshot"))?;
        let n = usize::try_from(u64::from_le_bytes(length.try_into()?))?;
        bytes = &bytes[8..];
        parts.push(
            bytes
                .get(..n)
                .ok_or_else(|| invalid("truncated snapshot"))?,
        );
        bytes = &bytes[n..];
    }
    if !bytes.is_empty() {
        return Err(invalid("trailing snapshot data").into());
    }
    Ok(parts)
}
pub fn load_index(cfg: &Config, state: &Dir) -> Result<PackageIndex> {
    let bytes = state.read(SNAPSHOT, MAX_SNAPSHOT).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            invalid("no package index; run ppkg update first")
        } else {
            e
        }
    })?;
    let p = unpack(&bytes)?;
    let clearsigned = match p[0] {
        b"clear" => true,
        b"detached" => false,
        _ => return Err(invalid("bad metadata encoding").into()),
    };
    let time = now()?;
    let text = signed_text(p[2], p[3], clearsigned, time)?;
    let release = release_file::parse_release(&text);
    policy(cfg, &release, time)?;
    let relative = std::str::from_utf8(p[1])?;
    let dir = format!("{}/binary-{}/Packages", cfg.component, cfg.arch);
    let compression = if relative == format!("{dir}.gz") {
        Compression::Gzip
    } else if relative == format!("{dir}.xz") {
        Compression::Xz
    } else if relative == dir {
        Compression::None
    } else {
        return Err(invalid("snapshot architecture/component mismatch").into());
    };
    let entry = release
        .sha256_for(relative)
        .ok_or_else(|| invalid("snapshot index is not in Release"))?;
    verify(p[4], entry.size, &entry.sha256, "index")?;
    parse_index(p[4], compression)
}

pub fn install(
    cfg: &Config,
    state: &Dir,
    root: &Dir,
    names: &[String],
    quiet: bool,
    mode: ProgressMode,
) -> Result<()> {
    let index = load_index(cfg, state)?;
    let installed = match state.read("installed-v1", 4 * 1024 * 1024) {
        Ok(bytes) => String::from_utf8(bytes)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let mut already: BTreeSet<String> = installed.lines().map(str::to_owned).collect();
    let mut planned = already.clone();
    let mut targets = Vec::new();
    for name in names {
        let resolved = apt_resolve::resolve_install(&index, name, &planned)
            .map_err(|e| invalid(&format!("resolve failed: {e:?}")))?;
        for target in resolved {
            if planned.insert(target.clone()) {
                targets.push(target);
            }
        }
    }
    let packages = targets
        .iter()
        .map(|name| {
            let size = index.get(name).map_or(0, |record| record.size());
            (name.clone(), size)
        })
        .collect::<Vec<_>>();
    let mut progress = Progress::new(mode, quiet, &packages);
    for target in targets {
        let record = index
            .get(&target)
            .ok_or_else(|| invalid("resolved package missing"))?;
        let digest = record
            .sha256()
            .ok_or_else(|| invalid("package has no signed SHA256"))?;
        let filename = record.filename();
        if filename.is_empty()
            || filename.starts_with('/')
            || filename.split('/').any(|s| s == "..")
        {
            return Err(invalid("invalid package Filename").into());
        }
        if !quiet {
            println!("ppkg: Download {target} ({} bytes)", record.size());
        }
        progress.phase(&target, Phase::Download);
        let bytes = cfg.fetch(&format!("{}/{}", cfg.base, filename))?;
        progress.phase(&target, Phase::Verify);
        verify(&bytes, record.size(), &digest, "deb")?;
        progress.phase(&target, Phase::Unpack);
        let files = unpack_deb(&bytes, root, &mut |done, total| {
            progress.unpack(&target, done, total);
        })?;
        already.insert(target.clone());
        state.write(
            "installed-v1",
            (already.iter().cloned().collect::<Vec<_>>().join("\n") + "\n").as_bytes(),
        )?;
        progress.complete(&target, files);
    }
    Ok(())
}
fn unpack_deb(bytes: &[u8], root: &Dir, pulse: &mut dyn FnMut(u64, u64)) -> Result<usize> {
    let members = deb::parse_ar(bytes).map_err(|e| invalid(&format!("invalid deb: {e:?}")))?;
    let package =
        deb::locate_members(&members).map_err(|e| invalid(&format!("invalid deb: {e:?}")))?;
    let compression = deb::compression_of(package.data.name)
        .map_err(|e| invalid(&format!("compression: {e:?}")))?;
    struct Metadata<'a>(Vec<tar::TarMeta>, &'a mut dyn FnMut(u64, u64));
    impl tar::TarVisitor for Metadata<'_> {
        fn on_entry(&mut self, meta: &tar::TarMeta) -> std::result::Result<(), tar::TarError> {
            self.0.push(meta.clone());
            Ok(())
        }
        fn on_data(&mut self, _: &[u8]) -> std::result::Result<(), tar::TarError> {
            (self.1)(0, 0);
            Ok(())
        }
    }
    let mut metadata = Metadata(Vec::new(), pulse);
    walk_tar(package.data.data, compression, &mut metadata)?;
    let total = metadata.0.iter().map(|m| m.size).sum();
    let plan = plan_install_meta(&metadata.0);
    let mut install = StreamingInstall::prepare_in(&plan, root)?;
    struct Writer<'a> {
        install: &'a mut StreamingInstall,
        error: Option<io::Error>,
        done: u64,
        total: u64,
        pulse: &'a mut dyn FnMut(u64, u64),
    }
    impl tar::TarVisitor for Writer<'_> {
        fn on_entry(&mut self, meta: &tar::TarMeta) -> std::result::Result<(), tar::TarError> {
            self.install.accept_entry(meta).map_err(|e| {
                self.error = Some(e);
                tar::TarError::VisitorFailure
            })
        }
        fn on_data(&mut self, bytes: &[u8]) -> std::result::Result<(), tar::TarError> {
            self.done += bytes.len() as u64;
            (self.pulse)(self.done, self.total);
            self.install.accept_chunk(bytes).map_err(|e| {
                self.error = Some(e);
                tar::TarError::VisitorFailure
            })
        }
    }
    let mut writer = Writer {
        install: &mut install,
        error: None,
        done: 0,
        total,
        pulse,
    };
    let walked = walk_tar(package.data.data, compression, &mut writer);
    if let Some(error) = writer.error {
        return Err(error.into());
    }
    walked?;
    Ok(install.finish()?)
}
fn walk_tar(
    data: &[u8],
    compression: Compression,
    visitor: &mut impl tar::TarVisitor,
) -> Result<()> {
    let mut walker = tar::TarWalker::new();
    deb::decompress_stream(data, compression, deb::MAX_DECOMPRESSED, |chunk| {
        walker
            .push(chunk, visitor)
            .map_err(|_| deb::DebError::DecompressFailed)
    })
    .map_err(|e| invalid(&format!("archive decode failed: {e:?}")))?;
    walker
        .finish(visitor)
        .map_err(|e| invalid(&format!("truncated archive: {e:?}")))?;
    Ok(())
}
