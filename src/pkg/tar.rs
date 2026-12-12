//! Чистый POSIX/ustar reader и writer для слоя Debian-пакетов.
//! Чистая, только `core` + `alloc`, allocation-bounded и **panic-free** логика,
#![allow(dead_code)]

use alloc::string::String;
use alloc::vec::Vec;

/// Size of a single ustar header/data block.
const BLOCK: usize = 512;

// ustar header field offsets (within a 512-byte block).
const OFF_NAME: usize = 0;
const END_NAME: usize = 100;
const OFF_MODE: usize = 100;
const END_MODE: usize = 108;
const OFF_SIZE: usize = 124;
const END_SIZE: usize = 136;
const OFF_CHKSUM: usize = 148;
const END_CHKSUM: usize = 156;
const OFF_TYPEFLAG: usize = 156;
const OFF_LINKNAME: usize = 157;
const END_LINKNAME: usize = 257;
const OFF_MAGIC: usize = 257;
const OFF_VERSION: usize = 263;
const OFF_PREFIX: usize = 345;
const END_PREFIX: usize = 500;

/// The kind of a tar entry, derived from the ustar `typeflag` byte.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum TarType {
    /// A regular file (`typeflag` `'0'` or NUL).
    Regular,
    /// A directory (`typeflag` `'5'`).
    Directory,
    /// A symbolic link (`typeflag` `'2'`): [`TarEntry::link_target`] is the target
    /// **verbatim** — the extractor never resolves or normalizes it (issue #18).
    Symlink,
    /// A hard link (`typeflag` `'1'`): [`TarEntry::link_target`] is the *archive*
    /// Split out of `Symlink` by issue #18: the two need opposite handling (a
    Hardlink,
    /// Any other entry kind (device, fifo, ...).
    Other,
}

/// A single enumerated ustar entry. `path` and `content` borrow the input buffer.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct TarEntry<'a> {
    /// The entry's path, taken from the NUL-trimmed `name` field.
    pub path: &'a str,
    /// The ustar `prefix` field, empty for GNU-format archives.
    pub prefix: &'a str,
    /// The entry kind, classified from the `typeflag` byte.
    pub kind: TarType,
    /// The octal `mode` field, decoded to a permission bitmask.
    pub mode: u32,
    /// The declared content size in bytes (octal `size` field).
    pub size: u64,
    /// The entry's content as a zero-copy slice of the input (empty for non-files).
    pub content: &'a [u8],
    /// The link target from the `linkname` field (empty for non-link entries).
    pub link_target: &'a str,
}

/// Owned metadata of one archive member — everything [`TarEntry`] carries except
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct TarMeta {
    /// The member's ordinal in the stream (0-based, extension headers excluded).
    pub index: usize,
    /// The member's effective, root-relative path (prefix joined with `/`).
    pub path: String,
    /// The entry kind, classified from the `typeflag` byte.
    pub kind: TarType,
    /// The octal `mode` field, decoded to a permission bitmask.
    pub mode: u32,
    /// The declared content size in bytes (octal `size` field).
    pub size: u64,
    /// The verbatim link target (empty for non-link members).
    pub link_target: String,
}

impl TarMeta {
    /// Project a borrowed [`TarEntry`] onto owned metadata (for the in-memory
    pub fn from_entry(entry: &TarEntry<'_>) -> TarMeta {
        TarMeta {
            index: 0,
            path: effective_path(entry),
            kind: entry.kind,
            mode: entry.mode,
            size: entry.size,
            link_target: String::from(entry.link_target),
        }
    }
}

/// Reasons a ustar stream is rejected, each naming the field that failed (R9.6).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum TarError {
    /// The stored header checksum does not match the recomputed value.
    BadHeaderChecksum,
    /// The octal `size` field could not be parsed.
    BadSizeField,
    /// A content/padding length computation overflowed or is impossible.
    LengthInconsistent,
    /// The declared content or padding extends beyond the end of the buffer.
    Truncated,
    /// A pax extension record (`'x'`/`'g'`) is malformed. A stream the parser
    BadExtension,
    /// A symlink/hard link entry carries an empty or unusable link target.
    BadLinkTarget,
    /// A GNU/pax extension header's value exceeded [`STREAM_MAX_EXTENSION`]; such
    ExtensionTooLarge,
    /// The stream carried more members than [`STREAM_MAX_MEMBERS`]. A 64 MiB
    TooManyEntries,
    /// The [`TarVisitor`] refused the stream. The visitor owns the reason (e.g. a
    VisitorFailure,
}

/// Parse an octal ASCII numeric field.
/// arithmetic overflow. Never panics.
fn parse_octal(field: &[u8]) -> Option<u64> {
    let mut value: u64 = 0;
    let mut started = false;
    let mut ended = false;
    for &b in field {
        match b {
            b' ' => {
                // Leading spaces are ignored; a space after digits terminates.
                if started {
                    ended = true;
                }
            }
            0 => {
                // NUL terminates the field.
                ended = true;
            }
            b'0'..=b'7' => {
                if ended {
                    // A digit after a terminator is malformed.
                    return None;
                }
                value = value.checked_mul(8)?.checked_add((b - b'0') as u64)?;
                started = true;
            }
            _ => return None,
        }
    }
    Some(value)
}

/// Recompute a ustar header checksum: the unsigned sum of all 512 bytes with the
fn header_checksum(block: &[u8]) -> u64 {
    let mut sum: u64 = 0;
    let mut i = 0;
    while i < BLOCK {
        if i >= OFF_CHKSUM && i < END_CHKSUM {
            sum += 0x20;
        } else {
            sum += block[i] as u64;
        }
        i += 1;
    }
    sum
}

/// Trim trailing NULs from a fixed-width string field.
fn nul_trim(field: &[u8]) -> &[u8] {
    let mut end = field.len();
    while end > 0 && field[end - 1] == 0 {
        end -= 1;
    }
    &field[..end]
}

/// Round a byte count up to the next multiple of [`BLOCK`], using checked
/// arithmetic. Returns `None` on overflow.
fn round_to_block(n: u64) -> Option<u64> {
    let blocks = n.checked_add(BLOCK as u64 - 1)? / BLOCK as u64;
    blocks.checked_mul(BLOCK as u64)
}

/// Enumerate the entries of a (decompressed) ustar/gnu/pax `data.tar` stream.
/// # Long paths and long link targets (issue #18)
/// Before issue #18 only the 100-byte `name` field was read, so a long path was
///   * [`TarError::LengthInconsistent`] — a length/padding computation overflows.
pub fn read_tar(buf: &[u8]) -> Result<Vec<TarEntry<'_>>, TarError> {
    let mut entries = Vec::new();
    let mut offset = 0usize;

    // State carried by the extension headers, all borrowed from `buf`:
    let mut next_path: Option<&str> = None;
    let mut next_link: Option<&str> = None;
    let mut global_path: Option<&str> = None;
    let mut global_link: Option<&str> = None;

    loop {
        // A clean end exactly on a block boundary with no trailing zero block.
        if offset == buf.len() {
            break;
        }
        // We need a full header here; anything shorter is truncated.
        if offset + BLOCK > buf.len() {
            return Err(TarError::Truncated);
        }

        let block = &buf[offset..offset + BLOCK];

        // End-of-archive: a zero `name` block (covers the two trailing zero blocks).
        if block[OFF_NAME] == 0 {
            break;
        }

        // Validate the checksum before trusting any other field (R9.6).
        let stored =
            parse_octal(&block[OFF_CHKSUM..END_CHKSUM]).ok_or(TarError::BadHeaderChecksum)?;
        if stored != header_checksum(block) {
            return Err(TarError::BadHeaderChecksum);
        }

        // Size is strict; mode is lenient (defaults to 0 when unparseable).
        let size = parse_octal(&block[OFF_SIZE..END_SIZE]).ok_or(TarError::BadSizeField)?;
        let mode = parse_octal(&block[OFF_MODE..END_MODE]).unwrap_or(0) as u32;

        // Locate the content slice, bounds-checked against the buffer. Every entry
        let content_start = offset + BLOCK;
        let size_usize = usize::try_from(size).map_err(|_| TarError::LengthInconsistent)?;
        let content_end = content_start
            .checked_add(size_usize)
            .ok_or(TarError::LengthInconsistent)?;
        if content_end > buf.len() {
            return Err(TarError::Truncated);
        }
        let content = &buf[content_start..content_end];

        // Advance past the content padded up to the next 512-byte boundary.
        let padded = round_to_block(size).ok_or(TarError::LengthInconsistent)?;
        let padded_usize = usize::try_from(padded).map_err(|_| TarError::LengthInconsistent)?;
        let next = content_start
            .checked_add(padded_usize)
            .ok_or(TarError::LengthInconsistent)?;
        if next > buf.len() {
            return Err(TarError::Truncated);
        }

        // Path from the NUL-trimmed name field; must be valid UTF-8 to borrow as &str.
        let name_bytes = nul_trim(&block[OFF_NAME..END_NAME]);
        let name = core::str::from_utf8(name_bytes).map_err(|_| TarError::LengthInconsistent)?;
        let prefix_bytes = nul_trim(&block[OFF_PREFIX..END_PREFIX]);
        let prefix =
            core::str::from_utf8(prefix_bytes).map_err(|_| TarError::LengthInconsistent)?;

        match block[OFF_TYPEFLAG] {
            // GNU long name (`L`) / long link target (`K`): the content is the value
            b'L' => {
                next_path = Some(str_from_nul_padded(content)?);
                offset = next;
                continue;
            }
            b'K' => {
                next_link = Some(str_from_nul_padded(content)?);
                offset = next;
                continue;
            }
            // pax extended headers: apply `path=`/`linkpath=` to the following entry
            b'x' | b'g' => {
                let (p_path, p_link) = parse_pax_records(content)?;
                if block[OFF_TYPEFLAG] == b'g' {
                    if p_path.is_some() {
                        global_path = p_path;
                    }
                    if p_link.is_some() {
                        global_link = p_link;
                    }
                } else {
                    if p_path.is_some() {
                        next_path = p_path;
                    }
                    if p_link.is_some() {
                        next_link = p_link;
                    }
                }
                offset = next;
                continue;
            }
            _ => {}
        }

        let kind = match block[OFF_TYPEFLAG] {
            b'0' | 0 => TarType::Regular,
            b'5' => TarType::Directory,
            b'1' => TarType::Hardlink,
            b'2' => TarType::Symlink,
            _ => TarType::Other,
        };

        // The pending extension value wins over the header field; the per-entry one
        let path = next_path.or(global_path).unwrap_or(name);
        let link_target = if matches!(kind, TarType::Symlink | TarType::Hardlink) {
            let header_link = core::str::from_utf8(nul_trim(&block[OFF_LINKNAME..END_LINKNAME]))
                .map_err(|_| TarError::LengthInconsistent)?;
            next_link.or(global_link).unwrap_or(header_link)
        } else {
            ""
        };
        next_path = None;
        next_link = None;

        entries.push(TarEntry {
            path,
            prefix,
            kind,
            mode,
            size,
            content,
            link_target,
        });

        offset = next;
    }

    Ok(entries)
}

/// A NUL- (and padding-) terminated string from an extension header's content.
fn str_from_nul_padded(content: &[u8]) -> Result<&str, TarError> {
    core::str::from_utf8(nul_trim(content)).map_err(|_| TarError::LengthInconsistent)
}

/// Parse a pax extension payload into its `path=` and `linkpath=` keys.
fn parse_pax_records(content: &[u8]) -> Result<(Option<&str>, Option<&str>), TarError> {
    let mut path = None;
    let mut link = None;
    let mut pos = 0usize;
    while pos < content.len() {
        // Skip the padding NULs that terminate a pax payload.
        if content[pos] == 0 {
            pos += 1;
            continue;
        }
        let space = content[pos..]
            .iter()
            .position(|b| *b == b' ')
            .ok_or(TarError::BadExtension)?;
        let len_str =
            core::str::from_utf8(&content[pos..pos + space]).map_err(|_| TarError::BadExtension)?;
        let rec_len: usize = len_str.trim().parse().map_err(|_| TarError::BadExtension)?;
        if rec_len < space + 2 || rec_len > content.len() - pos {
            return Err(TarError::BadExtension);
        }
        let record = &content[pos..pos + rec_len];
        if record[rec_len - 1] != b'\n' {
            return Err(TarError::BadExtension);
        }
        let body = &record[space + 1..rec_len - 1];
        let eq = body
            .iter()
            .position(|b| *b == b'=')
            .ok_or(TarError::BadExtension)?;
        let key = core::str::from_utf8(&body[..eq]).map_err(|_| TarError::BadExtension)?;
        let value = core::str::from_utf8(&body[eq + 1..]).map_err(|_| TarError::BadExtension)?;
        match key {
            "path" => path = Some(value),
            "linkpath" => link = Some(value),
            _ => {}
        }
        pos += rec_len;
    }
    Ok((path, link))
}

/// The entry's effective path: `prefix + "/" + path` when the ustar `prefix` field
pub fn effective_path(entry: &TarEntry<'_>) -> String {
    if entry.prefix.is_empty() {
        String::from(entry.path)
    } else {
        let mut s = String::with_capacity(entry.prefix.len() + 1 + entry.path.len());
        s.push_str(entry.prefix);
        s.push('/');
        s.push_str(entry.path);
        s
    }
}

/// Write a zero-padded octal numeric field of width `field.len()`: `width - 1`
fn write_octal(field: &mut [u8], mut value: u64) {
    let last = field.len() - 1;
    field[last] = 0;
    let mut pos = last;
    while pos > 0 {
        pos -= 1;
        field[pos] = b'0' + (value & 0o7) as u8;
        value >>= 3;
    }
}

/// Write the 8-byte checksum field as 6 octal digits, a NUL, then a space — the
fn write_chksum(field: &mut [u8], mut value: u64) {
    // field is exactly 8 bytes.
    field[6] = 0;
    field[7] = b' ';
    let mut pos = 6;
    while pos > 0 {
        pos -= 1;
        field[pos] = b'0' + (value & 0o7) as u8;
        value >>= 3;
    }
}

/// How [`write_tar_members`] encodes a path that does not fit the 100-byte `name`
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum TarFormat {
    /// ustar `prefix` (`prefix + "/" + name`), what `--format=ustar` produces.
    UstarPrefix,
    /// GNU `'L'`/`'K'` headers for every long path/target, what dpkg's `tar`
    GnuLongName,
}

/// One member of a stream built by [`write_tar_members`].
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum TarMember<'a> {
    /// A regular file with content.
    File { path: &'a str, content: &'a [u8] },
    /// A directory.
    Directory { path: &'a str },
    /// A symbolic link; `target` is stored verbatim.
    Symlink { path: &'a str, target: &'a str },
    /// A hard link to the archive path `target`.
    Hardlink { path: &'a str, target: &'a str },
}

/// Emit a valid ustar/GNU stream for `members`, using `format` for long paths.
/// This is the fixture builder for the link tests (issue #18): it can produce
/// instead of hand-assembled byte buffers. Pure and panic-free; a member whose
pub fn write_tar_members(members: &[TarMember<'_>], format: TarFormat) -> Vec<u8> {
    let mut out = Vec::new();

    for member in members {
        let (path, typeflag, content, link) = match *member {
            TarMember::File { path, content } => (path, b'0', content, ""),
            TarMember::Directory { path } => (path, b'5', &[][..], ""),
            TarMember::Symlink { path, target } => (path, b'2', &[][..], target),
            TarMember::Hardlink { path, target } => (path, b'1', &[][..], target),
        };

        // Long path first: a GNU `'L'` header unless the ustar prefix can carry it.
        let mut prefix = "";
        let mut name = path;
        if path.len() > END_NAME - OFF_NAME {
            match long_path_split(path, format) {
                Some((p, n)) => {
                    prefix = p;
                    name = n;
                }
                None => {
                    // GNU `'L'`: the path goes into an extension entry.
                    let mut ext = [0u8; BLOCK];
                    write_common(&mut ext, "././@LongLink", 0, b'L', "", "");
                    write_octal(&mut ext[OFF_SIZE..END_SIZE], (path.len() + 1) as u64);
                    sign_header(&mut ext);
                    out.extend_from_slice(&ext);
                    let mut body = Vec::with_capacity(path.len() + 1);
                    body.extend_from_slice(path.as_bytes());
                    body.push(0);
                    append_padded(&mut out, &body);
                }
            }
        }
        // Long link target: GNU `'K'`.
        if !link.is_empty() && link.len() > END_LINKNAME - OFF_LINKNAME {
            if format == TarFormat::UstarPrefix && link.len() <= END_LINKNAME - OFF_LINKNAME {
                // unreachable today (the field cannot hold it); kept explicit
            }
            let mut ext = [0u8; BLOCK];
            write_common(&mut ext, "././@LongLink", 0, b'K', "", "");
            write_octal(&mut ext[OFF_SIZE..END_SIZE], (link.len() + 1) as u64);
            sign_header(&mut ext);
            out.extend_from_slice(&ext);
            let mut body = Vec::with_capacity(link.len() + 1);
            body.extend_from_slice(link.as_bytes());
            body.push(0);
            append_padded(&mut out, &body);
        }

        let mut header = [0u8; BLOCK];
        write_common(&mut header, name, 0o644, typeflag, link, prefix);
        write_octal(&mut header[OFF_SIZE..END_SIZE], content.len() as u64);
        sign_header(&mut header);
        out.extend_from_slice(&header);
        append_padded(&mut out, content);
    }

    // Two trailing zero blocks terminate the archive.
    out.resize(out.len() + 2 * BLOCK, 0);
    out
}

/// Split a long path into the ustar `prefix` + `name` pair, when it fits.
fn long_path_split(path: &str, format: TarFormat) -> Option<(&str, &str)> {
    if format == TarFormat::GnuLongName {
        return None;
    }
    let name_max = END_NAME - OFF_NAME;
    let prefix_max = END_PREFIX - OFF_PREFIX;
    let split = path.rfind('/')?;
    let (prefix, name) = (&path[..split], &path[split + 1..]);
    if !name.is_empty() && name.len() <= name_max && prefix.len() <= prefix_max {
        Some((prefix, name))
    } else {
        None
    }
}

/// Fill the common header fields (everything except size and checksum).
fn write_common(
    header: &mut [u8; BLOCK],
    name: &str,
    mode: u64,
    typeflag: u8,
    link: &str,
    prefix: &str,
) {
    let nb = name.as_bytes();
    let n = core::cmp::min(nb.len(), END_NAME - OFF_NAME);
    header[OFF_NAME..OFF_NAME + n].copy_from_slice(&nb[..n]);
    write_octal(&mut header[OFF_MODE..END_MODE], mode);
    header[OFF_TYPEFLAG] = typeflag;
    let lb = link.as_bytes();
    let l = core::cmp::min(lb.len(), END_LINKNAME - OFF_LINKNAME);
    header[OFF_LINKNAME..OFF_LINKNAME + l].copy_from_slice(&lb[..l]);
    header[OFF_MAGIC..OFF_MAGIC + 6].copy_from_slice(b"ustar\0");
    header[OFF_VERSION..OFF_VERSION + 2].copy_from_slice(b"00");
    let pb = prefix.as_bytes();
    let p = core::cmp::min(pb.len(), END_PREFIX - OFF_PREFIX);
    header[OFF_PREFIX..OFF_PREFIX + p].copy_from_slice(&pb[..p]);
}

/// Encode the checksum over an already-filled header.
fn sign_header(header: &mut [u8; BLOCK]) {
    for b in header[OFF_CHKSUM..END_CHKSUM].iter_mut() {
        *b = b' ';
    }
    let sum = header_checksum(header);
    write_chksum(&mut header[OFF_CHKSUM..END_CHKSUM], sum);
}

/// Append `data` followed by NUL padding to the next 512-byte boundary.
fn append_padded(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(data);
    let rem = data.len() % BLOCK;
    if rem != 0 {
        out.resize(out.len() + (BLOCK - rem), 0);
    }
}

/// Emit a valid ustar stream for the given `(name, content)` entries.
/// round-trip property (R9.7). Pure and panic-free.
pub fn write_tar(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let members: Vec<TarMember<'_>> = entries
        .iter()
        .map(|(path, content)| TarMember::File { path, content })
        .collect();
    write_tar_members(&members, TarFormat::UstarPrefix)
}

// ───────────────────────── streaming metadata scan (W1) ─────────────────────────
// unbounded-looking thing, an extension value, is capped) and panic-free like the

/// Upper bound on a GNU/pax extension value (long member path or link target)
pub const STREAM_MAX_EXTENSION: usize = 64 * 1024;

/// Upper bound on the members [`TarWalker`] will emit (see
pub const STREAM_MAX_MEMBERS: usize = 200_000;

/// Visitor interface of [`TarWalker`]: exactly one `on_entry` per member header,
pub trait TarVisitor {
    /// One member header was parsed (and validated) — `meta` is its metadata.
    fn on_entry(&mut self, meta: &TarMeta) -> Result<(), TarError>;
    /// A chunk of the current regular file's content.
    fn on_data(&mut self, chunk: &[u8]) -> Result<(), TarError>;
}

/// Where [`TarWalker`] is in the stream between calls to [`TarWalker::push`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum WalkState {
    /// Accumulating the next 512-byte header.
    Header,
    /// Forwarding/consuming the current member's declared content.
    Content,
    /// Skipping the current member's 512-byte alignment padding.
    Pad,
    /// Saw the end-of-archive marker; later bytes are ignored (like `read_tar`).
    Done,
}

/// Incremental ustar/GNU/pax scanner (see the module section comment above).
pub struct TarWalker {
    state: WalkState,
    /// Partial header accumulated across pushes.
    header: [u8; BLOCK],
    header_len: usize,
    /// Content bytes still owed by the current member.
    remaining: u64,
    /// Padding bytes still owed after the current member's content.
    pad: usize,
    /// Metadata of the member whose content is being forwarded (`None` while an
    current: Option<TarMeta>,
    /// Typeflag of the GNU/pax extension being consumed, if any.
    extension: Option<u8>,
    /// Accumulated extension payload (bounded by [`STREAM_MAX_EXTENSION`]).
    ext_buf: Vec<u8>,
    /// Pending per-entry GNU `'L'`/pax `path=` value for the next member.
    next_path: Option<String>,
    /// Pending per-entry GNU `'K'`/pax `linkpath=` value for the next member.
    next_link: Option<String>,
    /// pax global `path=` applied to every following member until the end.
    global_path: Option<String>,
    /// pax global `linkpath=` applied to every following member until the end.
    global_link: Option<String>,
    /// Members emitted so far (bounded by [`STREAM_MAX_MEMBERS`]).
    members: usize,
}

impl TarWalker {
    /// A walker positioned at the first header of an empty stream.
    pub fn new() -> TarWalker {
        TarWalker {
            state: WalkState::Header,
            header: [0u8; BLOCK],
            header_len: 0,
            remaining: 0,
            pad: 0,
            current: None,
            extension: None,
            ext_buf: Vec::new(),
            next_path: None,
            next_link: None,
            global_path: None,
            global_link: None,
            members: 0,
        }
    }

    /// Consume one chunk of the decompressed stream, emitting metadata/content to
    pub fn push<V: TarVisitor>(
        &mut self,
        mut chunk: &[u8],
        visitor: &mut V,
    ) -> Result<(), TarError> {
        while !chunk.is_empty() {
            match self.state {
                // Trailing bytes after the end-of-archive marker are ignored, as in
                WalkState::Done => return Ok(()),
                WalkState::Header => {
                    let take = core::cmp::min(BLOCK - self.header_len, chunk.len());
                    self.header[self.header_len..self.header_len + take]
                        .copy_from_slice(&chunk[..take]);
                    self.header_len += take;
                    chunk = &chunk[take..];
                    if self.header_len == BLOCK {
                        self.header_len = 0;
                        self.begin_entry(visitor)?;
                    }
                }
                WalkState::Content => {
                    // `remaining` can exceed `usize` on 32-bit, so clamp in u64.
                    let take = core::cmp::min(chunk.len() as u64, self.remaining) as usize;
                    let part = &chunk[..take];
                    if self.extension.is_some() {
                        if self.ext_buf.len() + take > STREAM_MAX_EXTENSION {
                            return Err(TarError::ExtensionTooLarge);
                        }
                        self.ext_buf.extend_from_slice(part);
                    } else if let Some(meta) = self.current.as_ref() {
                        if meta.kind == TarType::Regular {
                            visitor.on_data(part)?;
                        }
                    }
                    self.remaining -= take as u64;
                    chunk = &chunk[take..];
                    if self.remaining == 0 {
                        self.end_content()?;
                    }
                }
                WalkState::Pad => {
                    let take = core::cmp::min(self.pad, chunk.len());
                    self.pad -= take;
                    chunk = &chunk[take..];
                    if self.pad == 0 {
                        self.state = WalkState::Header;
                    }
                }
            }
        }
        Ok(())
    }

    /// Finish the stream: a clean end is either the end-of-archive marker or a
    pub fn finish<V: TarVisitor>(&mut self, _visitor: &mut V) -> Result<(), TarError> {
        match self.state {
            WalkState::Done => Ok(()),
            WalkState::Header if self.header_len == 0 => Ok(()),
            _ => Err(TarError::Truncated),
        }
    }

    /// Parse the 512-byte header just accumulated in [`Self::header`].
    fn begin_entry<V: TarVisitor>(&mut self, visitor: &mut V) -> Result<(), TarError> {
        // Copy the header out of `self` so the parsing below can borrow the walker
        let block = self.header;

        // End-of-archive: a zero `name` block (covers the two trailing zero blocks).
        if block[OFF_NAME] == 0 {
            self.state = WalkState::Done;
            return Ok(());
        }

        // Validate the checksum before trusting any other field (R9.6).
        let stored =
            parse_octal(&block[OFF_CHKSUM..END_CHKSUM]).ok_or(TarError::BadHeaderChecksum)?;
        if stored != header_checksum(&block) {
            return Err(TarError::BadHeaderChecksum);
        }

        let size = parse_octal(&block[OFF_SIZE..END_SIZE]).ok_or(TarError::BadSizeField)?;
        let mode = parse_octal(&block[OFF_MODE..END_MODE]).unwrap_or(0) as u32;
        let padded = round_to_block(size).ok_or(TarError::LengthInconsistent)?;
        let pad = usize::try_from(padded - size).map_err(|_| TarError::LengthInconsistent)?;

        self.remaining = size;
        self.pad = pad;
        self.current = None;

        match block[OFF_TYPEFLAG] {
            // GNU long name (`L`) / long link target (`K`) and pax extended headers
            b'L' | b'K' | b'x' | b'g' => {
                if size > STREAM_MAX_EXTENSION as u64 {
                    return Err(TarError::ExtensionTooLarge);
                }
                self.extension = Some(block[OFF_TYPEFLAG]);
                self.ext_buf.clear();
            }
            _ => {
                let name = core::str::from_utf8(nul_trim(&block[OFF_NAME..END_NAME]))
                    .map_err(|_| TarError::LengthInconsistent)?;
                let prefix = core::str::from_utf8(nul_trim(&block[OFF_PREFIX..END_PREFIX]))
                    .map_err(|_| TarError::LengthInconsistent)?;
                let kind = match block[OFF_TYPEFLAG] {
                    b'0' | 0 => TarType::Regular,
                    b'5' => TarType::Directory,
                    b'1' => TarType::Hardlink,
                    b'2' => TarType::Symlink,
                    _ => TarType::Other,
                };
                // Effective path: the pending per-entry extension wins over the
                let path = match self.next_path.take().or_else(|| self.global_path.clone()) {
                    Some(p) => p,
                    None if prefix.is_empty() => String::from(name),
                    None => {
                        let mut s = String::with_capacity(prefix.len() + 1 + name.len());
                        s.push_str(prefix);
                        s.push('/');
                        s.push_str(name);
                        s
                    }
                };
                let link_target = if matches!(kind, TarType::Symlink | TarType::Hardlink) {
                    match self.next_link.take().or_else(|| self.global_link.clone()) {
                        Some(l) => l,
                        None => String::from(
                            core::str::from_utf8(nul_trim(&block[OFF_LINKNAME..END_LINKNAME]))
                                .map_err(|_| TarError::LengthInconsistent)?,
                        ),
                    }
                } else {
                    // Matches `read_tar`: a pending link value never survives a
                    self.next_link = None;
                    String::new()
                };
                self.members += 1;
                if self.members > STREAM_MAX_MEMBERS {
                    return Err(TarError::TooManyEntries);
                }
                let meta = TarMeta {
                    index: self.members - 1,
                    path,
                    kind,
                    mode,
                    size,
                    link_target,
                };
                self.current = Some(meta.clone());
                visitor.on_entry(&meta)?;
            }
        }

        if size == 0 {
            // No content bytes: apply an extension value (if this was one) and go
            self.end_content()?;
        } else {
            self.state = WalkState::Content;
        }
        Ok(())
    }

    /// The current member's declared content is complete: apply an accumulated
    fn end_content(&mut self) -> Result<(), TarError> {
        if let Some(kind) = self.extension.take() {
            match kind {
                b'L' => {
                    self.next_path = Some(String::from(str_from_nul_padded(&self.ext_buf)?));
                }
                b'K' => {
                    self.next_link = Some(String::from(str_from_nul_padded(&self.ext_buf)?));
                }
                _ => {
                    // pax per-entry (`x`) or global (`g`).
                    let (path, link) = parse_pax_records(&self.ext_buf)?;
                    let path = path.map(String::from);
                    let link = link.map(String::from);
                    if kind == b'g' {
                        if path.is_some() {
                            self.global_path = path;
                        }
                        if link.is_some() {
                            self.global_link = link;
                        }
                    } else {
                        if path.is_some() {
                            self.next_path = path;
                        }
                        if link.is_some() {
                            self.next_link = link;
                        }
                    }
                }
            }
            self.ext_buf.clear();
        }
        self.current = None;
        self.state = if self.pad > 0 {
            WalkState::Pad
        } else {
            WalkState::Header
        };
        Ok(())
    }
}

impl Default for TarWalker {
    fn default() -> Self {
        Self::new()
    }
}

/// Scan an in-memory tar stream into **metadata only** with [`TarWalker`].
pub fn scan_tar_meta(buf: &[u8]) -> Result<Vec<TarMeta>, TarError> {
    struct Collect(Vec<TarMeta>);
    impl TarVisitor for Collect {
        fn on_entry(&mut self, meta: &TarMeta) -> Result<(), TarError> {
            self.0.push(meta.clone());
            Ok(())
        }
        fn on_data(&mut self, _chunk: &[u8]) -> Result<(), TarError> {
            Ok(())
        }
    }
    let mut collector = Collect(Vec::new());
    let mut walker = TarWalker::new();
    walker.push(buf, &mut collector)?;
    walker.finish(&mut collector)?;
    Ok(collector.0)
}
