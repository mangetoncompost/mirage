//! Active-view + row-selection state for the TTY dashboard's four tabs.
//!
//! The key reader runs on a detached OS thread (see [`super::keys`]) while the
//! frame is built on a tokio task (see [`super::mod::run`]); they never share a
//! lock, so the bridge between "user pressed a key" and "render this view" is a
//! set of process-global atomics.
//!
//! Overlay state (help, detail card, confirmation) lives in [`super::overlay`],
//! independent of the tab index.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};

/// The tabs, in order; keys 1 to 4 select them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(usize)]
pub enum View {
    /// The torrent list and the event feed.
    Torrents = 0,
    /// Upload and download bands, edited live.
    Speeds = 1,
    /// Cumulative upload graph.
    Ratio = 2,
    /// Emulated client, network and config file.
    Settings = 3,
}

impl View {
    pub const ALL: [View; 4] = [View::Torrents, View::Speeds, View::Ratio, View::Settings];

    pub fn from_index(i: usize) -> View {
        View::ALL[i.min(View::ALL.len() - 1)]
    }
}

/// Selected tab index.
static ACTIVE_VIEW: AtomicUsize = AtomicUsize::new(0);
/// Selected row: a torrent on the Torrents tab, a setting on the Speeds tab.
static SEL: AtomicUsize = AtomicUsize::new(0);
/// Multi-selected torrent info-hashes. Empty = no batch selection.
/// Cleared on tab switch (set_view) so a stale set never targets dead torrents.
static MARKED: LazyLock<Mutex<HashSet<[u8; 20]>>> = LazyLock::new(Default::default);

/// The current frame's torrent info-hashes, in display order. Published by the
/// render loop each tick so the (lock-free) key thread can resolve the selected
/// row into a `control::Cmd` target without touching the torrents.
static ROWS: Mutex<Vec<[u8; 20]>> = Mutex::new(Vec::new());

/// Render loop → publish the current row identities (called once per tick).
pub fn set_rows(hashes: Vec<[u8; 20]>) {
    if let Ok(mut g) = ROWS.lock() {
        *g = hashes;
    }
}

/// Key thread → number of selectable rows right now.
pub fn row_count() -> usize {
    ROWS.lock().map(|g| g.len()).unwrap_or(0)
}

/// Key thread → info-hash of the currently selected row, if any.
pub fn selected_hash() -> Option<[u8; 20]> {
    ROWS.lock().ok()?.get(sel()).copied()
}

pub fn active_view() -> View {
    View::from_index(ACTIVE_VIEW.load(Ordering::Relaxed))
}

/// Set the active view by 0-based index (clamped to the tabs). Resets row selection
/// so switching tabs never lands on a stale out-of-range row. Also closes any
/// open overlay so leaving a tab doesn't strand the user in a stale overlay.
pub fn set_view(i: usize) {
    ACTIVE_VIEW.store(i.min(View::ALL.len() - 1), Ordering::Relaxed);
    SEL.store(0, Ordering::Relaxed);
    // Close the detail overlay on tab switch (palette/help the key handler closes).
    super::overlay::close_detail();
    // Cancel a pending remove confirmation so leaving the tab never strands it
    // (and never lets a y press on a later tab fire a remove out of context).
    super::overlay::close_confirm_remove();
    // Clear multi-selection so a stale set never targets dead torrents after a tab switch.
    if let Ok(mut g) = MARKED.lock() {
        g.clear();
    }
}

// --- Multi-select helpers ---------------------------------------------

/// Toggle the mark on a torrent. Returns the new mark state.
pub fn toggle_mark(hash: [u8; 20]) -> bool {
    if let Ok(mut g) = MARKED.lock() {
        if g.contains(&hash) {
            g.remove(&hash);
            false
        } else {
            g.insert(hash);
            true
        }
    } else {
        false
    }
}

/// Mark all currently visible torrents (from ROWS).
pub fn mark_all() {
    let rows = ROWS.lock().ok().map(|g| g.clone()).unwrap_or_default();
    if let Ok(mut g) = MARKED.lock() {
        g.extend(rows);
    }
}

/// Clear all marks.
pub fn clear_marks() {
    if let Ok(mut g) = MARKED.lock() {
        g.clear();
    }
}

/// Returns the set of currently marked hashes (POD copy for the snapshot).
pub fn marked_set() -> HashSet<[u8; 20]> {
    MARKED.lock().map(|g| g.clone()).unwrap_or_default()
}

/// Returns the marked hashes as a vec, or falls back to `selected_hash()` if
/// the marked set is empty. The key handler uses this for f/x batch actions.
pub fn marked_or_selected() -> Vec<[u8; 20]> {
    let g = MARKED.lock().ok();
    let marks: Vec<_> = g
        .as_ref()
        .map(|s| s.iter().copied().collect())
        .unwrap_or_default();
    if marks.is_empty() {
        selected_hash().into_iter().collect()
    } else {
        marks
    }
}

/// Cycle to the next/previous tab (wraps around). `delta` is +1 or -1.
pub fn cycle_view(delta: i32) {
    let cur = ACTIVE_VIEW.load(Ordering::Relaxed) as i32;
    let next = (cur + delta).rem_euclid(View::ALL.len() as i32) as usize;
    set_view(next);
}

pub fn sel() -> usize {
    SEL.load(Ordering::Relaxed)
}

/// Move the selection by `delta`, clamped to `0..max` (max = row count). A `max`
/// of 0 keeps selection at 0.
pub fn bump_sel(delta: i32, max: usize) {
    if max == 0 {
        SEL.store(0, Ordering::Relaxed);
        return;
    }
    let cur = SEL.load(Ordering::Relaxed) as i32;
    let next = (cur + delta).clamp(0, max as i32 - 1) as usize;
    SEL.store(next, Ordering::Relaxed);
}

/// Clamp the stored selection into `0..max` (called by the render loop after it
/// learns the live row count, so a shrunk list never points past the end).
pub fn clamp_sel(max: usize) {
    if max == 0 {
        SEL.store(0, Ordering::Relaxed);
    } else {
        let cur = SEL.load(Ordering::Relaxed);
        if cur >= max {
            SEL.store(max - 1, Ordering::Relaxed);
        }
    }
}
