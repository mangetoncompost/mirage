//! The announce clock. One loop walks the torrents, advances their simulated
//! downloads, starts the rounds that are due (each in its own task, so a slow
//! tracker never delays another torrent), saves the state, and sleeps until
//! the next thing to do or until something wakes it (a torrent added, a
//! forced announce, a round finished).

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Notify;
use tracing::{debug, warn};

use super::{next_event, run_round};
use crate::registry::{self, Slot};
use crate::torrent::ScheduleReason;

/// Longest sleep when nothing is due.
const IDLE_SECS: u64 = 3_600;
/// A downloading torrent's progress is advanced (and saved) at least this
/// often, so a crash loses little of it.
const DOWNLOAD_TICK_SECS: u64 = 60;

static WAKE: Notify = Notify::const_new();

/// Make the scheduler look at every torrent now. A wake while it is busy is
/// kept, never lost.
pub fn wake() {
    WAKE.notify_one();
}

pub async fn run() {
    loop {
        let slots = registry::all();
        let next = slots.iter().map(service).min().unwrap_or(IDLE_SECS);
        crate::json_output::write(&slots).await;
        if let Err(e) = crate::state::save(&slots).await {
            warn!("Cannot save the state file: {e}");
        }
        debug!("Scheduler sleeps {next}s");
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(next.max(1))) => {}
            _ = WAKE.notified() => {}
        }
    }
}

/// Advance one torrent, start its round if due, and return the seconds until
/// it next needs attention.
fn service(slot: &Arc<Slot>) -> u64 {
    // A round in flight wakes the scheduler when it ends.
    let Ok(round) = slot.round.clone().try_lock_owned() else {
        return IDLE_SECS;
    };
    let event = {
        let mut t = slot.lock();
        // No peers before a tracker answered `started`: the download waits.
        if t.started_sent && t.advance_download() {
            // Download finished: `completed` goes out now, or as soon as the
            // trackers' min interval allows.
            let floor = t
                .min_interval
                .map_or(0, |m| m.saturating_sub(t.last_announce.elapsed().as_secs()));
            t.schedule_in(floor, ScheduleReason::Event);
        }
        if !t.is_due(Instant::now()) {
            let until = t.secs_to_announce().max(1);
            return match t.secs_to_finish().filter(|_| t.started_sent) {
                Some(finish) => until.min(finish).min(DOWNLOAD_TICK_SECS),
                None => until,
            };
        }
        next_event(&t)
    };
    let slot = slot.clone();
    tokio::spawn(async move {
        let _round = round;
        run_round(&slot, event).await;
        wake();
    });
    IDLE_SECS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::torrent::DownloadState;
    use crate::torrent::tests::sample;

    #[tokio::test]
    async fn a_torrent_not_due_reports_its_countdown() {
        let mut t = sample(1000, DownloadState::Seeding);
        t.info_hash = [0x51; 20];
        t.schedule_in(500, ScheduleReason::Interval);
        let slot = registry::insert(t).expect("loaded");
        let secs = service(&slot);
        assert!((499..=500).contains(&secs), "{secs}");
        registry::take(&[0x51; 20]);
    }

    #[tokio::test]
    async fn a_downloading_torrent_wakes_for_its_progress() {
        let mut t = sample(1_000_000, DownloadState::Downloading { downloaded: 0 });
        t.info_hash = [0x52; 20];
        t.dl_rate = 1;
        t.schedule_in(1800, ScheduleReason::Interval);
        let slot = registry::insert(t).expect("loaded");
        assert_eq!(service(&slot), DOWNLOAD_TICK_SECS);
        registry::take(&[0x52; 20]);
    }

    #[tokio::test]
    async fn a_busy_torrent_is_left_to_its_round() {
        let mut t = sample(1000, DownloadState::Seeding);
        t.info_hash = [0x53; 20];
        let slot = registry::insert(t).expect("loaded");
        let held = slot.round.clone().try_lock_owned().unwrap();
        assert_eq!(service(&slot), IDLE_SECS);
        drop(held);
        registry::take(&[0x53; 20]);
    }
}
