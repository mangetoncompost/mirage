//! The bridge from the dashboard to the engine: the global pause flag and the
//! command channel its keys use.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc::UnboundedSender;

/// Global pause: when true, no upload is declared (announces still go out, at
/// their usual cadence, so the tracker keeps seeing the client). Checked in
/// `Torrent::can_upload`.
static PAUSED: AtomicBool = AtomicBool::new(false);

/// Commands the dashboard sends; `engine::process_commands` applies them.
pub static CMD: OnceLock<UnboundedSender<Cmd>> = OnceLock::new();

#[inline]
pub fn is_paused() -> bool {
    PAUSED.load(Ordering::Relaxed)
}

#[inline]
pub fn set_paused(p: bool) {
    PAUSED.store(p, Ordering::Relaxed);
}

#[inline]
pub fn toggle_paused() -> bool {
    !PAUSED.fetch_xor(true, Ordering::Relaxed)
}

/// Send a command to the engine (no-op if the engine isn't running, e.g. tests).
pub fn send(cmd: Cmd) {
    if let Some(tx) = CMD.get() {
        let _ = tx.send(cmd);
    }
}

/// Changes applied by the engine task, never on the key thread.
#[derive(Debug, Clone)]
pub enum Cmd {
    /// Copy these `.torrent` files into the torrent folder (dropped or pasted
    /// onto the dashboard).
    Import(Vec<PathBuf>),
    /// Remove a torrent: its file moves to `removed/`, then it stops.
    Remove([u8; 20]),
    /// Announce a torrent now.
    ForceAnnounce([u8; 20]),
    /// Rebuild the emulated client (new key, new peer id).
    ReinitClient,
    /// Write the current config to the config file.
    SaveConfig,
    /// Write the session to a timestamped JSON file, path to the clipboard.
    ExportSnapshot,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_returns_the_new_state() {
        let before = is_paused();
        assert_eq!(toggle_paused(), !before);
        assert_eq!(toggle_paused(), before);
        assert_eq!(is_paused(), before);
    }
}
