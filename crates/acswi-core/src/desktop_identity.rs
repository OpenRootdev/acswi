//! Read only account labels. An unavailable or ambiguous store has no usable owner.
use crate::def::DesktopIdentity;
use integer_encoding::VarIntReader;
use rusqlite::{Connection, OpenFlags};
use std::{collections::BTreeMap, fs, path::Path};

pub fn read(reader: DesktopIdentity, path: Option<&Path>) -> Option<String> {
    match reader {
        DesktopIdentity::CursorEmail => cursor(path?),
        DesktopIdentity::DiscordUser => discord(path?),
        DesktopIdentity::GithubDesktop => {
            let names = crate::credman::list_info(Some("GitHub - https://*")).ok()?;
            github(names.iter().map(|c| c.target.as_str()))
        }
    }
}

pub fn github<'a>(mut names: impl Iterator<Item = &'a str>) -> Option<String> {
    // All matching credentials travel together. Never guess which of several is active.
    let login = names
        .next()?
        .strip_prefix("GitHub - https://api.github.com/")?;
    if names.next().is_some()
        || !(1..=39).contains(&login.len())
        || !login
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        || login.starts_with('-')
        || login.ends_with('-')
        || login.contains("--")
    {
        return None;
    }
    Some(login.into())
}

fn cursor(path: &Path) -> Option<String> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let email: String = db.query_row(
        "SELECT CAST(value AS TEXT) FROM ItemTable WHERE key = 'cursorAuth/cachedEmail' GROUP BY key HAVING count(*) = 1",
        [], |row| row.get(0),
    ).ok()?;
    let (name, domain) = email.split_once('@')?;
    if name.is_empty()
        || domain.is_empty()
        || domain.contains('@')
        || email.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    Some(email)
}

const USER: &[u8] = b"_https://discord.com\0\x01user_id_cache";
const LATCH: &[u8] = b"_https://discord.com\0\x01apexLaunchLatch";

#[derive(Default)]
struct Discord {
    user: Option<(u64, Vec<u8>)>,
    latch: Option<(u64, Vec<u8>)>,
}

impl Discord {
    fn record(&mut self, seq: u64, key: &[u8], value: &[u8]) -> Option<()> {
        let slot = match key {
            USER => &mut self.user,
            LATCH => &mut self.latch,
            _ => return Some(()),
        };
        if let Some((old, previous)) = slot {
            if *old == seq && previous != value {
                return None;
            }
            if *old >= seq {
                return Some(());
            }
        }
        *slot = Some((seq, value.to_vec()));
        Some(())
    }

    fn owner(self) -> Option<String> {
        // Chromium tags Latin-1 strings with 1. Both keys use ASCII JSON.
        let raw = self.user?.1;
        let text = std::str::from_utf8(raw.strip_prefix(&[1])?).ok()?;
        let id = if text.starts_with('"') {
            serde_json::from_str::<String>(text).ok()?
        } else {
            text.to_owned()
        };
        if !(17..=20).contains(&id.len()) || id.parse::<u64>().ok()?.to_string() != id {
            return None;
        }
        if let Some((_, latch)) = self.latch {
            let data: serde_json::Value = serde_json::from_slice(latch.strip_prefix(&[1])?).ok()?;
            if data.get("activeUserId")?.as_str()? != id {
                return None;
            }
        }
        Some(id)
    }
}

// Read the manifest so obsolete tables cannot resurrect a deleted identity.
#[derive(Default)]
struct Manifest {
    tables: BTreeMap<u64, u64>,
    log: Option<u64>,
    previous: u64,
}

fn number(bytes: &mut &[u8]) -> Option<u64> {
    bytes.read_varint().ok()
}

fn field<'a>(bytes: &mut &'a [u8]) -> Option<&'a [u8]> {
    let len = usize::try_from(number(bytes)?).ok()?;
    bytes.split_off(..len)
}

impl Manifest {
    fn edit(&mut self, mut b: &[u8]) -> Option<()> {
        while !b.is_empty() {
            match number(&mut b)? {
                1 => {
                    field(&mut b)?;
                }
                2 => self.log = Some(number(&mut b)?),
                3 | 4 => {
                    number(&mut b)?;
                }
                5 => {
                    number(&mut b)?;
                    field(&mut b)?;
                }
                6 => {
                    number(&mut b)?;
                    self.tables.remove(&number(&mut b)?);
                }
                7 => {
                    number(&mut b)?;
                    self.tables.insert(number(&mut b)?, number(&mut b)?);
                    field(&mut b)?;
                    field(&mut b)?;
                }
                9 => self.previous = number(&mut b)?,
                _ => return None,
            }
        }
        Some(())
    }
}

// MANIFEST and WAL share LevelDB's framed log format. A best-effort log scan
// could silently skip a damaged newer batch and report the previous account.
fn frames(data: &[u8], mut visit: impl FnMut(&[u8]) -> Option<()>) -> Option<()> {
    let mut partial = None;
    for mut block in data.chunks(32768) {
        while block.len() >= 7 {
            let crc = u32::from_le_bytes(block[..4].try_into().ok()?);
            let len = u16::from_le_bytes(block[4..6].try_into().ok()?) as usize;
            let record = block.get(6..7 + len)?;
            if crc32c::crc32c(record)
                .rotate_left(17)
                .wrapping_add(0xa282ead8)
                != crc
            {
                return None;
            }
            let payload = &record[1..];
            match record[0] {
                1 if partial.is_none() => visit(payload)?,
                2 if partial.is_none() => partial = Some(payload.to_vec()),
                3 => partial.as_mut()?.extend_from_slice(payload),
                4 => {
                    let mut full = partial.take()?;
                    full.extend_from_slice(payload);
                    visit(&full)?;
                }
                _ => return None,
            }
            block = &block[7 + len..];
        }
        if block.iter().any(|&b| b != 0) {
            return None;
        }
    }
    partial.is_none().then_some(())
}

fn discord(dir: &Path) -> Option<String> {
    let current = fs::read_to_string(dir.join("CURRENT")).ok()?;
    let name = current.trim_end();
    name.strip_prefix("MANIFEST-")?.parse::<u64>().ok()?;
    let mut manifest = Manifest::default();
    let edits = fs::read(dir.join(name)).ok()?;
    frames(&edits, |b| manifest.edit(b))?;
    let mut state = Discord::default();
    for (n, size) in manifest.tables {
        let path = dir.join(format!("{n:06}.ldb"));
        let data = fs::read(&path).ok()?;
        if data.len() as u64 != size {
            return None;
        }
        for r in leveldb_core::parse_table_bytes(&data, &path).ok()? {
            state.record(r.seq, &r.key, if r.deleted { &[] } else { &r.value })?;
        }
    }
    let first = manifest.log?;
    let mut found = false;
    let mut previous_found = manifest.previous == 0;
    for entry in fs::read_dir(dir).ok()? {
        let path = entry.ok()?.path();
        if path.extension().is_none_or(|x| x != "log") {
            continue;
        }
        let n = path.file_stem()?.to_str()?.parse::<u64>().ok()?;
        if n < first && n != manifest.previous {
            continue;
        }
        found |= n == first;
        previous_found |= n == manifest.previous;
        let data = fs::read(path).ok()?;
        frames(&data, |mut batch| {
            let seq = u64::from_le_bytes(batch.split_off(..8)?.try_into().ok()?);
            let count = u32::from_le_bytes(batch.split_off(..4)?.try_into().ok()?);
            for i in 0..count {
                let op = *batch.split_off_first()?;
                let key = field(&mut batch)?;
                let value = match op {
                    0 => &[][..],
                    1 => field(&mut batch)?,
                    _ => return None,
                };
                state.record(seq.checked_add(i.into())?, key, value)?;
            }
            batch.is_empty().then_some(())
        })?;
    }
    if !found
        || !previous_found
        || fs::read_to_string(dir.join("CURRENT")).ok()? != current
        || fs::read(dir.join(name)).ok()? != edits
    {
        return None;
    }
    state.owner()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discord_rejects_conflicting_or_malformed_identity() {
        let mut state = Discord::default();
        state.record(8, USER, b"\x01111111111111111111").unwrap();
        state.record(4, USER, b"\x01222222222222222222").unwrap();
        state
            .record(9, LATCH, b"\x01{\"activeUserId\":\"222222222222222222\"}")
            .unwrap();
        assert_eq!(state.owner(), None);
        for value in [
            b"\x01123".as_slice(),
            b"\x01null",
            b"\x01\"00000000000000000\"",
            b"111111111111111111",
        ] {
            let mut state = Discord::default();
            state.record(1, USER, value).unwrap();
            assert_eq!(state.owner(), None);
        }
    }
}
