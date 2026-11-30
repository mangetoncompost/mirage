//! The loaded torrents.
//!
//! Each torrent lives in a [`Slot`]: its state behind a `std` mutex held only
//! for short synchronous reads and writes, never across an `.await` (the guard
//! is not `Send`, so the compiler refuses it inside a spawned task), plus an
//! async gate held for a whole announce round. The dashboard, the state file
//! and the stats file therefore never wait on the network, and two rounds of
//! the same torrent never overlap, so no upload window is declared twice.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use crate::torrent::Torrent;

pub struct Slot {
    info_hash: [u8; 20],
    state: Mutex<Torrent>,
    /// Held for a whole announce round (see `announcer::announce`).
    pub round: Arc<tokio::sync::Mutex<()>>,
}

impl Slot {
    fn new(torrent: Torrent) -> Self {
        Slot {
            info_hash: torrent.info_hash,
            state: Mutex::new(torrent),
            round: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Lock the torrent's state. A panic under the lock leaves plain data
    /// behind, still consistent field by field, so poisoning is ignored.
    pub fn lock(&self) -> MutexGuard<'_, Torrent> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

static TORRENTS: RwLock<Vec<Arc<Slot>>> = RwLock::new(Vec::new());
/// Set once shutdown begins, so nothing is loaded (and announced as started)
/// after the stopped announces went out.
static CLOSED: AtomicBool = AtomicBool::new(false);

/// The slots, in load order. A cheap copy of the handles: callers never hold
/// the list lock while they work.
pub fn all() -> Vec<Arc<Slot>> {
    TORRENTS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

pub fn find(info_hash: &[u8; 20]) -> Option<Arc<Slot>> {
    TORRENTS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|s| s.info_hash == *info_hash)
        .cloned()
}

/// Why a torrent was not loaded.
#[derive(Debug, PartialEq, Eq)]
pub enum Rejected {
    /// A torrent with the same info hash is already loaded.
    Duplicate,
    /// Mirage is shutting down.
    Closed,
}

/// Load a torrent. The duplicate check and the insertion happen under one
/// write lock, so two sources adding the same torrent at once load it once.
pub fn insert(torrent: Torrent) -> Result<Arc<Slot>, Rejected> {
    let mut list = TORRENTS.write().unwrap_or_else(PoisonError::into_inner);
    if CLOSED.load(Ordering::SeqCst) {
        return Err(Rejected::Closed);
    }
    if list.iter().any(|s| s.info_hash == torrent.info_hash) {
        return Err(Rejected::Duplicate);
    }
    let slot = Arc::new(Slot::new(torrent));
    list.push(slot.clone());
    Ok(slot)
}

/// Unload the torrent with this info hash and hand its slot back (to announce
/// it stopped).
pub fn take(info_hash: &[u8; 20]) -> Option<Arc<Slot>> {
    let mut list = TORRENTS.write().unwrap_or_else(PoisonError::into_inner);
    let index = list.iter().position(|s| s.info_hash == *info_hash)?;
    Some(list.remove(index))
}

/// Shutdown has begun: nothing new is loaded or announced, except `stopped`.
pub fn is_closed() -> bool {
    CLOSED.load(Ordering::SeqCst)
}

/// Unload every torrent for good (shutdown) and hand the slots back.
pub fn close() -> Vec<Arc<Slot>> {
    let mut list = TORRENTS.write().unwrap_or_else(PoisonError::into_inner);
    CLOSED.store(true, Ordering::SeqCst);
    std::mem::take(&mut *list)
}
