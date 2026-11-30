// https://wiki.theory.org/BitTorrentSpecification#Metainfo_File_Structure
// https://wiki.theory.org/BitTorrent_Tracker_Protocol
use std::fmt;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tracing::trace;

use crate::announcer::is_supported_url;
use crate::bencode::{BencodeDecoder, BencodeDecoderError, BencodeValue};
use crate::utils::{get_sha1, json_string, percent_encoding, redact_url};

/// Global upload-speed multiplier ladder, shared lock-free by the render path
/// (display) and the announce path (declared integral). The UP/DOWN arrow keys
/// walk this array and saturate at the ends; index 2 (== 1.0) is the default.
///
/// INVARIANT - coherence ceiling: the top step (8.0) is the ONLY ceiling. We do
/// NOT add a separate per-frame clamp in `speed_at`, because `integrate` has no
/// matching clamp; a clamp in one but not the other would break the
/// "declared bytes == area under the displayed curve" identity. Multiplying both
/// functions by the same scalar keeps them exactly proportional, so the identity
/// holds at every step. 8.0 means the effective peak is at most max_upload_rate*8.
pub const SPEED_STEPS: [f64; 6] = [0.25, 0.5, 1.0, 2.0, 4.0, 8.0];
const DEFAULT_STEP: usize = 2; // == 1.0
pub static SPEED_STEP_IDX: AtomicUsize = AtomicUsize::new(DEFAULT_STEP);

/// A `.torrent` is metadata: even a huge torrent's piece list stays well under
/// this. Anything bigger is not a torrent file, and is not read into memory.
pub const MAX_TORRENT_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Current global speed multiplier. `Relaxed` is correct: a lone scalar with no
/// other memory published alongside it; a one-frame-late read is harmless.
#[inline]
pub fn speed_multiplier() -> f64 {
    SPEED_STEPS[SPEED_STEP_IDX
        .load(Ordering::Relaxed)
        .min(SPEED_STEPS.len() - 1)]
}

/// Walk the multiplier ladder by `delta` (+1 = Up, -1 = Down), saturating at the
/// ends. Called only from the TTY key thread (single writer). Returns the new factor.
pub fn bump_multiplier(delta: isize) -> f64 {
    let cur = SPEED_STEP_IDX.load(Ordering::Relaxed) as isize;
    let next = (cur + delta).clamp(0, SPEED_STEPS.len() as isize - 1) as usize;
    SPEED_STEP_IDX.store(next, Ordering::Relaxed);
    SPEED_STEPS[next]
}

/// Strip control characters from an untrusted torrent name. Removes CR, LF,
/// ESC, and every other `char::is_control()` byte so a hostile `.torrent` name
/// cannot inject terminal escape sequences or break the dashboard layout. Used
/// at the parse trust boundary; printable Unicode (including non-ASCII) is kept.
pub fn sanitize_name(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

/// Errors that can occur when parsing a Torrent struct from Bencode.
#[derive(Debug)]
pub enum TorrentError {
    BencodeError(BencodeDecoderError),
    MissingField(&'static str),
    InvalidFieldType(&'static str),
    ParseError(String), // For general parsing issues (e.g., string to u64)
    Utf8ConversionError(&'static str),
}

impl fmt::Display for TorrentError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            TorrentError::BencodeError(e) => write!(f, "not a torrent file ({e})"),
            TorrentError::MissingField(field) => write!(f, "missing {field}"),
            TorrentError::InvalidFieldType(field) => write!(f, "invalid {field}"),
            TorrentError::ParseError(msg) => write!(f, "{msg}"),
            TorrentError::Utf8ConversionError(field) => write!(f, "{field} is not UTF-8"),
        }
    }
}

impl From<BencodeDecoderError> for TorrentError {
    fn from(err: BencodeDecoderError) -> Self {
        TorrentError::BencodeError(err)
    }
}

/// Per-torrent simulated download phase. A real BitTorrent client leeches a
/// file (left>0, downloaded growing) before it can seed it; declaring upload on
/// a file you never downloaded is the classic ratio-cheat tell. We model that
/// progression.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum DownloadState {
    /// Still leeching: `downloaded` bytes acquired so far (0 <= downloaded < length).
    Downloading { downloaded: u64 },
    /// Download finished; now seeding (declares upload).
    Seeding,
}

/// Why the next announce is due when it is, shown by the Schedule ledger.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ScheduleReason {
    /// A `started` or `completed` event is pending.
    Event,
    /// The tracker's own interval.
    Interval,
    /// Shortly after `started`, so upload begins without waiting a full interval.
    Warmup,
    /// No leecher yet on a live swarm: look again sooner than the interval.
    Recheck,
    /// The last round failed: back off before trying again.
    Retry,
    /// Asked for from the dashboard (`f`).
    Forced,
}

impl ScheduleReason {
    /// Short label for the ledger column.
    pub fn label(self) -> &'static str {
        match self {
            ScheduleReason::Event => "event",
            ScheduleReason::Interval => "interval",
            ScheduleReason::Warmup => "warm-up",
            ScheduleReason::Recheck => "re-check",
            ScheduleReason::Retry => "retry",
            ScheduleReason::Forced => "forced",
        }
    }
}

/// The torrent facts Mirage needs, plus its announce and simulation state.
#[derive(Debug)]
pub struct Torrent {
    pub name: String,
    /// Supported tracker URLs, deduplicated, announce-list first.
    pub urls: Vec<String>,
    pub length: u64,
    pub private: bool,
    pub info_hash: [u8; 20],
    /// URL-encoded info hash, built once for the HTTP query.
    pub info_hash_urlencoded: String,
    /// Upload declared to the trackers since Mirage started.
    pub uploaded: u64,
    /// End of the last upload window a tracker accepted: the next announce
    /// declares the area under the speed curve from here to its own start.
    pub last_announce: Instant,
    pub seeders: u16,
    pub leechers: u16,
    /// Instantaneous speed of the curve at the last announce, for the stats file.
    pub next_upload_speed: u32,
    /// Announce interval the trackers asked for (0 until one answers).
    pub interval: u64,
    /// The trackers' `min interval`: never announce more often than this.
    pub min_interval: Option<u64>,
    /// Consecutive failed rounds, which set the retry backoff.
    pub error_count: u16,
    /// When the next announce is due, and why.
    pub next_announce: Instant,
    pub schedule_reason: ScheduleReason,
    /// Length of the current wait, for the countdown bars.
    pub wait_secs: u64,
    /// Per-torrent seed selecting the phases (and small period jitter) of the
    /// sum-of-sines upload-speed curve, so torrents fluctuate independently.
    pub speed_seed: u64,
    /// Fixed monotonic time origin for the speed curve. Captured ONCE at
    /// construction and NEVER reset (unlike `last_announce`). The curve argument
    /// is `origin.elapsed().as_secs_f64()`.
    pub origin: Instant,
    /// Current download phase + accumulated downloaded bytes. Source of truth for
    /// declared_downloaded()/declared_left()/is_seeding().
    pub dl_state: DownloadState,
    /// Fixed simulated download rate (bytes/s), drawn ONCE at construction from
    /// [min_download_rate, max_download_rate]. NOT persisted (re-drawn on load);
    /// progress is the persisted accumulator, not rate*elapsed. Guaranteed >= 1.
    pub dl_rate: u64,
    /// Wall-clock anchor for the download accumulator. advance_download() credits
    /// only the real seconds since this instant, then resets it. Reset on
    /// persistence-load so downtime is NOT credited as progress.
    pub dl_last_tick: Instant,
    /// A tracker accepted `started` (so `stopped` is owed on removal and exit).
    pub started_sent: bool,
    /// A tracker accepted `completed`, or the torrent never downloaded in this
    /// client (a torrent that starts complete must never send it).
    pub completed_sent: bool,
    /// Last announce exchange, shown in the detail card's wire view.
    pub last_wire: Option<WireCapture>,
}

/// Per-torrent snapshot of the last announce exchange, shown in the wire sub-view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireCapture {
    /// "HTTP" or "UDP"
    pub proto: &'static str,
    /// Outgoing URL (HTTP) or request summary (UDP).
    pub req: String,
    /// HTTP status line or "OK" / error string for UDP.
    pub status: String,
    /// Response body (HTTP, truncated + printable) or field summary (UDP).
    pub resp: String,
}

/// Oscillation periods (seconds) and their amplitude weights for the fake
/// upload-speed curve. INVARIANT: SPEED_WEIGHTS must sum to <= 1.0, otherwise
/// the curve can exceed [min,max] and the `.clamp()` in `speed_at` silently
/// breaks the "declared integral == area under the displayed curve" identity
/// (the bounds proof depends on the weights summing to <= 1). Components: a slow
/// mean-drift (1200s) plus three texture oscillations (90s, 23s, 7s).
const SPEED_PERIODS: [f64; 4] = [1200.0, 90.0, 23.0, 7.0];
const SPEED_WEIGHTS: [f64; 4] = [0.45, 0.25, 0.18, 0.12]; // sum == 1.0

/// Deterministic per-(torrent, component) phase in [0, TAU).
#[inline]
fn speed_phase(seed: u64, i: usize) -> f64 {
    let h = seed
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add((i as u64).wrapping_mul(0xD1B5_4A32_D192_ED03));
    // top 53 bits -> uniform f64 in [0,1) -> scale to [0, TAU)
    (h >> 11) as f64 / ((1u64 << 53) as f64) * std::f64::consts::TAU
}

/// Per-(torrent, component) effective angular frequency. The period is jittered
/// by up to +/-6% per seed/component so no two torrents share a clean harmonic
/// spectrum. Each component stays a single sine, so the closed-form integral is
/// unaffected.
#[inline]
fn speed_omega(seed: u64, i: usize) -> f64 {
    let h = seed
        .wrapping_mul(0xC2B2_AE3D_27D4_EB4F)
        .wrapping_add((i as u64).wrapping_mul(0x1656_67B1_9E37_79F9));
    let frac = (h >> 11) as f64 / ((1u64 << 53) as f64); // [0,1)
    let jitter = 1.0 + (frac - 0.5) * 0.12; // [0.94, 1.06)
    std::f64::consts::TAU / (SPEED_PERIODS[i] * jitter)
}

impl Torrent {
    /// Is the next announce due?
    pub fn is_due(&self, now: Instant) -> bool {
        now >= self.next_announce
    }

    /// Schedule the next announce `secs` from now.
    pub fn schedule_in(&mut self, secs: u64, reason: ScheduleReason) {
        self.next_announce = Instant::now() + Duration::from_secs(secs);
        self.wait_secs = secs;
        self.schedule_reason = reason;
    }

    /// Whole seconds until the next announce (0 when due).
    pub fn secs_to_announce(&self) -> u64 {
        self.next_announce
            .saturating_duration_since(Instant::now())
            .as_secs()
    }

    /// Tells if we can declare upload: only once we are SEEDING (finished the
    /// simulated download - you cannot upload a file you never downloaded) AND
    /// the swarm has leechers to serve. This single gate cascades: speed_at and
    /// integrate early-return 0 when !can_upload(), so a Downloading torrent
    /// declares uploaded=0 everywhere automatically.
    pub fn can_upload(&self) -> bool {
        if crate::control::is_paused() || !self.is_seeding() {
            return false;
        }
        (self.seeders > 0 && self.leechers > 0) || self.leechers > 1
    }

    /// Draw the per-torrent simulated download rate (bytes/s, >= 1) from config.
    fn pick_dl_rate() -> u64 {
        let cfg = crate::CONFIG.load();
        let lo = (cfg.min_download_rate as u64).max(1);
        let hi = (cfg.max_download_rate as u64).max(lo);
        fastrand::u64(lo..=hi)
    }

    /// Initial phase for a freshly parsed torrent (no persistence applied yet):
    /// a 0-length torrent is instantly Seeding, otherwise Downloading from 0.
    pub fn initial_dl_state(length: u64) -> DownloadState {
        if length == 0 {
            DownloadState::Seeding
        } else {
            DownloadState::Downloading { downloaded: 0 }
        }
    }

    /// Advance the simulated download by the real time elapsed since
    /// `dl_last_tick`, at the fixed `dl_rate`. Monotone, saturating, clamped to
    /// `length`. Returns true EXACTLY on the Downloading->Seeding transition (the
    /// call that crosses length). Idempotent once Seeding (returns false). This
    /// is the ONLY place `downloaded` is mutated.
    pub fn advance_download(&mut self) -> bool {
        if let DownloadState::Downloading { downloaded } = self.dl_state {
            let secs = self.dl_last_tick.elapsed().as_secs_f64();
            self.dl_last_tick = Instant::now();
            let gained = (secs * self.dl_rate as f64) as u64; // dl_rate >= 1
            let new = downloaded.saturating_add(gained).min(self.length);
            if new >= self.length {
                self.dl_state = DownloadState::Seeding;
                return true; // crossed the finish line on THIS call only
            }
            self.dl_state = DownloadState::Downloading { downloaded: new };
        }
        false
    }

    /// Seconds until the simulated download finishes (None once seeding).
    pub fn secs_to_finish(&self) -> Option<u64> {
        match self.dl_state {
            DownloadState::Downloading { .. } => {
                Some(self.declared_left().div_ceil(self.dl_rate.max(1)).max(1))
            }
            DownloadState::Seeding => None,
        }
    }

    /// Bytes to declare as downloaded (== length once Seeding).
    #[inline]
    pub fn declared_downloaded(&self) -> u64 {
        match self.dl_state {
            DownloadState::Downloading { downloaded } => downloaded,
            DownloadState::Seeding => self.length,
        }
    }

    /// Bytes to declare as left. Never underflows (advance clamps to length).
    #[inline]
    pub fn declared_left(&self) -> u64 {
        self.length - self.declared_downloaded()
    }

    #[inline]
    pub fn is_seeding(&self) -> bool {
        matches!(self.dl_state, DownloadState::Seeding)
    }

    /// Record the curve's instantaneous value, reported by the stats file.
    pub fn compute_speeds(&mut self) {
        let t = self.origin.elapsed().as_secs_f64();
        // Clamp explicitly before the float→u32 cast: with max_upload_rate near
        // u32::MAX and the 8× multiplier, speed_at can exceed u32::MAX.
        let speed = self.speed_at(t).round().min(u32::MAX as f64) as u32;
        self.next_upload_speed = speed;
        trace!(
            torrent = %self.name,
            computed_speed = speed,
            can_upload = self.can_upload(),
            seeders = self.seeders,
            leechers = self.leechers,
            "compute_speeds"
        );
    }

    /// Upload accrued since the last accepted announce: the area under the
    /// speed curve from `last_announce` to now. The next announce declares
    /// exactly this, and the dashboard adds it to `uploaded` to climb live.
    pub fn pending_upload(&self) -> u64 {
        let t1 = self.origin.elapsed().as_secs_f64();
        let t0 = (t1 - self.last_announce.elapsed().as_secs_f64()).max(0.0);
        self.integrate(t0, t1).round().max(0.0) as u64
    }

    /// Swarm-proportional scaling factor in [0.0, 1.0], applied to the upload
    /// curve so a torrent never declares near-line-speed to an almost-empty
    /// swarm. Returns 1.0 (no effect) unless `per_leecher_kib_s` is configured.
    ///
    /// It is a pure function of `self.leechers` and the config, piecewise
    /// constant across an announce window (leechers only change at announce
    /// time), so multiplying it into BOTH `speed_at` and `integrate` keeps them
    /// exactly proportional - the same reasoning that lets `speed_multiplier`
    /// commute with the integral.
    pub fn swarm_factor(&self) -> f64 {
        let cfg = crate::CONFIG.load();
        let per_leecher = match cfg.per_leecher_kib_s {
            Some(k) => k as u64,
            None => return 1.0,
        };
        let max = cfg.max_upload_rate as u64;
        if max == 0 {
            return 1.0;
        }
        let cap_bytes = per_leecher
            .saturating_mul(1024)
            .saturating_mul(self.leechers as u64);
        (cap_bytes as f64 / max as f64).clamp(0.0, 1.0)
    }

    /// Instantaneous fake upload rate (bytes/s) at elapsed time `t` seconds
    /// (measured from `self.origin`). Pure function of (speed_seed, t): the SAME
    /// function backs both the live dashboard display and the announce integral,
    /// so the declared total always equals the area under the displayed curve.
    pub fn speed_at(&self, t: f64) -> f64 {
        if !self.can_upload() {
            return 0.0;
        }
        let cfg = crate::CONFIG.load();
        let (min, max) = (cfg.min_upload_rate as f64, cfg.max_upload_rate as f64);
        let c = (max + min) * 0.5; // centre
        let h = (max - min) * 0.5; // half-range
        let mut s = c;
        for (i, &weight) in SPEED_WEIGHTS.iter().enumerate() {
            let omega = speed_omega(self.speed_seed, i);
            s += h * weight * (omega * t + speed_phase(self.speed_seed, i)).sin();
        }
        debug_assert!(SPEED_WEIGHTS.iter().sum::<f64>() <= 1.0 + 1e-9);
        // Scale by the global multiplier AFTER the [min,max] rounding guard, then
        // by the swarm factor. Both are the same scalars `integrate` applies, so
        // display and declared stay exactly proportional.
        s.clamp(min, max) * speed_multiplier() * self.swarm_factor()
    }

    /// Closed-form integral of `speed_at` over [t0, t1], in BYTES.
    /// ∫ A·sin(ω·t + φ) dt = -(A/ω)·cos(ω·t + φ), so this is exact for any
    /// window length and any fractional endpoints - no history buffer, no
    /// per-step error. Returns 0 for empty/degenerate windows (and NaN).
    pub fn integrate(&self, t0: f64, t1: f64) -> f64 {
        if !self.can_upload() || t1 <= t0 {
            return 0.0;
        }
        let cfg = crate::CONFIG.load();
        let (min, max) = (cfg.min_upload_rate as f64, cfg.max_upload_rate as f64);
        let c = (max + min) * 0.5;
        let h = (max - min) * 0.5;
        let mut area = c * (t1 - t0); // mean contribution, >= 0
        for (i, &weight) in SPEED_WEIGHTS.iter().enumerate() {
            let omega = speed_omega(self.speed_seed, i);
            let ph = speed_phase(self.speed_seed, i);
            let amp = h * weight / omega;
            area += amp * ((omega * t0 + ph).cos() - (omega * t1 + ph).cos());
        }
        // Same global multiplier AND swarm factor as `speed_at`, applied to the
        // whole window. Both are linear factors and commute with integration, so
        // declared bytes == area under the displayed (scaled) curve.
        area * speed_multiplier() * self.swarm_factor()
    }

    /// Read and parse a `.torrent` file, refusing anything too big to be one.
    pub fn from_file(path: &Path) -> Result<Self, TorrentError> {
        let file = std::fs::File::open(path)
            .map_err(|e| TorrentError::ParseError(format!("cannot read: {e}")))?;
        let mut data = Vec::new();
        file.take(MAX_TORRENT_FILE_BYTES + 1)
            .read_to_end(&mut data)
            .map_err(|e| TorrentError::ParseError(format!("cannot read: {e}")))?;
        if data.len() as u64 > MAX_TORRENT_FILE_BYTES {
            return Err(TorrentError::ParseError(
                "too large to be a torrent file".to_string(),
            ));
        }
        Self::from_bencode_bytes(&data)
    }

    /// One JSON object for the stats and export files. Tracker URLs are cut to
    /// their origin: private trackers put the user's passkey in the path or the
    /// query, and the stats file is meant to be served publicly.
    pub fn to_json(&self) -> String {
        let urls: Vec<String> = self
            .urls
            .iter()
            .map(|u| json_string(&redact_url(u)))
            .collect();
        format!(
            "{{\"name\":{},\"length\":{},\"private\":{},\"uploaded\":{},\"seeders\":{},\
             \"leechers\":{},\"next_upload_speed\":{},\"downloaded\":{},\"left\":{},\
             \"state\":\"{}\",\"urls\":[{}]}}",
            json_string(&self.name),
            self.length,
            self.private,
            self.uploaded,
            self.seeders,
            self.leechers,
            self.next_upload_speed,
            self.declared_downloaded(),
            self.declared_left(),
            if self.is_seeding() {
                "seeding"
            } else {
                "downloading"
            },
            urls.join(","),
        )
    }

    /// Parses a raw bencoded .torrent file byte slice into a Torrent struct.
    pub fn from_bencode_bytes(bencode_data: &[u8]) -> Result<Self, TorrentError> {
        let mut decoder = BencodeDecoder::new(bencode_data);
        let (top_level_dict, info_span) = decoder.decode_top_level_with_info_span()?;
        // Reject trailing bytes after the metainfo dict: a valid .torrent is a
        // single top-level dictionary and nothing else. Silently ignoring a tail
        // would let a crafted file smuggle bytes past the parser.
        if decoder.position() != bencode_data.len() {
            return Err(TorrentError::ParseError(
                "trailing data after metainfo dictionary".to_string(),
            ));
        }

        // --- Announce URLs: announce-list tiers first, then announce ---
        let mut candidates: Vec<&[u8]> = Vec::new();
        if let Some(BencodeValue::List(tiers)) = top_level_dict.get(b"announce-list".as_ref()) {
            for tier in tiers {
                if let BencodeValue::List(tier_urls) = tier {
                    for url in tier_urls {
                        if let BencodeValue::ByteString(bytes) = url {
                            candidates.push(bytes);
                        }
                    }
                }
            }
        }
        if let Some(BencodeValue::ByteString(bytes)) = top_level_dict.get(b"announce".as_ref()) {
            candidates.push(bytes);
        }
        let mut urls: Vec<String> = Vec::new();
        for bytes in candidates {
            let url = std::str::from_utf8(bytes)
                .map_err(|_| TorrentError::Utf8ConversionError("tracker URL"))?;
            if !urls.iter().any(|u| u == url) && is_supported_url(url) {
                urls.push(url.to_string());
            }
        }
        if urls.is_empty() {
            return Err(TorrentError::MissingField(
                "a supported tracker URL (http, https or udp)",
            ));
        }

        // --- Info dictionary and its hash ---
        let info_value = top_level_dict
            .get(b"info".as_ref())
            .ok_or(TorrentError::MissingField("info"))?;
        let info_dict_map = match info_value {
            BencodeValue::Dictionary(dict) => dict,
            _ => return Err(TorrentError::InvalidFieldType("info")),
        };
        // Hash the EXACT source bytes of the info dictionary, captured during
        // decode. Re-encoding the parsed dict would re-sort keys and canonicalize
        // integers, producing the wrong hash for any non-canonical (but valid)
        // .torrent, which makes the tracker reject every announce. The span is
        // always present when `info` is.
        let (start, end) = info_span.ok_or(TorrentError::MissingField("info"))?;
        let info_hash: [u8; 20] = get_sha1(&bencode_data[start..end]);
        let info_hash_urlencoded = percent_encoding(&info_hash);

        let name = match info_dict_map.get(b"name".as_ref()) {
            Some(BencodeValue::ByteString(b)) => {
                let raw = std::str::from_utf8(b)
                    .map_err(|_| TorrentError::Utf8ConversionError("info.name"))?;
                // A .torrent comes from an untrusted source. Strip control
                // characters at this trust boundary so a hostile name can never
                // reach the terminal and run an escape sequence mid-paint.
                sanitize_name(raw)
            }
            Some(_) => return Err(TorrentError::InvalidFieldType("info.name")),
            None => return Err(TorrentError::MissingField("info.name")),
        };

        let mut total_length: u64 = 0;
        if let Some(BencodeValue::Integer(len)) = info_dict_map.get(b"length".as_ref()) {
            total_length = u64::try_from(*len)
                .map_err(|_| TorrentError::ParseError("info.length is negative".to_string()))?;
        }
        if let Some(BencodeValue::List(files)) = info_dict_map.get(b"files".as_ref()) {
            total_length = 0;
            for file_entry in files {
                let BencodeValue::Dictionary(file_dict) = file_entry else {
                    return Err(TorrentError::InvalidFieldType("file entry"));
                };
                let Some(BencodeValue::Integer(file_len)) = file_dict.get(b"length".as_ref())
                else {
                    return Err(TorrentError::MissingField("file length"));
                };
                let file_len = u64::try_from(*file_len)
                    .map_err(|_| TorrentError::ParseError("file length is negative".to_string()))?;
                // Reject overflow rather than wrap: a crafted multi-file torrent
                // would otherwise produce a tiny wrong total.
                total_length = total_length
                    .checked_add(file_len)
                    .ok_or_else(|| TorrentError::ParseError("total length overflow".to_string()))?;
            }
        }

        let private = matches!(
            info_dict_map.get(b"private".as_ref()),
            Some(BencodeValue::Integer(1))
        );

        let now = Instant::now();
        Ok(Torrent {
            name,
            urls,
            length: total_length,
            private,
            info_hash,
            info_hash_urlencoded,
            uploaded: 0,
            last_announce: now,
            seeders: 0,
            leechers: 0,
            next_upload_speed: 0,
            interval: 0,
            min_interval: None,
            error_count: 0,
            // `started` is due at once.
            next_announce: now,
            schedule_reason: ScheduleReason::Event,
            wait_secs: 0,
            // fastrand::u64(..) (full range) never panics; the per-torrent seed
            // decouples each torrent's speed curve from the others.
            speed_seed: fastrand::u64(..),
            origin: now,
            dl_state: Self::initial_dl_state(total_length),
            dl_rate: Self::pick_dl_rate(),
            dl_last_tick: now,
            started_sent: false,
            completed_sent: total_length == 0,
            last_wire: None,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A torrent for unit tests, without CONFIG-dependent draws.
    pub(crate) fn sample(length: u64, dl_state: DownloadState) -> Torrent {
        let now = Instant::now();
        Torrent {
            name: "sample".into(),
            urls: vec!["http://t.example/announce".into()],
            length,
            private: false,
            info_hash: [0xAB; 20],
            info_hash_urlencoded: String::new(),
            uploaded: 0,
            last_announce: now,
            seeders: 4,
            leechers: 16,
            next_upload_speed: 0,
            interval: 1800,
            min_interval: None,
            error_count: 0,
            next_announce: now,
            schedule_reason: ScheduleReason::Event,
            wait_secs: 0,
            speed_seed: 0,
            origin: now,
            dl_state,
            dl_rate: 1,
            dl_last_tick: now,
            started_sent: true,
            completed_sent: matches!(dl_state, DownloadState::Seeding),
            last_wire: None,
        }
    }

    #[test]
    fn info_hash_uses_source_bytes_not_reencode() {
        // A valid .torrent whose info dict keys are NOT byte-sorted: "name"
        // appears before "length". Re-encoding would sort to
        // "d6:lengthi3e4:name3:fooe" and hash the wrong bytes. The parser must
        // hash the SOURCE info span "d4:name3:foo6:lengthi3e".
        let info_src = b"d4:name3:foo6:lengthi3ee";
        let mut data = Vec::new();
        data.extend_from_slice(b"d8:announce25:http://t.example/announce4:info");
        data.extend_from_slice(info_src);
        data.extend_from_slice(b"e");

        let t = Torrent::from_bencode_bytes(&data).expect("parses");
        assert_eq!(t.info_hash, crate::utils::get_sha1(info_src));
        assert_eq!(t.name, "foo");
        assert_eq!(t.length, 3);
        assert!(!t.started_sent && !t.completed_sent);
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    /// Info hashes computed by Python's hashlib (tests/fixtures/README.md).
    #[test]
    fn fixture_single_file_matches_an_independent_hash() {
        let t = Torrent::from_file(&fixture("TorrentDeTestPourMirage.torrent")).expect("parses");
        assert_eq!(
            hex(&t.info_hash),
            "3859c4f09198cf02c3eac1997d008e9c62c9964b"
        );
        assert_eq!(t.name, "TorrentDeTestPourMirage");
        assert_eq!(t.length, 1_048_576);
        assert!(t.private);
        // The WSS tracker is dropped; the announce URL is not listed twice.
        assert_eq!(
            t.urls,
            vec![
                "https://tracker.example.org/announce",
                "udp://tracker.example.net:6969/announce"
            ]
        );
        assert_eq!(
            t.info_hash_urlencoded,
            crate::utils::percent_encoding(&t.info_hash)
        );
        assert!(!t.is_seeding(), "a new torrent starts downloading");
        assert_eq!(t.declared_left(), 1_048_576);
    }

    #[test]
    fn fixture_multi_file_matches_an_independent_hash() {
        let t = Torrent::from_file(&fixture("TorrentDeTestPourMirage-multifile.torrent"))
            .expect("parses");
        assert_eq!(
            hex(&t.info_hash),
            "ccf59c68b0c2bcf8d6b9fbf9b1f00fc27ac678fc"
        );
        assert_eq!(t.name, "TorrentDeTestPourMirage");
        assert_eq!(t.length, 1_000_000, "the files' lengths add up");
        assert!(!t.private);
        assert_eq!(t.urls, vec!["http://tracker.example.org:8080/announce"]);
    }

    #[test]
    fn every_truncation_of_a_fixture_is_rejected_cleanly() {
        let data = std::fs::read(fixture("TorrentDeTestPourMirage.torrent")).unwrap();
        for len in 0..data.len() {
            assert!(
                Torrent::from_bencode_bytes(&data[..len]).is_err(),
                "a torrent cut at {len} bytes must not parse"
            );
        }
    }

    #[test]
    fn a_file_too_large_to_be_a_torrent_is_not_read() {
        let path = std::env::temp_dir().join(format!("mirage-huge-{}.torrent", std::process::id()));
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_TORRENT_FILE_BYTES + 1).unwrap(); // sparse: no disk used
        let err = Torrent::from_file(&path).unwrap_err();
        std::fs::remove_file(&path).unwrap();
        assert!(err.to_string().contains("too large"), "{err}");
    }

    #[test]
    fn multifile_length_overflow_is_rejected() {
        // Three files each at i64::MAX overflow the u64 sum.
        let big = i64::MAX.to_string();
        let file = format!("d6:lengthi{big}ee");
        let info = format!("d5:filesl{file}{file}{file}e4:name1:xe");
        let data = format!("d8:announce25:http://t.example/announce4:info{info}e");
        assert!(Torrent::from_bencode_bytes(data.as_bytes()).is_err());
    }

    #[test]
    fn trailing_garbage_is_rejected() {
        let mut data =
            b"d8:announce25:http://t.example/announce4:infod6:lengthi3e4:name3:fooee".to_vec();
        data.extend_from_slice(b"junk");
        assert!(Torrent::from_bencode_bytes(&data).is_err());
    }

    #[test]
    fn torrent_without_supported_tracker_is_rejected() {
        let data = b"d8:announce24:wss://t.example/announce4:infod6:lengthi3e4:name3:fooee";
        assert!(matches!(
            Torrent::from_bencode_bytes(data),
            Err(TorrentError::MissingField(_))
        ));
    }

    #[test]
    fn announce_list_comes_first_and_duplicates_are_dropped() {
        let data = b"d8:announce25:http://b.example/announce13:announce-listll25:http://a.example/announceel25:http://b.example/announceee4:infod6:lengthi3e4:name3:fooee";
        let t = Torrent::from_bencode_bytes(data).expect("parses");
        assert_eq!(
            t.urls,
            vec!["http://a.example/announce", "http://b.example/announce"]
        );
    }

    #[test]
    fn empty_torrent_starts_seeding_and_never_owes_completed() {
        let data = b"d8:announce25:http://t.example/announce4:infod6:lengthi0e4:name3:fooee";
        let t = Torrent::from_bencode_bytes(data).expect("parses");
        assert!(t.is_seeding());
        assert!(
            t.completed_sent,
            "a torrent that starts complete never sends completed"
        );
    }

    #[test]
    fn sanitize_name_strips_control_chars_keeps_unicode() {
        assert_eq!(sanitize_name("evil\rX"), "evilX");
        assert_eq!(sanitize_name("\x1b[2Jclear"), "[2Jclear");
        assert_eq!(sanitize_name("a\nb\tc"), "abc");
        assert_eq!(sanitize_name("ubuntu-é-日本"), "ubuntu-é-日本");
        assert_eq!(sanitize_name("linuxmint-22.1"), "linuxmint-22.1");
    }

    #[test]
    fn json_escapes_names_and_hides_passkeys() {
        let mut t = sample(10, DownloadState::Seeding);
        t.name = "a \"quoted\" \\ name".into();
        t.urls = vec!["https://t.example/abcdef0123/announce?passkey=secret".into()];
        let json = t.to_json();
        assert!(json.contains(r#""name":"a \"quoted\" \\ name""#), "{json}");
        assert!(json.contains(r#""urls":["https://t.example"]"#), "{json}");
        assert!(!json.contains("secret") && !json.contains("abcdef0123"));
    }

    #[test]
    fn advance_download_monotone_clamps_and_completes_once() {
        let mut t = sample(1000, DownloadState::Downloading { downloaded: 0 });
        t.dl_rate = 400;
        std::thread::sleep(Duration::from_millis(1100));
        assert!(!t.advance_download()); // ~440 bytes, not done
        assert!(
            matches!(t.dl_state, DownloadState::Downloading { downloaded } if downloaded > 0 && downloaded < 1000)
        );
        t.dl_rate = 1_000_000;
        std::thread::sleep(Duration::from_millis(50));
        assert!(t.advance_download()); // crosses -> Seeding, returns true ONCE
        assert!(t.is_seeding());
        assert_eq!(t.declared_downloaded(), 1000);
        assert_eq!(t.declared_left(), 0);
        assert!(!t.advance_download()); // idempotent once Seeding
        assert_eq!(t.secs_to_finish(), None);
    }

    #[test]
    fn secs_to_finish_rounds_up() {
        let mut t = sample(1000, DownloadState::Downloading { downloaded: 0 });
        t.dl_rate = 300;
        assert_eq!(t.secs_to_finish(), Some(4));
    }

    #[test]
    fn declared_left_never_underflows() {
        for d in [0u64, 500, 1000] {
            let mut t = sample(1000, DownloadState::Seeding);
            t.dl_state = if d >= 1000 {
                DownloadState::Seeding
            } else {
                DownloadState::Downloading { downloaded: d }
            };
            assert_eq!(t.declared_downloaded() + t.declared_left(), 1000);
        }
    }

    #[test]
    fn can_upload_requires_seeding_and_leechers() {
        let mut t = sample(1000, DownloadState::Downloading { downloaded: 0 });
        assert!(!t.can_upload(), "must not upload while downloading");
        t.dl_state = DownloadState::Seeding;
        assert!(t.can_upload(), "can upload once seeding with leechers");
        t.seeders = 0;
        t.leechers = 1;
        assert!(!t.can_upload());
        t.leechers = 5;
        assert!(t.can_upload());
        t.leechers = 0;
        t.seeders = 1;
        assert!(!t.can_upload());
    }

    #[test]
    fn schedule_in_sets_the_countdown() {
        let mut t = sample(1000, DownloadState::Seeding);
        t.schedule_in(120, ScheduleReason::Retry);
        assert!(!t.is_due(Instant::now()));
        assert!((119..=120).contains(&t.secs_to_announce()));
        assert_eq!(t.wait_secs, 120);
        assert_eq!(t.schedule_reason, ScheduleReason::Retry);
        t.schedule_in(0, ScheduleReason::Event);
        assert!(t.is_due(Instant::now()));
    }

    #[test]
    fn test_speed_curve_integral_matches_trapezoid_and_bounds() {
        let cfg = crate::config::Config {
            min_upload_rate: 1_048_576,  // 1 MiB/s
            max_upload_rate: 10_485_760, // 10 MiB/s
            ..crate::config::Config::default()
        };
        crate::CONFIG.store(std::sync::Arc::new(cfg));
        let cfg = crate::CONFIG.load();
        let (min, max) = (cfg.min_upload_rate as f64, cfg.max_upload_rate as f64);

        let mut t = sample(262_144, DownloadState::Seeding);
        t.speed_seed = 0xDEAD_BEEF_CAFE_F00D;
        assert!(t.can_upload());

        // (a) Closed-form integral vs a fine trapezoidal numeric integral over a
        // long, fractional window crossing several oscillation periods.
        let (t0, t1) = (3.5_f64, 1803.5_f64);
        let n = 1_000_000usize;
        let dt = (t1 - t0) / n as f64;
        let mut trap = 0.5 * (t.speed_at(t0) + t.speed_at(t1));
        for k in 1..n {
            trap += t.speed_at(t0 + k as f64 * dt);
        }
        trap *= dt;
        let exact = t.integrate(t0, t1);
        let rel_err = (exact - trap).abs() / trap.max(1.0);
        assert!(
            rel_err < 1e-3,
            "exact={exact} trap={trap} rel_err={rel_err}"
        );
        assert!(exact > 0.0);

        // (b) Bounds hold for a dense sample across many periods.
        for k in 0..50_000u32 {
            let tt = k as f64 * 0.05; // 0..2500s
            let s = t.speed_at(tt);
            assert!(s >= min - 1.0 && s <= max + 1.0, "t={tt} s={s}");
        }

        // (c) Degenerate windows declare nothing.
        assert_eq!(t.integrate(10.0, 10.0), 0.0);
        assert_eq!(t.integrate(20.0, 10.0), 0.0);

        // (c2) Swarm-proportional cap: off => factor 1.0; on => linear in
        // leechers, saturating at 1.0, speed_at/integrate still proportional.
        assert_eq!(t.swarm_factor(), 1.0, "cap off => factor 1.0");
        let speed_full = t.speed_at(500.0);
        let area_full = t.integrate(0.0, 1800.0);
        crate::CONFIG.store(std::sync::Arc::new(crate::config::Config {
            min_upload_rate: 1_048_576,
            max_upload_rate: 10_485_760,
            per_leecher_kib_s: Some(64),
            ..crate::config::Config::default()
        }));
        // 16 leechers * 64 KiB/s = 1 MiB/s budget against a 10 MiB/s cap = 0.1.
        let f = t.swarm_factor();
        assert!((f - 0.1).abs() < 1e-9, "factor={f}");
        assert!((t.speed_at(500.0) - speed_full * f).abs() < 1.0);
        assert!((t.integrate(0.0, 1800.0) - area_full * f).abs() / area_full.max(1.0) < 1e-6);
        t.leechers = u16::MAX;
        assert_eq!(t.swarm_factor(), 1.0, "huge swarm clamps to 1.0");
        crate::CONFIG.store(std::sync::Arc::new(crate::config::Config {
            min_upload_rate: 1_048_576,
            max_upload_rate: 10_485_760,
            ..crate::config::Config::default()
        }));
        t.leechers = 16;

        // (d) Gating: no leechers => zero speed and zero area.
        t.seeders = 0;
        t.leechers = 0;
        assert!(!t.can_upload());
        assert_eq!(t.speed_at(123.4), 0.0);
        assert_eq!(t.integrate(0.0, 1800.0), 0.0);
        assert_eq!(t.pending_upload(), 0);
    }
}
