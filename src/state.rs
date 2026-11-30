//! Persistence of each torrent's simulated download phase, keyed by info_hash,
//! so a restart resumes (completed torrents seed immediately, partially
//! downloaded ones continue where they left off - never re-downloading from
//! scratch, which would itself be a tell). Also the single-instance lock: two
//! Mirage processes would announce the same torrents under two peer ids and
//! overwrite each other's state.
//!
//! The file keeps every torrent ever seen (a few dozen bytes each), so a
//! torrent whose file is removed (or sent to `removed/` from the dashboard)
//! and later put back resumes where it left off.
//!
//! Hand-rolled JSON (the project pulls no serde crate):
//! `{"version":2,"torrents":[{"info_hash","length","downloaded","seeding"}]}`.
//! Version 1 has the same fields; an `upload_target` left by older versions is
//! ignored.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use tracing::warn;

use crate::registry::Slot;
use crate::torrent::{DownloadState, Torrent};

/// One torrent's persisted download phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub length: u64,
    pub downloaded: u64,
    pub seeding: bool,
}

impl Entry {
    fn of(t: &Torrent) -> Self {
        Entry {
            length: t.length,
            downloaded: t.declared_downloaded(),
            seeding: t.is_seeding(),
        }
    }
}

static ENTRIES: LazyLock<Mutex<HashMap<[u8; 20], Entry>>> = LazyLock::new(|| Mutex::new(load()));
/// The document last written: an unchanged state is not rewritten, and saves
/// never interleave.
static WRITTEN: tokio::sync::Mutex<String> = tokio::sync::Mutex::const_new(String::new());

fn entries() -> MutexGuard<'static, HashMap<[u8; 20], Entry>> {
    ENTRIES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The directory holding the state file, the instance lock and exports: the
/// XDG state directory on Unix, the torrent folder elsewhere.
pub fn dir() -> PathBuf {
    #[cfg(unix)]
    if let Some(dir) = xdg::BaseDirectories::with_prefix("Mirage").get_state_home() {
        return dir;
    }
    crate::CONFIG.load().torrent_dir.clone()
}

fn state_path() -> PathBuf {
    if cfg!(unix) {
        dir().join("state.json")
    } else {
        dir().join(".mirage_state.json")
    }
}

/// Read the state file. A missing file is an empty state; a corrupt one is set
/// aside (renamed `.corrupt`) rather than silently overwritten by the next save.
fn load() -> HashMap<[u8; 20], Entry> {
    let path = state_path();
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return HashMap::new(),
        Err(e) => {
            warn!("Cannot read {}: {e}", path.display());
            return HashMap::new();
        }
    };
    parse_state(&raw).unwrap_or_else(|| {
        let aside = path.with_extension("json.corrupt");
        warn!(
            "{} is corrupt, moved to {}; downloads restart",
            path.display(),
            aside.display()
        );
        crate::ui::emit(
            crate::ui::EventKind::Error,
            "state",
            "state file corrupt, set aside",
        );
        let _ = std::fs::rename(&path, &aside);
        HashMap::new()
    })
}

/// Resume a freshly parsed torrent from its persisted entry, if any.
pub fn apply(t: &mut Torrent) {
    let entry = entries().get(&t.info_hash).copied();
    apply_entry(t, entry);
}

/// Restores the download phase with full validation. Resets dl_last_tick so
/// downtime is NOT credited as download progress.
fn apply_entry(t: &mut Torrent, entry: Option<Entry>) {
    let Some(e) = entry else {
        return; // never seen: keep the constructor default
    };
    t.dl_state = if e.length != t.length {
        // Same info hash, different size: the old progress means nothing.
        Torrent::initial_dl_state(t.length)
    } else if e.seeding || e.downloaded >= t.length {
        DownloadState::Seeding
    } else {
        DownloadState::Downloading {
            downloaded: e.downloaded,
        }
    };
    // Seeding from a previous session: `completed` went out back then (or the
    // torrent started complete), so it is not owed.
    t.completed_sent = t.is_seeding();
    t.dl_last_tick = std::time::Instant::now();
}

/// Record the given torrents and write the state file if anything changed.
pub async fn save(slots: &[Arc<Slot>]) -> io::Result<()> {
    let doc = {
        let mut map = entries();
        for slot in slots {
            let t = slot.lock();
            map.insert(t.info_hash, Entry::of(&t));
        }
        serialize(&map)
    };
    let mut written = WRITTEN.lock().await;
    if *written == doc {
        return Ok(());
    }
    let path = state_path();
    let bytes = doc.clone();
    tokio::task::spawn_blocking(move || {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        crate::utils::write_atomic(&path, bytes.as_bytes())
    })
    .await
    .map_err(io::Error::other)??;
    *written = doc;
    Ok(())
}

fn hex40(h: &[u8; 20]) -> String {
    h.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex40(s: &str) -> Option<[u8; 20]> {
    if s.len() != 40 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 20];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// The state document, entries sorted so equal states give equal text.
fn serialize(map: &HashMap<[u8; 20], Entry>) -> String {
    let mut lines: Vec<String> = map
        .iter()
        .map(|(hash, e)| {
            format!(
                "{{\"info_hash\":\"{}\",\"length\":{},\"downloaded\":{},\"seeding\":{}}}",
                hex40(hash),
                e.length,
                e.downloaded,
                e.seeding
            )
        })
        .collect();
    lines.sort();
    format!("{{\"version\":2,\"torrents\":[\n{}\n]}}", lines.join(",\n"))
}

/// Minimal tolerant parser for the flat, machine-generated state JSON. Any
/// malformed object rejects the whole file (-> None). Accepts v1 and v2.
fn parse_state(raw: &str) -> Option<HashMap<[u8; 20], Entry>> {
    if !raw.contains("\"version\":1") && !raw.contains("\"version\":2") {
        return None;
    }
    const KEY: &str = "\"info_hash\":\"";
    let mut map = HashMap::new();
    let mut rest = raw;
    while let Some(start) = rest.find(KEY) {
        let after = &rest[start + KEY.len()..];
        let end = after.find('"')?;
        let hash = unhex40(&after[..end])?;
        // The object ends at the first `}` (flat format: no nested objects).
        let tail = &after[end..];
        let obj = &tail[..tail.find('}').map_or(tail.len(), |i| i + 1)];
        let entry = Entry {
            length: extract_u64(obj, "\"length\":")?,
            downloaded: extract_u64(obj, "\"downloaded\":")?,
            seeding: extract_bool(obj, "\"seeding\":")?,
        };
        map.insert(hash, entry);
        rest = after;
    }
    Some(map)
}

/// Extract the integer value following `key` in `s` (stops at the first non-digit).
fn extract_u64(s: &str, key: &str) -> Option<u64> {
    let i = s.find(key)? + key.len();
    let digits: String = s[i..].chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u64>().ok()
}

/// Extract the bool value following `key` in `s`.
fn extract_bool(s: &str, key: &str) -> Option<bool> {
    let i = s.find(key)? + key.len();
    let tail = s[i..].trim_start();
    if tail.starts_with("true") {
        Some(true)
    } else if tail.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

/// Outcome of taking the single-instance lock.
pub enum Instance {
    /// This process is the only Mirage; the lock lasts as long as the file.
    Acquired(#[allow(dead_code)] std::fs::File),
    /// Another Mirage holds the lock.
    Running,
    /// The lock file cannot be used (read-only disk, permissions): run anyway.
    Unavailable(io::Error),
}

/// Take the single-instance lock. The OS releases it when the process ends,
/// however it ends, so a crash never leaves a stale lock behind.
pub fn lock_instance() -> Instance {
    let dir = dir();
    let path = if cfg!(unix) {
        dir.join("mirage.lock")
    } else {
        dir.join(".mirage.lock")
    };
    let file = std::fs::create_dir_all(&dir).and_then(|()| {
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
    });
    match file {
        Ok(file) => match file.try_lock() {
            Ok(()) => Instance::Acquired(file),
            Err(std::fs::TryLockError::WouldBlock) => Instance::Running,
            Err(std::fs::TryLockError::Error(e)) => Instance::Unavailable(e),
        },
        Err(e) => Instance::Unavailable(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::torrent::tests::sample;

    const A: &str = "aabbccddeeff00112233445566778899aabbccdd";
    const B: &str = "00112233445566778899aabbccddeeff00112233";

    fn entry(length: u64, downloaded: u64, seeding: bool) -> Entry {
        Entry {
            length,
            downloaded,
            seeding,
        }
    }

    #[test]
    fn parse_v1_v2_and_reject_corrupt() {
        let v1 = format!(
            "{{\"version\":1,\"torrents\":[\n\
             {{\"info_hash\":\"{A}\",\"length\":1000,\"downloaded\":400,\"seeding\":false}},\n\
             {{\"info_hash\":\"{B}\",\"length\":2000,\"downloaded\":2000,\"seeding\":true}}\n]}}"
        );
        let d = parse_state(&v1).expect("v1 parses");
        assert_eq!(d.len(), 2);
        assert_eq!(d[&unhex40(A).unwrap()], entry(1000, 400, false));
        assert!(d[&unhex40(B).unwrap()].seeding);

        // An upload_target from an older version is ignored.
        let v2 = format!(
            "{{\"version\":2,\"torrents\":[{{\"info_hash\":\"{A}\",\"length\":1000,\
             \"downloaded\":400,\"seeding\":false,\"upload_target\":5000000}}]}}"
        );
        assert_eq!(
            parse_state(&v2).unwrap()[&unhex40(A).unwrap()],
            entry(1000, 400, false)
        );

        assert!(parse_state("{\"version\":3,\"torrents\":[]}").is_none());
        assert!(parse_state("not json at all").is_none());
        let missing =
            format!("{{\"version\":1,\"torrents\":[{{\"info_hash\":\"{A}\",\"length\":10}}]}}");
        assert!(parse_state(&missing).is_none());
        let bad_hash = "{\"version\":1,\"torrents\":[{\"info_hash\":\"zz\",\"length\":1,\"downloaded\":0,\"seeding\":false}]}";
        assert!(parse_state(bad_hash).is_none());
    }

    #[test]
    fn serialize_round_trips_in_a_stable_order() {
        let mut map = HashMap::new();
        map.insert(unhex40(A).unwrap(), entry(1000, 400, false));
        map.insert(unhex40(B).unwrap(), entry(2000, 2000, true));
        let doc = serialize(&map);
        assert_eq!(parse_state(&doc).unwrap(), map);
        assert_eq!(doc, serialize(&map.clone()));
        assert!(
            doc.find(B).unwrap() < doc.find(A).unwrap(),
            "sorted by hash"
        );
    }

    #[test]
    fn apply_validates() {
        let mut t = sample(1000, DownloadState::Downloading { downloaded: 0 });
        t.completed_sent = false;

        apply_entry(&mut t, Some(entry(1000, 500, false)));
        assert_eq!(t.dl_state, DownloadState::Downloading { downloaded: 500 });
        assert!(!t.completed_sent);

        apply_entry(&mut t, Some(entry(1000, 1000, true)));
        assert_eq!(t.dl_state, DownloadState::Seeding);
        assert!(t.completed_sent, "completed went out in a previous session");

        // Same hash, different size: restart the download.
        apply_entry(&mut t, Some(entry(42, 10, false)));
        assert_eq!(t.dl_state, DownloadState::Downloading { downloaded: 0 });
        assert!(!t.completed_sent);

        // Overshoot: clamped to Seeding.
        apply_entry(&mut t, Some(entry(1000, 99_999, false)));
        assert_eq!(t.dl_state, DownloadState::Seeding);

        // Unknown torrent: unchanged.
        let before = t.dl_state;
        apply_entry(&mut t, None);
        assert_eq!(t.dl_state, before);
    }
}
