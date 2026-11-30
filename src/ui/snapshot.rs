//! Snapshots of the shared state (torrents, client, start time) as plain data
//! for the renderer. Each torrent's lock is held only while its fields are
//! copied, never across I/O, so the renderer never waits on the network and
//! every row is always complete.

use std::collections::HashSet;

use crate::torrent::{ScheduleReason, WireCapture};
use crate::ui::events::UiEvent;

/// Copy of one torrent for one frame. No borrows, no locks.
#[derive(Clone)]
pub struct TorrentView {
    pub name: String,
    pub info_hash: [u8; 20], // resolves the selected row into a command target
    pub seeders: u16,
    pub leechers: u16,
    pub up_speed: u32,         // bytes/s, the curve's instantaneous value
    pub uploaded: u64,         // total bytes, including the window not yet announced
    pub length: u64,           // total torrent size (bytes): ratio denominator, detail card
    pub secs_to_announce: u64, // seconds until the next announce
    pub error_count: u16,
    pub downloading: bool, // still in the simulated download phase
    pub schedule_reason: ScheduleReason,
    pub dl_percent: u8, // 0..=100 download progress
    /// Tracker URLs and the last announce exchange: copied only for the torrent
    /// whose detail card is open, the only place they are shown.
    pub urls: Vec<String>,
    pub last_wire: Option<WireCapture>,
}

/// Severity of a plausibility finding. Ordered so the worst can be picked out.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum PlausibilityLevel {
    Ok,
    Suspect,
    Implausible,
}

/// One finding from the plausibility linter. `subject` is a torrent name or
/// "session" for the global checks. POD: no locks, computed once per tick.
#[derive(Clone)]
pub struct PlausibilityFlag {
    pub level: PlausibilityLevel,
    pub subject: String,
    pub reason: String,
}

// Linter thresholds (v1, hard-coded). Tuned from how private trackers flag
// fakes: implausibly large totals relative to torrent size, instantaneous speed
// above a believable home line, and a swarm-vs-speed mismatch. See the audit
// notes; these can move to config later without changing the call sites.
//
// A seeding torrent whose declared upload exceeds this multiple of its own size
// is suspect (you rarely upload 10x a torrent's bytes to one swarm) and very
// implausible past the higher multiple.
const RATIO_SUSPECT_X: u64 = 10;
const RATIO_IMPLAUSIBLE_X: u64 = 25;
// Instantaneous speed above this fraction of the configured home-line cap, to a
// near-empty swarm, is a classic tell. We treat "near-empty" as <= this many
// leechers.
const LONELY_SWARM_LEECHERS: u16 = 1;
// Fraction of max_upload_rate considered "fast" for the lonely-swarm check, in
// percent (so no float const).
const FAST_FRACTION_PCT: u64 = 50;

/// Run the plausibility linter over the snapshotted rows. Pure: arithmetic over
/// the POD rows plus the configured upload cap. Returns findings worst-first;
/// an all-OK session yields a single `Ok` summary flag so the overlay is never
/// blank. Resolved in `render_once`, stored on `Frame`, read by `build_frame`.
pub fn lint_plausibility(rows: &[TorrentView], max_upload_rate: u32) -> Vec<PlausibilityFlag> {
    let mut flags: Vec<PlausibilityFlag> = Vec::new();
    let cap = max_upload_rate as u64;
    let fast = cap.saturating_mul(FAST_FRACTION_PCT) / 100;

    for tv in rows {
        // Upload total far past the torrent's own size (seeding torrents only;
        // a downloading torrent has not declared a full length yet).
        if !tv.downloading && tv.length > 0 {
            let mult = tv.uploaded / tv.length;
            if mult >= RATIO_IMPLAUSIBLE_X {
                flags.push(PlausibilityFlag {
                    level: PlausibilityLevel::Implausible,
                    subject: tv.name.clone(),
                    reason: format!("uploaded {mult}x the torrent size"),
                });
            } else if mult >= RATIO_SUSPECT_X {
                flags.push(PlausibilityFlag {
                    level: PlausibilityLevel::Suspect,
                    subject: tv.name.clone(),
                    reason: format!("uploaded {mult}x the torrent size"),
                });
            }
        }
        // Fast upload to a near-empty swarm: physically implausible.
        if cap > 0 && tv.up_speed as u64 >= fast && tv.leechers <= LONELY_SWARM_LEECHERS {
            flags.push(PlausibilityFlag {
                level: PlausibilityLevel::Suspect,
                subject: tv.name.clone(),
                reason: format!(
                    "{} L upload near line speed with {} leecher(s)",
                    crate::utils::format_bytes(tv.up_speed),
                    tv.leechers
                ),
            });
        }
    }

    // Worst findings first, then by subject for a stable order.
    flags.sort_by(|a, b| {
        b.level
            .cmp(&a.level)
            .then_with(|| a.subject.cmp(&b.subject))
    });

    if flags.is_empty() {
        flags.push(PlausibilityFlag {
            level: PlausibilityLevel::Ok,
            subject: String::from("session"),
            reason: String::from("nothing looks implausible"),
        });
    }
    flags
}

#[derive(Clone)]
pub struct ClientView {
    pub name: String,
    pub peer_id: String,
    pub key: u32, // fake_torrent_client::Client.key is u32
    pub user_agent: String,
    /// The announce query as sent, torrent-specific values shown as `…`.
    pub sample_query: String,
}

/// Everything render.rs needs for one frame. Pure data.
pub struct Frame {
    pub client: Option<ClientView>,
    pub started: chrono::DateTime<chrono::Utc>,
    pub now: chrono::DateTime<chrono::Utc>,
    pub rows: Vec<TorrentView>,
    /// The torrent whose detail card is open, and whether it shows the wire.
    pub detail: Option<[u8; 20]>,
    pub wire: bool,
    /// The torrents a pending remove confirmation names.
    pub confirm: Vec<[u8; 20]>,
    /// Plausibility linter findings, worst-first. Always computed (cheap) so the
    /// `!` overlay opens without a tick of lag. Read only by `build_frame`.
    pub plausibility: Vec<PlausibilityFlag>,
    /// The latest events, as many as the dashboard's feed pane holds.
    pub feed: Vec<UiEvent>,
    /// Terminal height in rows. Every view pads its body up to this (minus the
    /// footer) so the box fills the whole window - no blank rows below it.
    pub term_h: usize,
    pub spinner: usize,
    /// `(seconds_since_started, cumulative_uploaded_bytes)` samples, oldest
    /// first - copied from the lock-light history ring by `render_once`. Feeds
    /// the cumulative-upload graph. Empty until the first tick records a sample.
    pub up_history: Vec<(i64, u64)>,
    /// Stable per-session peak of the fastest single-torrent upload speed
    /// (bytes/s), used as the per-row meter bars' denominator so they don't
    /// rescale (visually "jump") when the fastest torrent stops.
    pub frame_peak_speed: u64,
    /// Whether a ratio milestone was just crossed this tick (the footer flashes).
    pub celebrate: bool,
    /// Label for the celebration footer line (e.g. "ratio 2.0× !").
    pub celebrate_label: String,
    /// Projected seconds until the next ratio milestone, computed in
    /// `render_once` from the average credited rate over the history window.
    /// `None` when there is nothing seeding, the rate is non-positive, or the
    /// highest milestone is already reached. Rendered on the ratio tab.
    pub eta_next_milestone_secs: Option<u64>,
    /// Label for the next milestone the ETA targets (e.g. "2.0×"). Empty when
    /// `eta_next_milestone_secs` is `None`.
    pub next_milestone_label: String,
    /// The set of multi-selected torrent hashes. POD copy snapshotted
    /// once per tick; `build_frame` reads only this copy - never MARKED directly.
    pub marked: HashSet<[u8; 20]>,
}

/// One row per torrent. `detail` names the torrent whose card is open: only
/// its URLs and wire exchange are copied (the card is their only reader).
pub fn snapshot_torrents(detail: Option<[u8; 20]>) -> Vec<TorrentView> {
    crate::registry::all()
        .iter()
        .map(|slot| {
            let t = slot.lock();
            let open = detail == Some(t.info_hash);
            // Display-only projection of download progress between the
            // scheduler's ticks (dl_state itself only advances there).
            let projected = if t.is_seeding() {
                t.length
            } else if !t.started_sent {
                t.declared_downloaded()
            } else {
                let gained = (t.dl_last_tick.elapsed().as_secs_f64() * t.dl_rate as f64) as u64;
                t.declared_downloaded().saturating_add(gained).min(t.length)
            };
            let dl_percent = if t.length == 0 {
                100
            } else {
                (projected as u128 * 100 / t.length as u128) as u8
            };
            TorrentView {
                name: t.name.clone(),
                info_hash: t.info_hash,
                seeders: t.seeders,
                leechers: t.leechers,
                // The same curve that backs the declared integral; 0 while
                // downloading (can_upload() is false then).
                up_speed: t
                    .speed_at(t.origin.elapsed().as_secs_f64())
                    .round()
                    .min(u32::MAX as f64) as u32,
                // The announced total plus the window the next announce will
                // declare, so the total climbs live instead of jumping every
                // half hour. Display only: t.uploaded is untouched.
                uploaded: t.uploaded.saturating_add(t.pending_upload()),
                length: t.length,
                secs_to_announce: t.secs_to_announce(),
                error_count: t.error_count,
                downloading: !t.is_seeding(),
                schedule_reason: t.schedule_reason,
                dl_percent,
                urls: if open { t.urls.clone() } else { Vec::new() },
                last_wire: if open { t.last_wire.clone() } else { None },
            }
        })
        .collect()
}

pub fn snapshot_client() -> Option<ClientView> {
    let client = crate::config::client()?;
    let cfg = crate::CONFIG.load();
    let sample = crate::announcer::Request {
        info_hash: [0; 20],
        info_hash_urlencoded: String::from("…"),
        downloaded: 0,
        left: 0,
        uploaded: 0,
        event: Some(crate::announcer::Event::Started),
        port: cfg.port,
        numwant: cfg.numwant.unwrap_or(client.num_want),
    };
    let sample_query = crate::announcer::http::build_url("", &sample, &client)
        .replace("uploaded=0", "uploaded=…")
        .replace("downloaded=0", "downloaded=…")
        .replace("left=0", "left=…");
    Some(ClientView {
        name: client.name.clone(),
        peer_id: client.peer_id.clone(),
        key: client.key,
        user_agent: client.user_agent.clone(),
        sample_query,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Minimal seeding-torrent row for the pure aggregation/linter helpers.
    fn row(
        name: &str,
        url: &str,
        up_speed: u32,
        uploaded: u64,
        length: u64,
        leechers: u16,
    ) -> TorrentView {
        TorrentView {
            name: name.to_string(),
            info_hash: [0u8; 20],
            seeders: 3,
            leechers,
            up_speed,
            uploaded,
            length,
            secs_to_announce: 900,
            error_count: 0,
            downloading: false,
            schedule_reason: ScheduleReason::Interval,
            dl_percent: 100,
            urls: if url.is_empty() {
                Vec::new()
            } else {
                vec![url.to_string()]
            },
            last_wire: None,
        }
    }

    #[test]
    fn lint_flags_oversized_upload() {
        // uploaded 30x size => implausible.
        let rows = vec![row("huge", "http://t/a", 0, 3000, 100, 5)];
        let flags = lint_plausibility(&rows, 2_097_152);
        assert_eq!(flags[0].level, PlausibilityLevel::Implausible);
    }

    #[test]
    fn lint_flags_fast_upload_to_empty_swarm() {
        // Near line speed (1.5 MiB/s on a 2 MiB/s cap) to a single leecher.
        let rows = vec![row("lonely", "http://t/a", 1_572_864, 100, 100_000, 1)];
        let flags = lint_plausibility(&rows, 2_097_152);
        assert!(flags.iter().any(|f| f.level == PlausibilityLevel::Suspect));
    }

    #[test]
    fn lint_clean_session_yields_ok_summary() {
        let rows = vec![row("fine", "http://t/a", 1000, 150, 100, 20)];
        let flags = lint_plausibility(&rows, 2_097_152);
        assert_eq!(flags.len(), 1);
        assert_eq!(flags[0].level, PlausibilityLevel::Ok);
    }
}
