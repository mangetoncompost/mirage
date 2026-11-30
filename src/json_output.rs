//! The session document: the stats file (`output_stats`, rewritten after each
//! scheduler pass when something changed) and the dashboard's export (`e`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tracing::warn;

use crate::registry::Slot;
use crate::ui::{EventKind, emit};
use crate::utils::{json_string, write_atomic};

/// The document last written, so an unchanged session is not rewritten.
static WRITTEN: Mutex<String> = Mutex::new(String::new());
/// The last write failed (reported once, not on every pass).
static FAILING: AtomicBool = AtomicBool::new(false);

/// The session as JSON: start time, client, upload band, torrents, total.
pub fn session_json(slots: &[Arc<Slot>]) -> String {
    let started = crate::STARTED
        .get()
        .copied()
        .unwrap_or_else(std::time::SystemTime::now);
    let client = crate::config::client()
        .map(|c| c.name.clone())
        .unwrap_or_default();
    let cfg = crate::CONFIG.load();
    let mut total: u64 = 0;
    let torrents: Vec<String> = slots
        .iter()
        .map(|slot| {
            let t = slot.lock();
            total = total.saturating_add(t.uploaded);
            t.to_json()
        })
        .collect();
    format!(
        "{{\"started\":{},\"client\":{},\"min_upload_rate\":{},\"max_upload_rate\":{},\
         \"torrents\":[\n{}\n],\"total_uploaded\":{total}}}",
        json_string(&crate::clock::rfc3339(started)),
        json_string(&client),
        cfg.min_upload_rate,
        cfg.max_upload_rate,
        torrents.join(",\n"),
    )
}

/// Rewrite the stats file, when one is configured and the session changed.
pub async fn write(slots: &[Arc<Slot>]) {
    let Some(path) = crate::CONFIG.load().output_stats.clone() else {
        return;
    };
    let doc = session_json(slots);
    if *WRITTEN.lock().unwrap_or_else(PoisonError::into_inner) == doc {
        return;
    }
    let bytes = doc.clone();
    let target = path.clone();
    let result = tokio::task::spawn_blocking(move || write_atomic(&target, bytes.as_bytes()))
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e)));
    match result {
        Ok(()) => {
            *WRITTEN.lock().unwrap_or_else(PoisonError::into_inner) = doc;
            FAILING.store(false, Ordering::Relaxed);
        }
        Err(e) => {
            if !FAILING.swap(true, Ordering::Relaxed) {
                warn!("Cannot write {}: {e}", path.display());
                emit(EventKind::Error, "stats", format!("cannot write: {e}"));
            }
        }
    }
}
