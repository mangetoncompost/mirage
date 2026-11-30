//! The dashboard's commands, applied to the running engine. Each takes only
//! short locks and never waits on the network, so a slow tracker never
//! delays the next command.

use std::path::PathBuf;

use tracing::{info, warn};

use crate::announcer::scheduler;
use crate::control::Cmd;
use crate::directory::{self, Imported};
use crate::registry;
use crate::torrent::ScheduleReason;
use crate::ui::{EventKind, emit};

pub async fn process_commands(mut rx: tokio::sync::mpsc::UnboundedReceiver<Cmd>) {
    while let Some(cmd) = rx.recv().await {
        match cmd {
            Cmd::Import(paths) => import(paths).await,
            Cmd::Remove(hash) => directory::request_removal(hash),
            Cmd::ForceAnnounce(hash) => {
                if let Some(slot) = registry::find(&hash) {
                    slot.lock().schedule_in(0, ScheduleReason::Forced);
                    scheduler::wake();
                }
            }
            Cmd::ReinitClient => {
                if let Some(warning) = crate::config::init_client(&crate::CONFIG.load()) {
                    emit(EventKind::Error, "client", warning);
                }
                emit(EventKind::Done, "client", "re-initialised");
            }
            Cmd::SaveConfig => save_config().await,
            Cmd::ExportSnapshot => export().await,
        }
    }
}

/// Copy dropped `.torrent` files into the folder; the scan loads them.
async fn import(paths: Vec<PathBuf>) {
    let dir = crate::CONFIG.load().torrent_dir.clone();
    let results = tokio::task::spawn_blocking(move || {
        paths
            .into_iter()
            .map(|path| {
                let result = directory::import(&path, &dir);
                (path, result)
            })
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    for (path, result) in results {
        let file = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        match result {
            Ok(Imported::Copied { name, .. }) => {
                info!("Imported {}", path.display());
                emit(EventKind::Added, &name, "imported");
            }
            Ok(Imported::AlreadyThere { name }) => {
                emit(EventKind::Added, &name, "already loaded");
            }
            Err(e) => {
                warn!("Cannot import {}: {e}", path.display());
                emit(EventKind::Error, &file, e);
            }
        }
    }
    directory::rescan_now();
}

/// Write the live config (including Speeds-tab edits) to the config file in
/// use: the one given with `-c`, else the default location.
async fn save_config() {
    let Some(path) = crate::config::path()
        .map(PathBuf::from)
        .or_else(crate::config::default_path)
    else {
        emit(EventKind::Error, "config", "no config file location");
        return;
    };
    let text = crate::CONFIG.load().to_toml();
    let target = path.clone();
    let result = tokio::task::spawn_blocking(move || {
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir)?;
        }
        crate::utils::write_atomic(&target, text.as_bytes())
    })
    .await
    .unwrap_or_else(|e| Err(std::io::Error::other(e)));
    match result {
        Ok(()) => {
            info!("Config saved to {}", path.display());
            emit(
                EventKind::Done,
                "config",
                format!("saved to {}", path.display()),
            );
        }
        Err(e) => {
            warn!("Cannot save the config: {e}");
            emit(EventKind::Error, "config", format!("save failed: {e}"));
        }
    }
}

/// Write the session to a timestamped JSON file next to the state file, and
/// put its path on the clipboard (OSC 52).
async fn export() {
    let doc = crate::json_output::session_json(&registry::all());
    let stamp = crate::clock::compact(std::time::SystemTime::now());
    let file = crate::state::dir().join(format!("mirage-{stamp}.json"));
    let target = file.clone();
    let result = tokio::task::spawn_blocking(move || {
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir)?;
        }
        crate::utils::write_atomic(&target, doc.as_bytes())
    })
    .await
    .unwrap_or_else(|e| Err(std::io::Error::other(e)));
    match result {
        Ok(()) => {
            let b64 = crate::utils::base64_encode(file.to_string_lossy().as_bytes());
            crate::ui::draw::queue_clipboard(b64);
            info!("Session exported to {}", file.display());
            emit(
                EventKind::Exported,
                "export",
                format!("→ {}", file.display()),
            );
        }
        Err(e) => {
            warn!("Cannot export the session: {e}");
            emit(EventKind::Error, "export", format!("write failed: {e}"));
        }
    }
}
