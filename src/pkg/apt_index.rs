//! Чистый парсер индекса `Packages` бинарного Debian-репозитория и lookup-индекс
//! Парсер намеренно **устойчив и panic-free**: терпит CRLF или LF, continuation-
#![allow(dead_code)]

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::mem::size_of;

/// A range into a byte arena. Resolving it yields `&arena[off..off+len]`, which
/// # Invariants
///   approach 4 GiB, so `off`/`len` never overflow in practice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StrRef {
    /// Byte offset of the string's first byte within the arena.
    pub off: u32,
    /// Length of the string in bytes.
    pub len: u32,
}

impl StrRef {
    /// The canonical empty string: an absent/optional field. Independent of arena
    pub const EMPTY: StrRef = StrRef { off: 0, len: 0 };
}

/// A growable byte arena: a single `Vec<u8>` into which every package string is
#[derive(Clone, Debug, Default)]
pub struct Arena {
    bytes: Vec<u8>,
}

impl Arena {
    /// Create an empty arena.
    pub fn new() -> Self {
        Arena { bytes: Vec::new() }
    }

    /// Number of bytes currently held by the arena.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// True if the arena holds no bytes.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Intern `s`: append its bytes to the arena and return the [`StrRef`] range
    /// Does not panic under the documented invariants (the arena stays far below
    pub fn intern(&mut self, s: &str) -> StrRef {
        if s.is_empty() {
            return StrRef::EMPTY;
        }
        let off = self.bytes.len() as u32;
        self.bytes.extend_from_slice(s.as_bytes());
        let len = s.len() as u32;
        StrRef { off, len }
    }

    /// Resolve a [`StrRef`] back to its `&str`. Total and panic-free: an
    pub fn resolve(&self, r: StrRef) -> &str {
        let start = r.off as usize;
        let end = start.saturating_add(r.len as usize);
        match self.bytes.get(start..end) {
            Some(slice) => core::str::from_utf8(slice).unwrap_or(""),
            None => "",
        }
    }
}

/// One AND-group of a dependency expression. Within a group the alternatives are
#[derive(Clone, Debug)]
pub struct DepGroup {
    /// Bare package names, OR-ed together. Never empty for a group produced by
    pub alts: Vec<String>,
}

/// A single parsed package stanza from a `Packages` file.
#[derive(Clone, Debug)]
pub struct PkgRecord {
    /// `Package:` — the package name (required; a stanza without it is skipped).
    pub package: String,
    /// `Version:` — the version string verbatim (empty if absent).
    pub version: String,
    /// `Architecture:` — e.g. `amd64`, `all` (empty if absent).
    pub arch: String,
    /// `Filename:` — pool-relative path to the `.deb` (empty if absent).
    pub filename: String,
    /// Merged `Pre-Depends:` then `Depends:` AND-groups, in that order. See the
    pub depends: Vec<DepGroup>,
    /// `Provides:` — virtual package names this package provides (bare names).
    pub provides: Vec<String>,
    /// `Size:` — download size in bytes (0 if absent or unparseable).
    pub size: u64,
    /// `SHA256:` — the `.deb` digest the *signed* index declares, or `None` if
    pub sha256: Option<[u8; 32]>,
}

/// Parse a 64-hex-character `SHA256:` field value into its 32 octets.
/// no digest to verify against and must refuse the package rather than treat an
fn parse_sha256_hex(value: &str) -> Option<[u8; 32]> {
    let bytes = value.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        let hi = (bytes[2 * i] as char).to_digit(16)?;
        let lo = (bytes[2 * i + 1] as char).to_digit(16)?;
        *byte = ((hi << 4) | lo) as u8;
    }
    Some(out)
}

/// Strip a single dependency atom down to its bare package name by removing any
fn strip_atom(atom: &str) -> &str {
    // Cut everything from the first '(' (version constraint).
    let no_constraint = match atom.find('(') {
        Some(i) => &atom[..i],
        None => atom,
    };
    let trimmed = no_constraint.trim();
    // Cut a trailing arch qualifier after ':'.
    let no_qual = match trimmed.find(':') {
        Some(i) => &trimmed[..i],
        None => trimmed,
    };
    no_qual.trim()
}

/// Parse a `Depends:`/`Pre-Depends:` field value into AND-groups of OR-ed bare
pub fn parse_depends(value: &str) -> Vec<DepGroup> {
    let mut groups = Vec::new();
    for and_part in value.split(',') {
        let mut alts = Vec::new();
        for or_part in and_part.split('|') {
            let name = strip_atom(or_part);
            if !name.is_empty() {
                alts.push(name.to_string());
            }
        }
        if !alts.is_empty() {
            groups.push(DepGroup { alts });
        }
    }
    groups
}

/// Parse a `Provides:` field value into bare virtual package names. Commas
fn parse_provides(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in value.split(',') {
        let name = strip_atom(part);
        if !name.is_empty() {
            out.push(name.to_string());
        }
    }
    out
}

/// Which known field the parser's last `Key:` line selected. Continuation lines
#[derive(Clone, Copy, PartialEq, Eq)]
enum CurField {
    None,
    Package,
    Version,
    Arch,
    Filename,
    Depends,
    PreDepends,
    Provides,
    Size,
    Sha256,
}

/// Internal accumulator for a stanza being built line-by-line.
#[derive(Default)]
struct StanzaBuilder {
    package: String,
    version: String,
    arch: String,
    filename: String,
    depends: String,
    pre_depends: String,
    provides: String,
    size: String,
    sha256: String,
    /// Which known field the last `Key:` line selected (for continuation lines);
    cur: CurField,
    /// Whether any key line (known or unknown) set a field this stanza. Drives
    any: bool,
}

impl Default for CurField {
    fn default() -> Self {
        CurField::None
    }
}

impl StanzaBuilder {
    fn new() -> Self {
        Self::default()
    }

    /// Clear every slot for reuse on the next stanza. `String::clear` retains the
    fn clear(&mut self) {
        self.package.clear();
        self.version.clear();
        self.arch.clear();
        self.filename.clear();
        self.depends.clear();
        self.pre_depends.clear();
        self.provides.clear();
        self.size.clear();
        self.sha256.clear();
        self.cur = CurField::None;
        self.any = false;
    }

    fn is_empty(&self) -> bool {
        !self.any
    }

    /// True if this stanza carries a non-empty `Package` key. Mirrors the guard
    fn has_package(&self) -> bool {
        !self.package.trim().is_empty()
    }

    /// Map a known field selector to its slot, or `None` for an unknown key.
    fn slot_mut(&mut self, field: CurField) -> Option<&mut String> {
        match field {
            CurField::Package => Some(&mut self.package),
            CurField::Version => Some(&mut self.version),
            CurField::Arch => Some(&mut self.arch),
            CurField::Filename => Some(&mut self.filename),
            CurField::Depends => Some(&mut self.depends),
            CurField::PreDepends => Some(&mut self.pre_depends),
            CurField::Provides => Some(&mut self.provides),
            CurField::Size => Some(&mut self.size),
            CurField::Sha256 => Some(&mut self.sha256),
            CurField::None => None,
        }
    }

    /// Case-sensitive match of a trimmed key against the nine known field names.
    fn classify(key: &str) -> CurField {
        match key {
            "Package" => CurField::Package,
            "Version" => CurField::Version,
            "Architecture" => CurField::Arch,
            "Filename" => CurField::Filename,
            "Depends" => CurField::Depends,
            "Pre-Depends" => CurField::PreDepends,
            "Provides" => CurField::Provides,
            "Size" => CurField::Size,
            "SHA256" => CurField::Sha256,
            _ => CurField::None,
        }
    }

    /// Feed one logical line (already stripped of its trailing `\r`/`\n`).
    fn feed(&mut self, line: &str) {
        // Continuation line: starts with a space or tab. Append to the current
        if line.starts_with(' ') || line.starts_with('\t') {
            let cont = line.trim();
            if let Some(v) = self.slot_mut(self.cur) {
                if !cont.is_empty() {
                    if !v.is_empty() {
                        v.push(' ');
                    }
                    v.push_str(cont);
                }
            }
            // `cur == None` (no key yet, or last key unknown): ignore.
            return;
        }

        // A normal `Key: value` line.
        if let Some(colon) = line.find(':') {
            let key = line[..colon].trim();
            let value = line[colon + 1..].trim();
            if !key.is_empty() {
                // Any non-empty key (known or unknown) makes the stanza non-empty,
                self.any = true;
                let field = Self::classify(key);
                self.cur = field;
                if let Some(slot) = self.slot_mut(field) {
                    // Repeated key overwrites (last-wins, matching map insert).
                    slot.clear();
                    slot.push_str(value);
                }
                // Unknown key: `cur` is now `None`, so its continuations are
            }
        }
        // Lines without a colon and not a continuation are ignored.
    }

    /// Build a [`PkgRecord`] from the accumulated fields by borrowing `self`, or
    fn build_record(&self) -> Option<PkgRecord> {
        let package = self.package.trim().to_string();
        if package.is_empty() {
            return None;
        }

        let version = self.version.trim().to_string();
        let arch = self.arch.trim().to_string();
        let filename = self.filename.trim().to_string();

        // Merge Pre-Depends (first) and Depends.
        let mut depends = Vec::new();
        if !self.pre_depends.is_empty() {
            depends.extend(parse_depends(&self.pre_depends));
        }
        if !self.depends.is_empty() {
            depends.extend(parse_depends(&self.depends));
        }

        let provides = if self.provides.is_empty() {
            Vec::new()
        } else {
            parse_provides(&self.provides)
        };

        let size = self.size.trim().parse::<u64>().unwrap_or(0);
        let sha256 = parse_sha256_hex(self.sha256.trim());

        Some(PkgRecord {
            package,
            version,
            arch,
            filename,
            depends,
            provides,
            size,
            sha256,
        })
    }
}

/// One AND-group within a borrowed [`StanzaView`], yielding its OR-ed bare
pub struct DepGroupView<'a> {
    /// One AND-group's raw text (between two `,`), borrowed from the field value.
    and_part: &'a str,
}

impl<'a> DepGroupView<'a> {
    /// Lazily yield the bare OR-alternative names of this group. Empty atoms are
    pub fn alts(&self) -> impl Iterator<Item = &'a str> {
        self.and_part
            .split('|')
            .map(strip_atom)
            .filter(|s| !s.is_empty())
    }

    /// True if the group has no non-empty alternative (so it should be dropped,
    fn is_empty(&self) -> bool {
        self.alts().next().is_none()
    }
}

/// A borrowed, allocation-free view of one completed `Packages` stanza, handed to
pub struct StanzaView<'a> {
    builder: &'a StanzaBuilder,
}

impl<'a> StanzaView<'a> {
    /// Resolve a field to its trimmed value, or `""` if absent. Mirrors the
    fn field(&self, key: &str) -> &'a str {
        // `self.builder` is a `&'a StanzaBuilder`, so the borrow handed back lives
        let builder: &'a StanzaBuilder = self.builder;
        let slot = match StanzaBuilder::classify(key) {
            CurField::Package => &builder.package,
            CurField::Version => &builder.version,
            CurField::Arch => &builder.arch,
            CurField::Filename => &builder.filename,
            CurField::Depends => &builder.depends,
            CurField::PreDepends => &builder.pre_depends,
            CurField::Provides => &builder.provides,
            CurField::Size => &builder.size,
            CurField::Sha256 => &builder.sha256,
            // Unknown key: absent, like the old `fields.get(key) == None`.
            CurField::None => return "",
        };
        slot.trim()
    }

    /// `Package:` — the package name (non-empty for any emitted stanza).
    pub fn package(&self) -> &'a str {
        self.field("Package")
    }

    /// `Version:` verbatim (empty if absent).
    pub fn version(&self) -> &'a str {
        self.field("Version")
    }

    /// `Architecture:` (empty if absent).
    pub fn arch(&self) -> &'a str {
        self.field("Architecture")
    }

    /// `Filename:` pool-relative path (empty if absent).
    pub fn filename(&self) -> &'a str {
        self.field("Filename")
    }

    /// `Size:` in bytes (0 if absent or unparseable), matching [`build_record`].
    pub fn size(&self) -> u64 {
        self.field("Size").parse::<u64>().unwrap_or(0)
    }

    /// `SHA256:` — the declared `.deb` digest, or `None` if absent/malformed.
    pub fn sha256(&self) -> Option<[u8; 32]> {
        parse_sha256_hex(self.field("SHA256"))
    }

    /// Yield the merged `Pre-Depends:` then `Depends:` AND-groups (in that order,
    pub fn depends(&self) -> impl Iterator<Item = DepGroupView<'a>> {
        let pre = self.field("Pre-Depends");
        let dep = self.field("Depends");
        pre.split(',')
            .chain(dep.split(','))
            .map(|and_part| DepGroupView { and_part })
            .filter(|g| !g.is_empty())
    }

    /// Yield the bare `Provides:` virtual names, matching [`parse_provides`].
    pub fn provides(&self) -> impl Iterator<Item = &'a str> {
        self.field("Provides")
            .split(',')
            .map(strip_atom)
            .filter(|s| !s.is_empty())
    }
}

/// A sink that receives each completed stanza as a borrowed [`StanzaView`]. The
pub trait RecordSink {
    /// Consume one completed stanza. The `view` borrows the parser's transient
    fn emit(&mut self, view: &StanzaView<'_>);
}

/// What to do with a completed [`StanzaBuilder`] when the parser flushes a stanza.
trait StanzaConsumer {
    fn consume(&mut self, builder: &StanzaBuilder);
}

/// Adapts a `FnMut(PkgRecord)` emitter into a [`StanzaConsumer`] (the original
struct OwnedSink<'f, F: FnMut(PkgRecord)> {
    emit: &'f mut F,
}

impl<F: FnMut(PkgRecord)> StanzaConsumer for OwnedSink<'_, F> {
    fn consume(&mut self, builder: &StanzaBuilder) {
        if let Some(rec) = builder.build_record() {
            (self.emit)(rec);
        }
    }
}

/// Adapts a [`RecordSink`] into a [`StanzaConsumer`] (the borrowed-view path).
struct ViewSink<'s, S: RecordSink> {
    sink: &'s mut S,
}

impl<S: RecordSink> StanzaConsumer for ViewSink<'_, S> {
    fn consume(&mut self, builder: &StanzaBuilder) {
        if builder.has_package() {
            let view = StanzaView { builder };
            self.sink.emit(&view);
        }
    }
}

/// An **incremental**, streaming `Packages` stanza parser.
pub struct StanzaParser {
    /// Bytes of the current line not yet terminated by a `\n`.
    carry: Vec<u8>,
    /// The stanza currently being accumulated line by line.
    builder: StanzaBuilder,
}

impl Default for StanzaParser {
    fn default() -> Self {
        Self::new()
    }
}

impl StanzaParser {
    /// Create an empty streaming parser.
    pub fn new() -> Self {
        StanzaParser {
            carry: Vec::new(),
            builder: StanzaBuilder::new(),
        }
    }

    /// Feed one decompressed chunk. Every line completed by a `\n` within
    pub fn push(&mut self, bytes: &[u8], emit: &mut impl FnMut(PkgRecord)) {
        let mut consumer = OwnedSink { emit };
        self.push_with(bytes, &mut consumer);
    }

    /// Flush any trailing partial line and the final unterminated stanza. Mirrors
    pub fn finish(self, emit: &mut impl FnMut(PkgRecord)) {
        let mut consumer = OwnedSink { emit };
        self.finish_with(&mut consumer);
    }

    /// Streaming/borrowed-view counterpart of [`push`](Self::push): every
    pub fn push_view<S: RecordSink>(&mut self, bytes: &[u8], sink: &mut S) {
        let mut consumer = ViewSink { sink };
        self.push_with(bytes, &mut consumer);
    }

    /// Streaming/borrowed-view counterpart of [`finish`](Self::finish): flushes
    pub fn finish_view<S: RecordSink>(self, sink: &mut S) {
        let mut consumer = ViewSink { sink };
        self.finish_with(&mut consumer);
    }

    /// The shared, byte-exact chunk-splitting core. Generic over the
    fn push_with<C: StanzaConsumer>(&mut self, bytes: &[u8], consumer: &mut C) {
        let mut start = 0;
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\n' {
                if self.carry.is_empty() {
                    self.process_line(&bytes[start..i], consumer);
                } else {
                    self.carry.extend_from_slice(&bytes[start..i]);
                    let line = core::mem::take(&mut self.carry);
                    self.process_line(&line, consumer);
                }
                start = i + 1;
            }
            i += 1;
        }
        // Whatever follows the last newline becomes (part of) the next line.
        if start < bytes.len() {
            self.carry.extend_from_slice(&bytes[start..]);
        }
    }

    /// Shared finish core; see [`finish`](Self::finish)/[`finish_view`](Self::finish_view).
    fn finish_with<C: StanzaConsumer>(mut self, consumer: &mut C) {
        if !self.carry.is_empty() {
            let line = core::mem::take(&mut self.carry);
            self.process_line(&line, consumer);
        }
        if !self.builder.is_empty() {
            consumer.consume(&self.builder);
        }
    }

    /// Parse one logical line (the bytes between two `\n`, exclusive). Strips a
    fn process_line<C: StanzaConsumer>(&mut self, raw_line: &[u8], consumer: &mut C) {
        // Strip a single trailing '\r' to tolerate CRLF.
        let line_bytes = match raw_line.last() {
            Some(&b'\r') => &raw_line[..raw_line.len() - 1],
            _ => raw_line,
        };
        let decoded = String::from_utf8_lossy(line_bytes);
        let line: &str = &decoded;

        if line.is_empty() {
            // Blank line: stanza separator. Flush the current stanza (if any).
            if !self.builder.is_empty() {
                consumer.consume(&self.builder);
                self.builder.clear();
            }
            return;
        }

        self.builder.feed(line);
    }
}

/// Parse a whole `Packages` byte buffer into the list of records it contains, in
/// file order. Robust and panic-free: handles CRLF or LF, continuation lines,
pub fn parse_packages(text: &[u8]) -> Vec<PkgRecord> {
    let mut records = Vec::new();
    let mut parser = StanzaParser::new();
    parser.push(text, &mut |rec| records.push(rec));
    parser.finish(&mut |rec| records.push(rec));
    records
}

/// A single package record stored in the compact arena representation. Every
#[derive(Clone, Copy, Debug)]
pub struct PkgRecordC {
    /// `Package:` — the package name (interned; required).
    pub package: StrRef,
    /// `Version:` — interned verbatim (empty `StrRef` if absent).
    pub version: StrRef,
    /// `Architecture:` — interned (empty `StrRef` if absent).
    pub arch: StrRef,
    /// `Filename:` — interned pool-relative path (empty `StrRef` if absent).
    pub filename: StrRef,
    /// `Size:` — download size in bytes (0 if absent or unparseable).
    pub size: u64,
    /// `SHA256:` — declared `.deb` digest (`None` if absent or malformed).
    pub sha256: Option<[u8; 32]>,
    /// Start index of this record's dependency groups within `dep_groups`.
    pub dep_group_start: u32,
    /// Number of dependency groups belonging to this record.
    pub dep_group_len: u32,
    /// Start index of this record's provides names within `prov_refs`.
    pub prov_start: u32,
    /// Number of provides names belonging to this record.
    pub prov_len: u32,
}

/// One AND-group of a dependency expression in the compact representation: a
#[derive(Clone, Copy, Debug)]
pub struct DepGroupC {
    /// Start index of this group's alternatives within `dep_alts`.
    pub alt_start: u32,
    /// Number of OR-ed alternatives in this group.
    pub alt_len: u32,
}

/// A sorted `prov_sorted` entry: a provided (virtual) name and the record index
#[derive(Clone, Copy, Debug)]
pub struct ProvEntry {
    /// The provided (virtual) name, interned into the arena.
    pub name: StrRef,
    /// Index into `records` of the providing package.
    pub record: u32,
}

/// A queryable index over a set of packages, stored in the **compact arena
pub struct PackageIndex {
    /// All interned strings, concatenated. [`StrRef`]s address slices of this.
    arena: Vec<u8>,
    /// One entry per package, in file order.
    records: Vec<PkgRecordC>,
    /// Flattened dependency groups; each record owns a contiguous range.
    dep_groups: Vec<DepGroupC>,
    /// Flattened OR-alternative names across all dependency groups.
    dep_alts: Vec<StrRef>,
    /// Flattened `Provides:` names across all records.
    prov_refs: Vec<StrRef>,
    /// Record indices sorted by arena-resolved `Package` name; ties → larger
    name_sorted: Vec<u32>,
    /// Provided-name → providing record, sorted by arena-resolved name; only
    prov_sorted: Vec<ProvEntry>,
}

impl PackageIndex {
    /// Build an index from parsed owned records (back-compat for the
    pub fn from_records(records: Vec<PkgRecord>) -> Self {
        let mut builder = PackageIndexBuilder::new();
        for rec in &records {
            let package = builder.intern(&rec.package);
            let version = builder.intern(&rec.version);
            let arch = builder.intern(&rec.arch);
            let filename = builder.intern(&rec.filename);
            let size = rec.size;

            let dep_group_start = builder.dep_groups.len() as u32;
            let mut dep_group_len: u32 = 0;
            for group in &rec.depends {
                let alt_start = builder.dep_alts.len() as u32;
                let mut alt_len: u32 = 0;
                for alt in &group.alts {
                    let r = builder.intern(alt);
                    builder.dep_alts.push(r);
                    alt_len += 1;
                }
                builder.dep_groups.push(DepGroupC { alt_start, alt_len });
                dep_group_len += 1;
            }

            let prov_start = builder.prov_refs.len() as u32;
            let mut prov_len: u32 = 0;
            for prov in &rec.provides {
                let r = builder.intern(prov);
                builder.prov_refs.push(r);
                prov_len += 1;
            }

            builder.records.push(PkgRecordC {
                sha256: None,
                package,
                version,
                arch,
                filename,
                size,
                dep_group_start,
                dep_group_len,
                prov_start,
                prov_len,
            });
        }
        builder.finish()
    }

    /// Build an index from a streaming [`PackageIndexBuilder`] (the kernel
    pub fn from_builder(b: PackageIndexBuilder) -> Self {
        b.finish()
    }

    /// Deterministic resident footprint: the sum of every component buffer's
    pub fn footprint(&self) -> usize {
        self.arena.len()
            + self.records.len() * size_of::<PkgRecordC>()
            + self.dep_groups.len() * size_of::<DepGroupC>()
            + self.dep_alts.len() * size_of::<StrRef>()
            + self.prov_refs.len() * size_of::<StrRef>()
            + self.name_sorted.len() * size_of::<u32>()
            + self.prov_sorted.len() * size_of::<ProvEntry>()
    }

    /// Resolve a [`StrRef`] against this index's arena. Total and panic-free: an
    fn resolve(&self, r: StrRef) -> &str {
        let start = r.off as usize;
        let end = start.saturating_add(r.len as usize);
        match self.arena.get(start..end) {
            Some(slice) => core::str::from_utf8(slice).unwrap_or(""),
            None => "",
        }
    }

    /// Arena-resolved `Package` name of the record at index `ri`.
    fn record_name(&self, ri: u32) -> &str {
        self.resolve(self.records[ri as usize].package)
    }

    /// Build a borrowed [`PkgRef`] for the record at index `ri`.
    fn pkg_ref(&self, ri: u32) -> PkgRef<'_> {
        PkgRef {
            index: self,
            rec: &self.records[ri as usize],
        }
    }

    /// Number of package records held.
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// True if the index holds no records.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Look up a record by its real `Package` name. On a duplicate-name run the
    pub fn get(&self, name: &str) -> Option<PkgRef<'_>> {
        // `name_sorted` is sorted by (resolved name, index) ascending, so the
        let ub = self
            .name_sorted
            .partition_point(|&ri| self.record_name(ri) <= name);
        if ub == 0 {
            return None;
        }
        let cand = self.name_sorted[ub - 1];
        if self.record_name(cand) == name {
            Some(self.pkg_ref(cand))
        } else {
            None
        }
    }

    /// Iterate the package names held by the index, sorted and de-duplicated.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        let mut prev: Option<&str> = None;
        self.name_sorted.iter().filter_map(move |&ri| {
            let n = self.record_name(ri);
            if prev == Some(n) {
                None
            } else {
                prev = Some(n);
                Some(n)
            }
        })
    }

    /// Resolve `name` to a providing record: a real package of that name if one
    pub fn get_provider(&self, name: &str) -> Option<PkgRef<'_>> {
        if let Some(r) = self.get(name) {
            return Some(r);
        }
        let ub = self
            .prov_sorted
            .partition_point(|e| self.resolve(e.name) <= name);
        if ub == 0 {
            return None;
        }
        let e = self.prov_sorted[ub - 1];
        if self.resolve(e.name) == name {
            Some(self.pkg_ref(e.record))
        } else {
            None
        }
    }

    /// True if `name` is satisfiable by the index — a real package or a provided
    pub fn contains(&self, name: &str) -> bool {
        self.get_provider(name).is_some()
    }
}

/// A borrowed, allocation-free view of one [`PkgRecordC`] in a [`PackageIndex`],
#[derive(Clone, Copy)]
pub struct PkgRef<'a> {
    index: &'a PackageIndex,
    rec: &'a PkgRecordC,
}

impl<'a> PkgRef<'a> {
    /// `Package:` — the package name.
    pub fn package(&self) -> &'a str {
        let idx: &'a PackageIndex = self.index;
        idx.resolve(self.rec.package)
    }

    /// `Version:` (empty if absent).
    pub fn version(&self) -> &'a str {
        let idx: &'a PackageIndex = self.index;
        idx.resolve(self.rec.version)
    }

    /// `Architecture:` (empty if absent).
    pub fn arch(&self) -> &'a str {
        let idx: &'a PackageIndex = self.index;
        idx.resolve(self.rec.arch)
    }

    /// `Filename:` pool-relative path (empty if absent).
    pub fn filename(&self) -> &'a str {
        let idx: &'a PackageIndex = self.index;
        idx.resolve(self.rec.filename)
    }

    /// `Size:` in bytes (0 if absent or unparseable).
    pub fn size(&self) -> u64 {
        self.rec.size
    }

    /// `SHA256:` — the declared `.deb` digest, or `None` when the stanza carried
    pub fn sha256(&self) -> Option<[u8; 32]> {
        self.rec.sha256
    }

    /// Iterate the record's merged `Pre-Depends:`-then-`Depends:` AND-groups,
    pub fn depends(&self) -> impl Iterator<Item = DepGroupRef<'a>> {
        let idx: &'a PackageIndex = self.index;
        let start = self.rec.dep_group_start as usize;
        let len = self.rec.dep_group_len as usize;
        idx.dep_groups[start..start + len]
            .iter()
            .map(move |group| DepGroupRef { index: idx, group })
    }
}

/// A borrowed AND-group within a [`PkgRef`]: yields its OR-ed alternative names
#[derive(Clone, Copy)]
pub struct DepGroupRef<'a> {
    index: &'a PackageIndex,
    group: &'a DepGroupC,
}

impl<'a> DepGroupRef<'a> {
    /// Yield the bare OR-alternative names of this group.
    pub fn alts(&self) -> impl Iterator<Item = &'a str> {
        let idx: &'a PackageIndex = self.index;
        let start = self.group.alt_start as usize;
        let len = self.group.alt_len as usize;
        idx.dep_alts[start..start + len]
            .iter()
            .map(move |&r| idx.resolve(r))
    }
}

/// A streaming builder that accumulates the compact arena representation as
#[derive(Clone, Debug, Default)]
pub struct PackageIndexBuilder {
    arena: Vec<u8>,
    records: Vec<PkgRecordC>,
    dep_groups: Vec<DepGroupC>,
    dep_alts: Vec<StrRef>,
    prov_refs: Vec<StrRef>,
}

impl PackageIndexBuilder {
    /// Create an empty builder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of package records accumulated so far. Used by the streaming
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// True if no package records have been accumulated yet.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Intern `s`: append its bytes to the arena and return the addressing
    /// arena (same invariant as [`Arena::intern`]).
    fn intern(&mut self, s: &str) -> StrRef {
        if s.is_empty() {
            return StrRef::EMPTY;
        }
        let off = self.arena.len() as u32;
        self.arena.extend_from_slice(s.as_bytes());
        let len = s.len() as u32;
        StrRef { off, len }
    }

    /// Intern one completed stanza (interns the fields, the dependency groups'
    pub fn push_stanza(&mut self, view: &StanzaView<'_>) {
        let package = self.intern(view.package());
        let version = self.intern(view.version());
        let arch = self.intern(view.arch());
        let filename = self.intern(view.filename());
        let size = view.size();
        let sha256 = view.sha256();

        let dep_group_start = self.dep_groups.len() as u32;
        let mut dep_group_len: u32 = 0;
        for group in view.depends() {
            let alt_start = self.dep_alts.len() as u32;
            let mut alt_len: u32 = 0;
            for alt in group.alts() {
                let r = self.intern(alt);
                self.dep_alts.push(r);
                alt_len += 1;
            }
            self.dep_groups.push(DepGroupC { alt_start, alt_len });
            dep_group_len += 1;
        }

        let prov_start = self.prov_refs.len() as u32;
        let mut prov_len: u32 = 0;
        for prov in view.provides() {
            let r = self.intern(prov);
            self.prov_refs.push(r);
            prov_len += 1;
        }

        self.records.push(PkgRecordC {
            package,
            version,
            arch,
            filename,
            size,
            sha256,
            dep_group_start,
            dep_group_len,
            prov_start,
            prov_len,
        });
    }

    /// Finish the build: sort the lookup tables and move every buffer into a
    /// are **not** a real package name (virtual must not shadow real), with the
    pub fn finish(self) -> PackageIndex {
        let PackageIndexBuilder {
            arena,
            records,
            dep_groups,
            dep_alts,
            prov_refs,
        } = self;

        // Local arena resolve, identical to `PackageIndex::resolve`.
        let resolve = |r: StrRef| -> &str {
            let start = r.off as usize;
            let end = start.saturating_add(r.len as usize);
            match arena.get(start..end) {
                Some(slice) => core::str::from_utf8(slice).unwrap_or(""),
                None => "",
            }
        };

        // name_sorted: by (resolved package name, index) ascending.
        let mut name_sorted: Vec<u32> = (0..records.len() as u32).collect();
        name_sorted.sort_by(|&a, &b| {
            let na = resolve(records[a as usize].package);
            let nb = resolve(records[b as usize].package);
            na.cmp(nb).then(a.cmp(&b))
        });

        // True if `name` is a real package name (binary search over name_sorted).
        let is_real = |name: &str| -> bool {
            name_sorted
                .binary_search_by(|&ri| resolve(records[ri as usize].package).cmp(name))
                .is_ok()
        };

        // prov_sorted: collect provides not shadowed by a real package, then sort
        let mut prov_sorted: Vec<ProvEntry> = Vec::new();
        for (i, rec) in records.iter().enumerate() {
            let start = rec.prov_start as usize;
            let end = start + rec.prov_len as usize;
            for &pr in &prov_refs[start..end] {
                let pname = resolve(pr);
                if pname.is_empty() || is_real(pname) {
                    continue;
                }
                prov_sorted.push(ProvEntry {
                    name: pr,
                    record: i as u32,
                });
            }
        }
        prov_sorted.sort_by(|a, b| {
            resolve(a.name)
                .cmp(resolve(b.name))
                .then(a.record.cmp(&b.record))
        });
        prov_sorted.dedup_by(|a, b| resolve(a.name) == resolve(b.name));

        PackageIndex {
            arena,
            records,
            dep_groups,
            dep_alts,
            prov_refs,
            name_sorted,
            prov_sorted,
        }
    }
}

/// Drive the streaming [`StanzaParser`]'s borrowed-view path straight into the
impl RecordSink for PackageIndexBuilder {
    fn emit(&mut self, view: &StanzaView<'_>) {
        self.push_stanza(view);
    }
}

#[cfg(test)]
mod arena_tests {
    use super::*;

    #[test]
    fn intern_resolve_round_trip() {
        let mut arena = Arena::new();
        let a = arena.intern("libc6");
        let b = arena.intern("busybox-static");
        let c = arena.intern("amd64");

        // Each StrRef resolves back to exactly the interned string.
        assert_eq!(arena.resolve(a), "libc6");
        assert_eq!(arena.resolve(b), "busybox-static");
        assert_eq!(arena.resolve(c), "amd64");

        // Distinct strings get distinct, non-overlapping ranges appended in order.
        assert_eq!(a.off, 0);
        assert_eq!(a.len, 5);
        assert_eq!(b.off, 5);
        assert_eq!(b.len, "busybox-static".len() as u32);
        assert_eq!(c.off, b.off + b.len);
        assert_eq!(arena.len(), "libc6busybox-staticamd64".len());
    }

    #[test]
    fn empty_string_interns_to_empty_without_growing() {
        let mut arena = Arena::new();
        assert!(arena.is_empty());

        let e = arena.intern("");
        assert_eq!(e, StrRef::EMPTY);
        assert_eq!(e.off, 0);
        assert_eq!(e.len, 0);
        // Interning the empty string does not grow the arena.
        assert!(arena.is_empty());
        assert_eq!(arena.resolve(e), "");

        // A real intern after an empty one still starts at offset 0.
        let r = arena.intern("zlib1g");
        assert_eq!(r.off, 0);
        assert_eq!(arena.resolve(r), "zlib1g");
    }

    #[test]
    fn empty_strref_resolves_to_empty_on_any_arena() {
        // EMPTY resolves to "" regardless of arena contents (len is zero).
        let mut arena = Arena::new();
        arena.intern("filler-bytes");
        assert_eq!(arena.resolve(StrRef::EMPTY), "");
    }

    #[test]
    fn resolve_is_total_for_out_of_bounds_ranges() {
        // A defensive resolve never panics on a range past the arena end.
        let mut arena = Arena::new();
        arena.intern("abc");
        let bogus = StrRef { off: 100, len: 10 };
        assert_eq!(arena.resolve(bogus), "");
        let partial_oob = StrRef { off: 1, len: 100 };
        assert_eq!(arena.resolve(partial_oob), "");
    }

    #[test]
    fn unicode_round_trips() {
        let mut arena = Arena::new();
        let s = "naïve-π-pkg";
        let r = arena.intern(s);
        assert_eq!(arena.resolve(r), s);
        assert_eq!(r.len as usize, s.len());
    }
}

// ───────────────────────── compact on-disk encoding (apt-fast W3) ─────────────────────────

/// Magic at the start of the compact [`PackageIndex`] encoding.
pub const COMPACT_MAGIC: [u8; 8] = *b"PAGHIDX1";
/// Version of the compact encoding. Bump on any layout change; older caches are
pub const COMPACT_VERSION: u32 = 1;

/// The exact on-disk size of one encoded raw record:
const COMPACT_RECORD_LEN: usize = 4 * 8 + 8 + 1 + 32 + 4 * 4;
/// The exact on-disk size of one encoded dependency group (`alt_start`+`alt_len`).
const COMPACT_GROUP_LEN: usize = 8;
/// The exact on-disk size of one encoded [`StrRef`].
const COMPACT_STRREF_LEN: usize = 8;

/// Sanity ceilings for the decoder. The cache file is bounded by the 64 MiB disk
const COMPACT_MAX_ARENA: u32 = 256 * 1024 * 1024;
const COMPACT_MAX_RECORDS: u32 = 4_000_000;
const COMPACT_MAX_GROUPS: u32 = 16_000_000;
const COMPACT_MAX_ALT_REFS: u32 = 16_000_000;

fn compact_push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn compact_push_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn compact_push_strref(out: &mut Vec<u8>, r: StrRef) {
    compact_push_u32(out, r.off);
    compact_push_u32(out, r.len);
}

/// A bounds-checked little-endian cursor over the encoded index.
struct CompactReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> CompactReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        CompactReader { bytes, pos: 0 }
    }
    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let slice = self.bytes.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u32(&mut self) -> Option<u32> {
        let mut b = [0u8; 4];
        b.copy_from_slice(self.take(4)?);
        Some(u32::from_le_bytes(b))
    }
    fn u64(&mut self) -> Option<u64> {
        let mut b = [0u8; 8];
        b.copy_from_slice(self.take(8)?);
        Some(u64::from_le_bytes(b))
    }
    fn strref(&mut self) -> Option<StrRef> {
        Some(StrRef {
            off: self.u32()?,
            len: self.u32()?,
        })
    }
}

/// A [`StrRef`] is valid when its byte range lies within the arena.
fn compact_strref_in_arena(r: StrRef, arena_len: u32) -> bool {
    (r.off as u64 + r.len as u64) <= arena_len as u64
}

impl PackageIndex {
    /// Serialize this index into the versioned compact encoding (see
    pub fn to_compact_bytes(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::with_capacity(
            self.arena.len()
                + self.records.len() * COMPACT_RECORD_LEN
                + self.dep_groups.len() * COMPACT_GROUP_LEN
                + (self.dep_alts.len() + self.prov_refs.len()) * COMPACT_STRREF_LEN
                + 64,
        );
        out.extend_from_slice(&COMPACT_MAGIC);
        compact_push_u32(&mut out, COMPACT_VERSION);
        compact_push_u32(&mut out, self.arena.len() as u32);
        out.extend_from_slice(&self.arena);
        compact_push_u32(&mut out, self.records.len() as u32);
        for rec in self.records.iter() {
            compact_push_strref(&mut out, rec.package);
            compact_push_strref(&mut out, rec.version);
            compact_push_strref(&mut out, rec.arch);
            compact_push_strref(&mut out, rec.filename);
            compact_push_u64(&mut out, rec.size);
            match rec.sha256 {
                Some(digest) => {
                    out.push(1);
                    out.extend_from_slice(&digest);
                }
                None => {
                    out.push(0);
                    out.extend_from_slice(&[0u8; 32]);
                }
            }
            compact_push_u32(&mut out, rec.dep_group_start);
            compact_push_u32(&mut out, rec.dep_group_len);
            compact_push_u32(&mut out, rec.prov_start);
            compact_push_u32(&mut out, rec.prov_len);
        }
        compact_push_u32(&mut out, self.dep_groups.len() as u32);
        for group in self.dep_groups.iter() {
            compact_push_u32(&mut out, group.alt_start);
            compact_push_u32(&mut out, group.alt_len);
        }
        compact_push_u32(&mut out, self.dep_alts.len() as u32);
        for r in self.dep_alts.iter() {
            compact_push_strref(&mut out, *r);
        }
        compact_push_u32(&mut out, self.prov_refs.len() as u32);
        for r in self.prov_refs.iter() {
            compact_push_strref(&mut out, *r);
        }
        out
    }

    /// Decode the compact encoding produced by [`PackageIndex::to_compact_bytes`].
    /// record's dependency/provides range must be consistent, and the stream must
    pub fn from_compact_bytes(bytes: &[u8]) -> Option<PackageIndex> {
        let mut r = CompactReader::new(bytes);
        if r.take(COMPACT_MAGIC.len())? != COMPACT_MAGIC {
            return None;
        }
        if r.u32()? != COMPACT_VERSION {
            return None;
        }

        let arena_len = r.u32()?;
        if arena_len > COMPACT_MAX_ARENA || arena_len as usize > r.remaining() {
            return None;
        }
        let arena = Vec::from(r.take(arena_len as usize)?);

        let records_len = r.u32()?;
        if records_len > COMPACT_MAX_RECORDS {
            return None;
        }
        // Every record is fixed-size: refuse a count the remaining bytes cannot
        if records_len as usize * COMPACT_RECORD_LEN > r.remaining() {
            return None;
        }
        let mut records: Vec<PkgRecordC> = Vec::with_capacity(records_len as usize);
        for _ in 0..records_len {
            let package = r.strref()?;
            let version = r.strref()?;
            let arch = r.strref()?;
            let filename = r.strref()?;
            let size = r.u64()?;
            let has_sha = r.u8()?;
            let mut digest = [0u8; 32];
            digest.copy_from_slice(r.take(32)?);
            let sha256 = match has_sha {
                0 => None,
                1 => Some(digest),
                // Any other presence byte is a corrupt encoding.
                _ => return None,
            };
            let dep_group_start = r.u32()?;
            let dep_group_len = r.u32()?;
            let prov_start = r.u32()?;
            let prov_len = r.u32()?;
            records.push(PkgRecordC {
                package,
                version,
                arch,
                filename,
                size,
                sha256,
                dep_group_start,
                dep_group_len,
                prov_start,
                prov_len,
            });
        }

        let groups_len = r.u32()?;
        if groups_len > COMPACT_MAX_GROUPS
            || groups_len as usize * COMPACT_GROUP_LEN > r.remaining()
        {
            return None;
        }
        let mut dep_groups: Vec<DepGroupC> = Vec::with_capacity(groups_len as usize);
        for _ in 0..groups_len {
            dep_groups.push(DepGroupC {
                alt_start: r.u32()?,
                alt_len: r.u32()?,
            });
        }

        let alts_len = r.u32()?;
        if alts_len > COMPACT_MAX_ALT_REFS || alts_len as usize * COMPACT_STRREF_LEN > r.remaining()
        {
            return None;
        }
        let mut dep_alts: Vec<StrRef> = Vec::with_capacity(alts_len as usize);
        for _ in 0..alts_len {
            dep_alts.push(r.strref()?);
        }

        let prov_len_total = r.u32()?;
        if prov_len_total > COMPACT_MAX_ALT_REFS
            || prov_len_total as usize * COMPACT_STRREF_LEN > r.remaining()
        {
            return None;
        }
        let mut prov_refs: Vec<StrRef> = Vec::with_capacity(prov_len_total as usize);
        for _ in 0..prov_len_total {
            prov_refs.push(r.strref()?);
        }

        // The encoding is length-delimited: trailing bytes mean this is not the
        if r.remaining() != 0 {
            return None;
        }

        // Structural validation: every string range and every record range must
        for rec in records.iter() {
            for sref in [rec.package, rec.version, rec.arch, rec.filename] {
                if !compact_strref_in_arena(sref, arena_len) {
                    return None;
                }
            }
            let group_end = (rec.dep_group_start as u64) + (rec.dep_group_len as u64);
            if group_end > dep_groups.len() as u64 {
                return None;
            }
            let prov_end = (rec.prov_start as u64) + (rec.prov_len as u64);
            if prov_end > prov_refs.len() as u64 {
                return None;
            }
        }
        for group in dep_groups.iter() {
            let alt_end = (group.alt_start as u64) + (group.alt_len as u64);
            if alt_end > dep_alts.len() as u64 {
                return None;
            }
        }
        for sref in dep_alts.iter().chain(prov_refs.iter()) {
            if !compact_strref_in_arena(*sref, arena_len) {
                return None;
            }
        }

        // Rebuild through the same finish() the streaming/owned paths use, so the
        Some(
            PackageIndexBuilder {
                arena,
                records,
                dep_groups,
                dep_alts,
                prov_refs,
            }
            .finish(),
        )
    }
}
