//! Announce rounds. A round declares one torrent's upload window to each of
//! its trackers: it freezes what it declares under the torrent's lock, talks
//! to the trackers with no lock held, then applies their answers under the
//! lock. Only the scheduler starts regular rounds; removal and shutdown send
//! `stopped`.

pub mod http;
pub mod scheduler;
pub mod udp;

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fake_torrent_client::Client;
use tokio::sync::Semaphore;
use tracing::{debug, info, warn};
use url::{Host, Url};

use crate::registry::Slot;
use crate::torrent::{ScheduleReason, Torrent, WireCapture};
use crate::ui::{EventKind, emit};
use crate::utils::{format_bytes_u64, redact_url};

/// The optional announce event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// The first request to a tracker.
    Started,
    /// Sent once, when the download finishes. Never for a torrent that started
    /// complete.
    Completed,
    /// Sent when the torrent is removed or Mirage exits.
    Stopped,
}

impl Event {
    pub fn as_str(self) -> &'static str {
        match self {
            Event::Started => "started",
            Event::Completed => "completed",
            Event::Stopped => "stopped",
        }
    }
}

/// What one round declares, frozen under the torrent's lock before any I/O.
#[derive(Debug, Clone)]
pub struct Request {
    pub info_hash: [u8; 20],
    pub info_hash_urlencoded: String,
    pub downloaded: u64,
    pub left: u64,
    pub uploaded: u64,
    pub event: Option<Event>,
    pub port: u16,
    pub numwant: u16,
}

/// A tracker's answer to an announce.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Reply {
    pub interval: Option<u64>,
    pub min_interval: Option<u64>,
    pub seeders: Option<u64>,
    pub leechers: Option<u64>,
    pub warning: Option<String>,
}

/// Why a tracker did not take an announce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnnounceError {
    /// The tracker answered with a refusal (`failure reason`, UDP error).
    Refused(String),
    /// The tracker could not be reached: name resolution, connection, socket.
    Unreachable(String),
    /// No answer in time.
    Timeout,
    /// The answer is not a tracker response (an HTML error page, garbage).
    BadResponse(String),
}

impl fmt::Display for AnnounceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AnnounceError::Refused(reason) => write!(f, "refused: {reason}"),
            AnnounceError::Unreachable(why) => write!(f, "unreachable: {why}"),
            AnnounceError::Timeout => f.write_str("timed out"),
            AnnounceError::BadResponse(what) => write!(f, "bad response: {what}"),
        }
    }
}

impl std::error::Error for AnnounceError {}

/// One tracker's result, with the exchange for the wire view.
pub struct Outcome {
    pub result: Result<Reply, AnnounceError>,
    pub wire: WireCapture,
}

/// Sane bounds for a tracker-supplied announce interval (seconds). The value is
/// fully untrusted: a negative number would wedge the torrent, 0 would spin.
pub const MIN_INTERVAL: u64 = 30;
pub const MAX_INTERVAL: u64 = 86_400;
pub const DEFAULT_INTERVAL: u64 = 1_800;

/// Clamp a tracker-supplied interval into the safe range.
pub fn clamp_interval(raw: i64) -> u64 {
    if raw <= 0 {
        DEFAULT_INTERVAL
    } else {
        (raw as u64).clamp(MIN_INTERVAL, MAX_INTERVAL)
    }
}

/// After `started`, a real client reports progress fairly soon instead of
/// waiting the tracker's full interval: the next announce comes 30-90 s later
/// when there is a leecher to upload to.
const WARMUP_SECS: (u64, u64) = (30, 90);
/// Seeding on a live swarm with no leecher yet: look again in 5-10 min rather
/// than up to an hour, so a leecher that appears is noticed.
const RECHECK_SECS: (u64, u64) = (300, 600);
/// Failed rounds back off from one minute, doubling, up to an hour.
const RETRY_BASE_SECS: u64 = 60;
const RETRY_MAX_SECS: u64 = 3_600;

/// Rounds talking to trackers at once. Hundreds of torrents loaded together
/// must not open hundreds of simultaneous requests to one tracker.
const MAX_ROUNDS_IN_FLIGHT: usize = 8;
static IN_FLIGHT: Semaphore = Semaphore::const_new(MAX_ROUNDS_IN_FLIGHT);

/// Can Mirage announce to this tracker URL? HTTP, HTTPS and UDP with a host;
/// mDNS `.local` names are refused.
pub fn is_supported_url(url_str: &str) -> bool {
    let Ok(url) = Url::parse(url_str) else {
        debug!("Unparseable tracker URL skipped");
        return false;
    };
    if !matches!(url.scheme(), "http" | "https" | "udp") {
        debug!("Unsupported tracker scheme skipped: {}", url.scheme());
        return false;
    }
    match url.host() {
        Some(Host::Domain(domain)) => domain.rsplit('.').next() != Some("local"),
        Some(Host::Ipv4(_) | Host::Ipv6(_)) => true,
        None => false,
    }
}

/// The event the next round of this torrent carries, if any.
pub fn next_event(t: &Torrent) -> Option<Event> {
    if !t.started_sent {
        Some(Event::Started)
    } else if t.is_seeding() && !t.completed_sent {
        Some(Event::Completed)
    } else {
        None
    }
}

/// One announce round. The caller holds `slot.round`, so two rounds of a
/// torrent never overlap.
pub async fn run_round(slot: &Slot, event: Option<Event>) -> bool {
    let Some(client) = crate::config::client() else {
        return false;
    };
    // Stopped skips the queue: it is one short request per torrent, and at
    // exit every torrent sends it within a few seconds.
    let _permit = match event {
        Some(Event::Stopped) => None,
        _ => IN_FLIGHT.acquire().await.ok(),
    };
    // A round still queued when shutdown began would announce after (or
    // instead of) `stopped`: it is dropped.
    if event != Some(Event::Stopped) && crate::registry::is_closed() {
        return false;
    }
    let (request, urls, name, window_end) = {
        let mut t = slot.lock();
        t.compute_speeds();
        prepare(&t, event, &client)
    };
    emit(
        EventKind::AnnounceSent,
        &name,
        match event {
            Some(e) => format!("{} tracker(s) [{}]", urls.len(), e.as_str()),
            None => format!("{} tracker(s)", urls.len()),
        },
    );
    let mut outcomes = Vec::with_capacity(urls.len());
    for url in &urls {
        let outcome = if url
            .get(..6)
            .is_some_and(|s| s.eq_ignore_ascii_case("udp://"))
        {
            udp::announce(url, &request, &client).await
        } else {
            http::announce(url, &request, &client).await
        };
        outcomes.push((url.as_str(), outcome));
    }
    let mut t = slot.lock();
    apply(&mut t, &request, window_end, outcomes)
}

/// Freeze what this round declares. `started` covers no upload; `completed`
/// covers the download, when nothing could be uploaded: both declare 0.
fn prepare(
    t: &Torrent,
    event: Option<Event>,
    client: &Client,
) -> (Request, Vec<String>, String, Instant) {
    let cfg = crate::CONFIG.load();
    let uploaded = match event {
        Some(Event::Started | Event::Completed) => 0,
        _ => t.pending_upload(),
    };
    let numwant = match event {
        Some(Event::Stopped) => client.num_want_on_stop,
        _ => cfg.numwant.unwrap_or(client.num_want),
    };
    let request = Request {
        info_hash: t.info_hash,
        info_hash_urlencoded: t.info_hash_urlencoded.clone(),
        downloaded: t.declared_downloaded(),
        left: t.declared_left(),
        uploaded,
        event,
        port: cfg.port,
        numwant,
    };
    (request, t.urls.clone(), t.name.clone(), Instant::now())
}

/// Apply the trackers' answers. One accepting tracker is enough: the window
/// is credited once (every tracker was sent the same one), counts and
/// intervals are merged, and the next announce is scheduled.
fn apply(
    t: &mut Torrent,
    request: &Request,
    window_end: Instant,
    outcomes: Vec<(&str, Outcome)>,
) -> bool {
    let mut merged: Option<Reply> = None;
    for (url, outcome) in outcomes {
        t.last_wire = Some(outcome.wire);
        match outcome.result {
            Ok(reply) => {
                if let Some(w) = &reply.warning {
                    warn!("{}: {} warns: {w}", t.name, redact_url(url));
                    emit(EventKind::Error, &t.name, format!("tracker warning: {w}"));
                }
                merged = Some(match merged {
                    None => reply,
                    Some(m) => Reply {
                        interval: m.interval.max(reply.interval),
                        min_interval: m.min_interval.max(reply.min_interval),
                        seeders: m.seeders.max(reply.seeders),
                        leechers: m.leechers.max(reply.leechers),
                        warning: None,
                    },
                });
            }
            Err(e) => {
                warn!("{}: announce to {} failed: {e}", t.name, redact_url(url));
                emit(EventKind::Error, &t.name, e.to_string());
            }
        }
    }

    let Some(reply) = merged else {
        t.error_count = t.error_count.saturating_add(1);
        let wait = retry_delay(t.error_count).max(t.min_interval.unwrap_or(0));
        t.schedule_in(jitter(wait), ScheduleReason::Retry);
        return false;
    };

    t.uploaded = t.uploaded.saturating_add(request.uploaded);
    t.last_announce = window_end;
    t.error_count = 0;
    if let Some(s) = reply.seeders {
        t.seeders = s.min(u16::MAX as u64) as u16;
    }
    if let Some(l) = reply.leechers {
        t.leechers = l.min(u16::MAX as u64) as u16;
    }
    t.interval = reply.interval.unwrap_or(DEFAULT_INTERVAL);
    t.min_interval = reply.min_interval;
    match request.event {
        Some(Event::Started) => {
            t.started_sent = true;
            // The download begins now that the swarm is known.
            t.dl_last_tick = window_end;
        }
        Some(Event::Completed) => t.completed_sent = true,
        Some(Event::Stopped) => t.started_sent = false,
        None => {}
    }
    info!(
        "Announced {}: event={:?} uploaded=+{} downloaded={} left={} seeders={} leechers={} interval={}s",
        t.name,
        request.event,
        format_bytes_u64(request.uploaded),
        request.downloaded,
        request.left,
        t.seeders,
        t.leechers,
        t.interval
    );
    if request.uploaded > 0 {
        emit(
            EventKind::UploadTick,
            &t.name,
            format!("+{}", format_bytes_u64(request.uploaded)),
        );
    }
    emit(
        EventKind::PeersUpdated,
        &t.name,
        format!("S:{} L:{} int:{}s", t.seeders, t.leechers, t.interval),
    );

    if request.event != Some(Event::Stopped) {
        let floor = t.min_interval.unwrap_or(0);
        if next_event(t).is_some() {
            // `completed` still owed (the download ended before `started` went
            // through): send it as soon as the tracker allows.
            t.schedule_in(floor, ScheduleReason::Event);
        } else {
            t.schedule_in(jitter(t.interval.max(floor)), ScheduleReason::Interval);
            if request.event == Some(Event::Started) {
                warmup(t);
            } else {
                recheck(t);
            }
        }
    }
    true
}

/// Backoff after `errors` consecutive failed rounds: 1, 2, 4... min, capped.
fn retry_delay(errors: u16) -> u64 {
    let doublings = u32::from(errors.saturating_sub(1)).min(6);
    (RETRY_BASE_SECS << doublings).min(RETRY_MAX_SECS)
}

/// Spread an interval by ±5% so torrents loaded together drift apart instead
/// of announcing in lockstep.
fn jitter(secs: u64) -> u64 {
    if secs < 20 {
        return secs;
    }
    let range = secs / 20;
    secs - range + fastrand::u64(0..=range * 2)
}

/// Bring the next announce forward to a random delay in `[lo, hi]`, never
/// below the tracker's min interval, never later than already planned.
fn shorten(t: &mut Torrent, (lo, hi): (u64, u64), reason: ScheduleReason) {
    let delay = fastrand::u64(lo..=hi).max(t.min_interval.unwrap_or(0));
    if delay < t.wait_secs {
        t.schedule_in(delay, reason);
    }
}

fn warmup(t: &mut Torrent) {
    if t.can_upload() {
        shorten(t, WARMUP_SECS, ScheduleReason::Warmup);
    } else {
        recheck(t);
    }
}

fn recheck(t: &mut Torrent) {
    if t.is_seeding()
        && !crate::control::is_paused()
        && !t.can_upload()
        && (t.seeders > 0 || t.leechers > 0)
    {
        shorten(t, RECHECK_SECS, ScheduleReason::Recheck);
    }
}

/// Announce `stopped` for a torrent that is no longer loaded (once a tracker
/// saw it start), after any round in flight.
pub async fn stop(slot: Arc<Slot>) {
    let round = slot.round.lock().await;
    let started = slot.lock().started_sent;
    if started {
        run_round(&slot, Some(Event::Stopped)).await;
    }
    drop(round);
    let t = slot.lock();
    info!(
        "Stopped {}: uploaded={}, seeders={}, leechers={}",
        t.name,
        format_bytes_u64(t.uploaded),
        t.seeders,
        t.leechers
    );
    emit(
        EventKind::Removed,
        &t.name,
        format!("removed, up {}", format_bytes_u64(t.uploaded)),
    );
}

/// Announce `stopped` for every torrent at once, giving up after `limit`: a
/// dead tracker must not hold the exit.
pub async fn stop_all(slots: &[Arc<Slot>], limit: Duration) {
    let mut set = tokio::task::JoinSet::new();
    for slot in slots {
        set.spawn(stop(slot.clone()));
    }
    let all_done = async { while set.join_next().await.is_some() {} };
    if tokio::time::timeout(limit, all_done).await.is_err() {
        warn!("Some trackers did not answer the stopped announce in time");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::torrent::DownloadState;
    use crate::torrent::tests::sample;

    fn ok(reply: Reply) -> Outcome {
        Outcome {
            result: Ok(reply),
            wire: WireCapture {
                proto: "HTTP",
                req: String::new(),
                status: String::new(),
                resp: String::new(),
            },
        }
    }

    fn failed() -> Outcome {
        Outcome {
            result: Err(AnnounceError::Timeout),
            wire: WireCapture {
                proto: "UDP",
                req: String::new(),
                status: String::new(),
                resp: String::new(),
            },
        }
    }

    fn request(uploaded: u64, event: Option<Event>) -> Request {
        Request {
            info_hash: [0; 20],
            info_hash_urlencoded: String::new(),
            downloaded: 0,
            left: 0,
            uploaded,
            event,
            port: 6881,
            numwant: 80,
        }
    }

    #[test]
    fn interval_clamp_rejects_hostile_values() {
        assert_eq!(clamp_interval(-1), DEFAULT_INTERVAL);
        assert_eq!(clamp_interval(0), DEFAULT_INTERVAL);
        assert_eq!(clamp_interval(1), MIN_INTERVAL);
        assert_eq!(clamp_interval(10_000_000), MAX_INTERVAL);
        assert_eq!(clamp_interval(1800), 1800);
    }

    #[test]
    fn upload_is_credited_once_whatever_the_tracker_count() {
        let mut t = sample(1000, DownloadState::Seeding);
        let reply = Reply {
            interval: Some(1800),
            seeders: Some(5),
            leechers: Some(3),
            ..Reply::default()
        };
        let outcomes = vec![
            ("http://a.example/announce", ok(reply.clone())),
            ("http://b.example/announce", ok(reply.clone())),
            ("udp://c.example:80", ok(reply)),
        ];
        assert!(apply(
            &mut t,
            &request(1000, None),
            Instant::now(),
            outcomes
        ));
        assert_eq!(t.uploaded, 1000);
    }

    #[test]
    fn counts_and_intervals_merge_to_the_safest_value() {
        let mut t = sample(1000, DownloadState::Seeding);
        let outcomes = vec![
            (
                "http://a.example/announce",
                ok(Reply {
                    interval: Some(900),
                    min_interval: Some(300),
                    seeders: Some(10),
                    leechers: Some(1),
                    ..Reply::default()
                }),
            ),
            (
                "http://b.example/announce",
                ok(Reply {
                    interval: Some(2400),
                    leechers: Some(0),
                    ..Reply::default()
                }),
            ),
            ("udp://c.example:80", failed()),
        ];
        assert!(apply(&mut t, &request(0, None), Instant::now(), outcomes));
        assert_eq!((t.seeders, t.leechers), (10, 1));
        assert_eq!(t.interval, 2400);
        assert_eq!(t.min_interval, Some(300));
        assert_eq!(t.error_count, 0);
    }

    #[test]
    fn a_reply_without_interval_never_means_announce_at_once() {
        let mut t = sample(1000, DownloadState::Seeding);
        t.interval = 0;
        let outcomes = vec![("http://a.example/announce", ok(Reply::default()))];
        assert!(apply(&mut t, &request(0, None), Instant::now(), outcomes));
        assert_eq!(t.interval, DEFAULT_INTERVAL);
        assert!(t.secs_to_announce() >= DEFAULT_INTERVAL * 19 / 20 - 1);
    }

    #[test]
    fn failures_back_off_and_keep_the_window() {
        let mut t = sample(1000, DownloadState::Seeding);
        let window_start = t.last_announce;
        for (round, expected) in [(1u16, 60u64), (2, 120), (3, 240)] {
            let outcomes = vec![("udp://c.example:80", failed())];
            assert!(!apply(
                &mut t,
                &request(500, None),
                Instant::now(),
                outcomes
            ));
            assert_eq!(t.error_count, round);
            assert_eq!(t.schedule_reason, ScheduleReason::Retry);
            let wait = t.secs_to_announce();
            assert!(
                wait >= expected * 19 / 20 - 1 && wait <= expected * 21 / 20,
                "round {round}: {wait}s"
            );
        }
        // Nothing was credited, and the window still starts where it did.
        assert_eq!(t.uploaded, 0);
        assert_eq!(t.last_announce, window_start);
        assert_eq!(retry_delay(50), RETRY_MAX_SECS);
    }

    #[test]
    fn events_mark_the_torrent_only_once_accepted() {
        let mut t = sample(1000, DownloadState::Seeding);
        t.started_sent = false;
        t.completed_sent = false;
        let outcomes = vec![("udp://c.example:80", failed())];
        apply(
            &mut t,
            &request(0, Some(Event::Started)),
            Instant::now(),
            outcomes,
        );
        assert!(!t.started_sent);
        assert_eq!(next_event(&t), Some(Event::Started));

        let outcomes = vec![("http://a.example/announce", ok(Reply::default()))];
        apply(
            &mut t,
            &request(0, Some(Event::Started)),
            Instant::now(),
            outcomes,
        );
        assert!(t.started_sent);
        // Still owed: completed is scheduled straight away, not after an interval.
        assert_eq!(next_event(&t), Some(Event::Completed));
        assert_eq!(t.schedule_reason, ScheduleReason::Event);
        assert_eq!(t.secs_to_announce(), 0);

        let outcomes = vec![("http://a.example/announce", ok(Reply::default()))];
        apply(
            &mut t,
            &request(0, Some(Event::Completed)),
            Instant::now(),
            outcomes,
        );
        assert_eq!(next_event(&t), None);
    }

    #[test]
    fn supported_urls() {
        assert!(is_supported_url("http://some-host.tld/?param=test"));
        assert!(is_supported_url("https://some-host.tld/announce"));
        assert!(is_supported_url("udp://tracker.example.com:1337/announce"));
        assert!(is_supported_url("http://192.168.1.1:8080/announce"));
        assert!(is_supported_url("udp://[2001:db8::1]:6969/announce"));
        assert!(is_supported_url("http://localhost/announce"));
        assert!(!is_supported_url("http://myserver.local/announce"));
        assert!(!is_supported_url("udp://tracker.local:6969/announce"));
        assert!(!is_supported_url("wss://tracker.example.com/announce"));
        assert!(!is_supported_url("not a url"));
    }
}
