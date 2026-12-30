//! Ограниченный SUSP/RRIP. CE разворачивается в порядке записей с общим бюджетом.
use super::{both32, validate_name, FsError, Volume, BLOCK};
use alloc::string::String;
use alloc::vec;

#[derive(Clone, Default)]
pub(super) struct Metadata {
    pub name: Option<String>,
    pub target: Option<String>,
    pub mode: Option<u32>,
    pub owner: Option<(u32, u32)>,
    pub links: Option<u32>,
    pub serial: Option<u32>,
}

impl Metadata {
    pub fn validate(&self, directory: bool) -> Result<(), FsError> {
        if let Some(name) = &self.name {
            validate_name(name)?;
        }
        if let Some(mode) = self.mode {
            let expected = if directory {
                0o040000
            } else if self.target.is_some() {
                0o120000
            } else {
                0o100000
            };
            if mode & 0o170000 != expected {
                return Err(FsError::Unsupported);
            }
        }
        if directory && self.target.is_some() {
            return Err(FsError::Corrupt);
        }
        Ok(())
    }
}

#[derive(Default)]
struct Parser {
    metadata: Metadata,
    name_more: bool,
    link_more: bool,
    component_more: bool,
    bytes: usize,
    entries: usize,
    continuations: usize,
}

pub(super) fn parse(volume: &Volume, area: &[u8]) -> Result<Metadata, FsError> {
    let mut parser = Parser::default();
    parser.area(volume, area, 0)?;
    if parser.name_more || parser.link_more || parser.component_more {
        return Err(FsError::Corrupt);
    }
    if let Some(target) = &parser.metadata.target {
        if target.is_empty() || target.contains('\0') {
            return Err(FsError::Corrupt);
        }
    }
    Ok(parser.metadata)
}

impl Parser {
    fn area(&mut self, volume: &Volume, mut area: &[u8], depth: usize) -> Result<(), FsError> {
        self.bytes += area.len();
        if self.bytes > 16384 || depth > 4 {
            return Err(FsError::Unsupported);
        }
        while !area.is_empty() {
            if area.iter().all(|b| *b == 0) {
                break;
            }
            if area.len() < 4 {
                return Err(FsError::Corrupt);
            }
            let len = area[2] as usize;
            if len < 4 || len > area.len() || area[3] != 1 {
                return Err(FsError::Corrupt);
            }
            let entry = &area[..len];
            area = &area[len..];
            self.entries += 1;
            if self.entries > 256 {
                return Err(FsError::Unsupported);
            }
            match &entry[..2] {
                b"ST" => {
                    if len != 4 {
                        return Err(FsError::Corrupt);
                    }
                    break;
                }
                b"SP" => {
                    if len != 7 || entry[4..6] != [0xbe, 0xef] {
                        return Err(FsError::Corrupt);
                    }
                }
                b"CE" => {
                    if len != 28 {
                        return Err(FsError::Corrupt);
                    }
                    self.continuations += 1;
                    if self.continuations > 8 {
                        return Err(FsError::Unsupported);
                    }
                    let block = both32(&entry[4..12])? as u64;
                    let offset = both32(&entry[12..20])? as u64;
                    let size = both32(&entry[20..28])? as usize;
                    if offset >= BLOCK || size == 0 || size > 16384 - self.bytes {
                        return Err(FsError::Corrupt);
                    }
                    let continuation_offset = (block * BLOCK)
                        .checked_add(offset)
                        .ok_or(FsError::Corrupt)?;
                    if continuation_offset < volume.data_start {
                        return Err(FsError::Corrupt);
                    }
                    let mut continuation = vec![0u8; size];
                    volume.read(continuation_offset, &mut continuation)?;
                    self.area(volume, &continuation, depth + 1)?;
                }
                b"NM" => {
                    if len < 5 || entry[4] & !7 != 0 {
                        return Err(FsError::Unsupported);
                    }
                    if self.metadata.name.is_some() && !self.name_more {
                        return Err(FsError::Corrupt);
                    }
                    if entry[4] & 6 != 0 {
                        if len != 5 || entry[4] & 1 != 0 || entry[4] & 6 == 6 {
                            return Err(FsError::Corrupt);
                        }
                        if self.metadata.name.is_some() {
                            return Err(FsError::Corrupt);
                        }
                        self.name_more = false;
                        continue;
                    }
                    let text =
                        core::str::from_utf8(&entry[5..]).map_err(|_| FsError::Unsupported)?;
                    let name = self.metadata.name.get_or_insert_with(String::new);
                    if name.len() + text.len() > 255 {
                        return Err(FsError::NameTooLong);
                    }
                    name.push_str(text);
                    self.name_more = entry[4] & 1 != 0;
                }
                b"PX" => {
                    if (len != 36 && len != 44) || self.metadata.mode.is_some() {
                        return Err(FsError::Corrupt);
                    }
                    self.metadata.mode = Some(both32(&entry[4..12])?);
                    let links = both32(&entry[12..20])?;
                    if links == 0 {
                        return Err(FsError::Corrupt);
                    }
                    self.metadata.links = Some(links);
                    self.metadata.owner = Some((both32(&entry[20..28])?, both32(&entry[28..36])?));
                    if len == 44 {
                        let serial = both32(&entry[36..44])?;
                        if serial == 0 {
                            return Err(FsError::Corrupt);
                        }
                        self.metadata.serial = Some(serial);
                    }
                }
                b"SL" => self.symlink(entry)?,
                // Relocation, compressed contents and sparse files require a
                // different mapping; never expose their placeholder contents.
                b"CL" | b"PL" | b"RE" | b"ZF" | b"SF" => return Err(FsError::Unsupported),
                _ => (), // SUSP unknown entries are explicitly skippable.
            }
        }
        Ok(())
    }

    fn symlink(&mut self, entry: &[u8]) -> Result<(), FsError> {
        if entry.len() < 5 || entry[4] & !1 != 0 {
            return Err(FsError::Unsupported);
        }
        if self.metadata.target.is_some() && !self.link_more {
            return Err(FsError::Corrupt);
        }
        let target = self.metadata.target.get_or_insert_with(String::new);
        let mut at = 5;
        while at < entry.len() {
            if at + 2 > entry.len() {
                return Err(FsError::Corrupt);
            }
            let flags = entry[at];
            let len = entry[at + 1] as usize;
            at += 2;
            if at + len > entry.len() {
                return Err(FsError::Corrupt);
            }
            let text = match flags & !1 {
                0 => {
                    let text = core::str::from_utf8(&entry[at..at + len])
                        .map_err(|_| FsError::Unsupported)?;
                    if text.is_empty() || text.contains('/') || text.contains('\0') {
                        return Err(FsError::Corrupt);
                    }
                    text
                }
                2 if len == 0 && flags & 1 == 0 => ".",
                4 if len == 0 && flags & 1 == 0 => "..",
                8 if len == 0 && flags & 1 == 0 && target.is_empty() => "/",
                _ => return Err(FsError::Unsupported),
            };
            if self.component_more && flags & !1 != 0 {
                return Err(FsError::Corrupt);
            }
            if !target.is_empty() && !target.ends_with('/') && !self.component_more {
                target.push('/');
            }
            if target.len() + text.len() > 4096 {
                return Err(FsError::Unsupported);
            }
            target.push_str(text);
            self.component_more = flags & 1 != 0;
            at += len;
        }
        self.link_more = entry[4] & 1 != 0;
        if self.component_more && !self.link_more {
            return Err(FsError::Corrupt);
        }
        Ok(())
    }
}
