//! The torrent folder is the source of truth: every `.torrent` in it is loaded,
//! and a torrent whose file leaves it is stopped and unloaded. Removing a
//! torrent from the dashboard moves its file to `removed/` inside the folder,
//! so it does not come back at the next launch, and moving it back resumes it.
//!
//! The folder is read every two seconds rather than watched through OS
//! events. A directory listing every two seconds costs nothing, and it cannot
//! miss what event APIs miss or coalesce: a file moved to the Trash (a rename,
//! not a deletion), a copy still being written when its creation is reported,
//! a network share, an editor's save-by-rename. A file that does not parse is
//! retried only once it changes, so a half-copied file loads as soon as the
//! copy completes and a broken one is reported once.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio::sync::Notify;
use tracing::{info, warn};

use crate::announcer;
use crate::registry::{self, Rejected, Slot};
use crate::torrent::Torrent;
use crate::ui::{EventKind, emit};

const SCAN_EVERY: Duration = Duration::from_secs(2);

/// Where removed torrents' files go, inside the folder (not scanned).
pub const REMOVED_DIR: &str = "removed";

static RESCAN: Notify = Notify::const_new();
/// Torrents the dashboard asked to remove, handled by the next scan.
static REMOVALS: std::sync::Mutex<Vec<[u8; 20]>> = std::sync::Mutex::new(Vec::new());

/// Read the folder now rather than at the next tick (a torrent was imported).
pub fn rescan_now() {
    RESCAN.notify_one();
}

/// Remove a torrent: the next scan (right away) moves its file to `removed/`,
/// which unloads it and announces it stopped like any file leaving the folder.
pub fn request_removal(info_hash: [u8; 20]) {
    REMOVALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(info_hash);
    rescan_now();
}

pub fn is_torrent_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("torrent"))
}

/// What identifies a version of a file between two scans.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
}

struct Known {
    stamp: Stamp,
    /// The torrent in this file, once it parsed.
    info_hash: Option<[u8; 20]>,
    /// This file is the one that loaded the torrent (not a duplicate of it).
    owner: bool,
}

pub struct Folder {
    dir: PathBuf,
    known: HashMap<PathBuf, Known>,
    /// The folder could not be read at the last scan (reported once).
    unreadable: bool,
}

impl Folder {
    pub fn new(dir: PathBuf) -> Self {
        Folder {
            dir,
            known: HashMap::new(),
            unreadable: false,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// One pass: move the files of removed torrents out, load new and changed
    /// files, unload the torrents whose file is gone. Returns the unloaded
    /// torrents, for the caller to announce stopped.
    pub fn scan(&mut self) -> Vec<Arc<Slot>> {
        let mut unloaded = self.remove_requested();
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) => {
                // Unreadable is not empty: an unmounted share must not stop
                // every torrent.
                if !self.unreadable {
                    self.unreadable = true;
                    warn!("Cannot read {}: {e}", self.dir.display());
                    emit(EventKind::Error, "folder", format!("cannot read: {e}"));
                }
                return unloaded;
            }
        };
        self.unreadable = false;

        let mut present = HashSet::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !is_torrent_file(&path) {
                continue;
            }
            // Follows symlinks, like the read below.
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            present.insert(path.clone());
            let stamp = Stamp {
                len: meta.len(),
                modified: meta.modified().ok(),
            };
            if self.known.get(&path).is_some_and(|k| k.stamp == stamp) {
                continue;
            }
            unloaded.extend(self.load(path, stamp));
        }

        let gone: Vec<PathBuf> = self
            .known
            .keys()
            .filter(|p| !present.contains(*p))
            .cloned()
            .collect();
        for path in gone {
            if let Some(known) = self.known.remove(&path)
                && known.owner
                && let Some(hash) = known.info_hash
            {
                unloaded.extend(self.unload(&hash));
            }
        }
        unloaded
    }

    /// Move the files of the torrents asked for removal to `removed/`. The scan
    /// that follows finds them gone and unloads the torrent. A file that
    /// cannot be moved (read-only folder) still has its torrent unloaded now;
    /// it loads again at the next launch. Requests for torrents another
    /// folder knows are left to it; requests for torrents no longer loaded
    /// are dropped.
    fn remove_requested(&mut self) -> Vec<Arc<Slot>> {
        let mut hashes = Vec::new();
        REMOVALS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|hash| {
                if self.known.values().any(|k| k.info_hash == Some(*hash)) {
                    hashes.push(*hash);
                    false
                } else {
                    registry::find(hash).is_some()
                }
            });
        let mut unloaded = Vec::new();
        for hash in hashes {
            let files: Vec<PathBuf> = self
                .known
                .iter()
                .filter(|(_, k)| k.info_hash == Some(hash))
                .map(|(path, _)| path.clone())
                .collect();
            for file in files {
                if let Err(e) = move_to_removed(&self.dir, &file) {
                    warn!("Cannot move {} to {REMOVED_DIR}/: {e}", file.display());
                    emit(EventKind::Error, "folder", format!("cannot move file: {e}"));
                    // Keep it known, as a non-owner, so it does not reload.
                    if let Some(known) = self.known.get_mut(&file) {
                        known.owner = false;
                    }
                    unloaded.extend(registry::take(&hash));
                }
            }
        }
        unloaded
    }

    /// Parse a new or changed file and load its torrent. Returns a torrent
    /// unloaded because the file now holds another one.
    fn load(&mut self, path: PathBuf, stamp: Stamp) -> Option<Arc<Slot>> {
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let previous = self.known.remove(&path);
        let torrent = match Torrent::from_file(&path) {
            Ok(t) => t,
            Err(e) => {
                // Possibly still being written: keep what was loaded from it,
                // retry when it changes.
                warn!("Cannot load {}: {e}", path.display());
                emit(EventKind::Error, &file_name, e.to_string());
                let (info_hash, owner) = previous.map_or((None, false), |k| (k.info_hash, k.owner));
                self.known.insert(
                    path,
                    Known {
                        stamp,
                        info_hash,
                        owner,
                    },
                );
                return None;
            }
        };
        let hash = torrent.info_hash;
        let mut replaced = None;
        if let Some(prev) = previous {
            if prev.info_hash == Some(hash) {
                // Same torrent rewritten (touched, copied over): nothing to do.
                self.known.insert(path, Known { stamp, ..prev });
                return None;
            }
            if prev.owner
                && let Some(old) = prev.info_hash
            {
                replaced = self.unload(&old);
            }
        }
        let owner = load_torrent(torrent);
        self.known.insert(
            path,
            Known {
                stamp,
                info_hash: Some(hash),
                owner,
            },
        );
        replaced
    }

    /// Unload a torrent. Another file holding the same torrent (a duplicate
    /// that was skipped) is forgotten, so the next scan loads it instead.
    fn unload(&mut self, hash: &[u8; 20]) -> Option<Arc<Slot>> {
        let duplicates: Vec<PathBuf> = self
            .known
            .iter()
            .filter(|(_, k)| !k.owner && k.info_hash == Some(*hash))
            .map(|(p, _)| p.clone())
            .collect();
        for path in duplicates {
            self.known.remove(&path);
        }
        registry::take(hash)
    }
}

/// Move `file` into the folder's `removed/` directory, under a free name.
fn move_to_removed(dir: &Path, file: &Path) -> std::io::Result<()> {
    let removed = dir.join(REMOVED_DIR);
    std::fs::create_dir_all(&removed)?;
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let stem = name.strip_suffix(".torrent").unwrap_or(&name);
    for n in 1..1000 {
        let target = if n == 1 {
            removed.join(name.as_ref())
        } else {
            removed.join(format!("{stem} ({n}).torrent"))
        };
        if !target.exists() {
            return std::fs::rename(file, target);
        }
    }
    Err(std::io::Error::other(
        "too many removed files with this name",
    ))
}

/// Resume a parsed torrent from the state file and load it. Returns whether it
/// was loaded (false for a duplicate).
fn load_torrent(mut torrent: Torrent) -> bool {
    crate::state::apply(&mut torrent);
    let name = torrent.name.clone();
    let trackers = torrent.urls.len();
    match registry::insert(torrent) {
        Ok(_) => {
            info!("Loaded {name} ({trackers} tracker(s))");
            emit(
                EventKind::Added,
                &name,
                format!("added, {trackers} tracker(s)"),
            );
            announcer::scheduler::wake();
            true
        }
        Err(Rejected::Duplicate) => {
            emit(EventKind::Added, &name, "duplicate, ignored");
            false
        }
        Err(Rejected::Closed) => false,
    }
}

/// Read the folder every two seconds (or when asked) for as long as Mirage
/// runs. Reading happens off the async thread: a slow disk or share never
/// stalls the dashboard or the announces.
pub async fn watch(mut folder: Folder) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(SCAN_EVERY) => {}
            _ = RESCAN.notified() => {}
        }
        let scanned = tokio::task::spawn_blocking(move || {
            let unloaded = folder.scan();
            (folder, unloaded)
        })
        .await;
        let unloaded;
        (folder, unloaded) = match scanned {
            Ok(result) => result,
            Err(e) => {
                warn!("The folder scan stopped: {e}");
                return;
            }
        };
        for slot in unloaded {
            tokio::spawn(announcer::stop(slot));
        }
    }
}

/// Result of importing a `.torrent` into the folder.
#[derive(Debug, PartialEq, Eq)]
pub enum Imported {
    /// Copied in under this file name; the next scan loads it.
    Copied { name: String, file: PathBuf },
    /// The file, or the same torrent, is already there.
    AlreadyThere { name: String },
}

/// Copy a `.torrent` into the folder, where the scan picks it up. The file is
/// parsed first, so nothing that is not a torrent lands there, and written
/// under a temporary name first, so the scan never sees half of it. An
/// existing file of the same name is never overwritten.
pub fn import(src: &Path, dir: &Path) -> Result<Imported, String> {
    let bytes = std::fs::read(src).map_err(|e| format!("cannot read: {e}"))?;
    if bytes.len() as u64 > crate::torrent::MAX_TORRENT_FILE_BYTES {
        return Err(String::from("too large to be a torrent file"));
    }
    let torrent = Torrent::from_bencode_bytes(&bytes).map_err(|e| e.to_string())?;
    let name = torrent.name.clone();
    if registry::find(&torrent.info_hash).is_some() {
        return Ok(Imported::AlreadyThere { name });
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;

    let stem = src
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| String::from("torrent"));
    for n in 1..1000 {
        let file = if n == 1 {
            dir.join(format!("{stem}.torrent"))
        } else {
            dir.join(format!("{stem} ({n}).torrent"))
        };
        match std::fs::read(&file) {
            Ok(existing) if existing == bytes => return Ok(Imported::AlreadyThere { name }),
            Ok(_) => continue, // another file has this name: try the next one
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                crate::utils::write_atomic(&file, &bytes)
                    .map_err(|e| format!("cannot write {}: {e}", file.display()))?;
                return Ok(Imported::Copied { name, file });
            }
            Err(e) => return Err(format!("cannot check {}: {e}", file.display())),
        }
    }
    Err(String::from("too many files with this name"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal valid torrent whose info hash depends on `name`.
    fn torrent_bytes(name: &str) -> Vec<u8> {
        format!(
            "d8:announce25:http://t.example/announce4:infod6:lengthi0e4:name{}:{name}ee",
            name.len()
        )
        .into_bytes()
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "mirage-test-{tag}-{}-{}",
                std::process::id(),
                fastrand::u64(..)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn hash_of(name: &str) -> [u8; 20] {
        Torrent::from_bencode_bytes(&torrent_bytes(name))
            .unwrap()
            .info_hash
    }

    #[test]
    fn extension_check() {
        assert!(is_torrent_file(Path::new("/tmp/a.torrent")));
        assert!(is_torrent_file(Path::new("/tmp/a.TORRENT")));
        assert!(!is_torrent_file(Path::new("/tmp/a.torrent.part")));
        assert!(!is_torrent_file(Path::new("/tmp/a")));
    }

    #[tokio::test]
    async fn scan_loads_retries_and_unloads() {
        let tmp = TempDir::new("scan");
        let mut folder = Folder::new(tmp.0.clone());
        let name = format!("scan-{}", fastrand::u32(..));
        let hash = hash_of(&name);
        let path = tmp.0.join("a.torrent");

        // Half-written: reported, not loaded.
        let bytes = torrent_bytes(&name);
        std::fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
        std::fs::write(tmp.0.join("notes.txt"), b"ignored").unwrap();
        assert!(folder.scan().is_empty());
        assert!(registry::find(&hash).is_none());

        // Complete: loaded on the next scan.
        std::fs::write(&path, &bytes).unwrap();
        assert!(folder.scan().is_empty());
        assert!(registry::find(&hash).is_some());

        // A duplicate under another name is not loaded twice...
        let dup = tmp.0.join("b.torrent");
        std::fs::write(&dup, &bytes).unwrap();
        folder.scan();
        assert_eq!(
            registry::all()
                .iter()
                .filter(|s| s.lock().info_hash == hash)
                .count(),
            1
        );

        // ...and takes over when the original goes (moved to the Trash).
        std::fs::rename(&path, tmp.0.join("a.torrent.trashed")).unwrap();
        let unloaded = folder.scan();
        assert_eq!(unloaded.len(), 1);
        assert!(registry::find(&hash).is_none());
        folder.scan();
        assert!(registry::find(&hash).is_some(), "the duplicate is loaded");

        std::fs::remove_file(&dup).unwrap();
        assert_eq!(folder.scan().len(), 1);
        assert!(registry::find(&hash).is_none());
    }

    #[tokio::test]
    async fn removal_moves_every_copy_to_removed_and_unloads() {
        let tmp = TempDir::new("removal");
        let mut folder = Folder::new(tmp.0.clone());
        let name = format!("TorrentDeTestPourMirage-removal-{}", fastrand::u32(..));
        let hash = hash_of(&name);
        std::fs::write(tmp.0.join("a.torrent"), torrent_bytes(&name)).unwrap();
        std::fs::write(tmp.0.join("copy.torrent"), torrent_bytes(&name)).unwrap();
        folder.scan();
        assert!(registry::find(&hash).is_some());

        request_removal(hash);
        let unloaded = folder.scan();
        assert_eq!(
            unloaded.len(),
            1,
            "unloaded once, announced stopped by the caller"
        );
        assert!(registry::find(&hash).is_none());
        let removed = tmp.0.join(REMOVED_DIR);
        assert!(removed.join("a.torrent").exists());
        assert!(
            removed.join("copy.torrent").exists(),
            "the duplicate goes too"
        );
        // Nothing comes back on the next scans.
        folder.scan();
        assert!(registry::find(&hash).is_none());

        // Moving it back resumes it.
        std::fs::rename(removed.join("a.torrent"), tmp.0.join("a.torrent")).unwrap();
        folder.scan();
        assert!(registry::find(&hash).is_some());
        registry::take(&hash);
    }

    #[test]
    fn unreadable_folder_unloads_nothing() {
        let mut folder = Folder::new(PathBuf::from("/nonexistent/mirage/folder"));
        assert!(folder.scan().is_empty());
        assert!(folder.unreadable);
    }

    #[test]
    fn import_copies_once_and_never_overwrites() {
        let src_dir = TempDir::new("import-src");
        let dst = TempDir::new("import-dst");
        let name = format!("import-{}", fastrand::u32(..));
        let src = src_dir.0.join("My Torrent.torrent");
        std::fs::write(&src, torrent_bytes(&name)).unwrap();

        let first = import(&src, &dst.0).unwrap();
        assert_eq!(
            first,
            Imported::Copied {
                name: name.clone(),
                file: dst.0.join("My Torrent.torrent")
            }
        );
        assert_eq!(
            import(&src, &dst.0).unwrap(),
            Imported::AlreadyThere { name: name.clone() }
        );

        // Same file name, different torrent: a numbered copy.
        let other = format!("{name}-other");
        std::fs::write(&src, torrent_bytes(&other)).unwrap();
        assert_eq!(
            import(&src, &dst.0).unwrap(),
            Imported::Copied {
                name: other,
                file: dst.0.join("My Torrent (2).torrent")
            }
        );

        // Not a torrent: refused, nothing copied.
        let junk = src_dir.0.join("junk.torrent");
        std::fs::write(&junk, b"<html>").unwrap();
        assert!(import(&junk, &dst.0).is_err());
        assert!(!dst.0.join("junk.torrent").exists());
    }
}
