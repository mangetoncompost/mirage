//! The Torrents tab: the client line, one row per torrent, the event feed.

use super::text::{dwidth, fmt_mmss, truncate};
use super::widgets::{meter_bar, progress_bar};
use super::{Caps, Painter};
use crate::ui::events::{EventKind, UiEvent};
use crate::ui::snapshot::{Frame, TorrentView};
use crate::utils::{format_bytes, format_bytes_u64};

/// Maximum torrent rows drawn before the rest collapse into "(+N more)".
pub(super) const MAX_VISIBLE_ROWS: usize = 12;

/// Cells reserved at the left of every list row for the selection caret.
const SEL_GUTTER: usize = 2;

/// The torrent rows for a window `term_h` rows tall: how many are drawn, and
/// whether a "(+N more)" line follows. The rest of the window goes to the
/// event feed.
pub(super) fn dash_rows(term_h: usize, n: usize) -> (usize, bool) {
    // Frame chrome (6), client line and its rule (2), column header (1),
    // the feed's rule (1).
    let room = term_h.saturating_sub(10);
    let visible = n.min(MAX_VISIBLE_ROWS).min(room);
    if visible < n {
        // Keep a row for the "(+N more)" line.
        (visible.min(room.saturating_sub(1)), true)
    } else {
        (visible, false)
    }
}

/// How many feed lines fit under the torrent rows.
pub fn feed_capacity(term_h: u16, n_rows: usize) -> usize {
    let term_h = usize::from(term_h);
    let (visible, more) = dash_rows(term_h, n_rows);
    term_h
        .saturating_sub(10 + visible + usize::from(more))
        .min(60)
}

pub(super) fn draw(p: &mut Painter, f: &Frame, sel: usize) {
    let c = p.c;
    let inner = p.inner;

    // The emulated client's identity.
    p.line(&match &f.client {
        Some(cl) => format!(
            "{lab}client{r} {bold}{name}{r}   {lab}peer{r} {peer}   {lab}key{r} {key:08X}",
            lab = c.dim(),
            r = c.reset(),
            bold = c.bold(),
            name = cl.name,
            peer = truncate(&cl.peer_id, 22, c.utf8),
            key = cl.key,
        ),
        None => format!("{}waiting for client…{}", c.dim(), c.reset()),
    });
    p.rule(None);

    // Zero torrents is the exact state a new user lands on: say what to do
    // instead of showing an empty table.
    if f.rows.is_empty() {
        let dir = crate::CONFIG.load().torrent_dir.display().to_string();
        let dir = truncate(&dir, inner.saturating_sub(48), c.utf8);
        p.line("");
        p.line(&format!(
            "{cy}{bold} No torrents yet.{r}",
            cy = c.header(),
            bold = c.bold(),
            r = c.reset()
        ));
        p.line(&format!(
            "{d} Drop .torrent files on this window, or into {r}{cy}{dir}{r}",
            d = c.dim(),
            cy = c.header(),
            r = c.reset(),
        ));
        p.line(&format!(
            "{d} Press {r}{cy}?{r}{d} for keys.{r}",
            d = c.dim(),
            cy = c.header(),
            r = c.reset(),
        ));
        return;
    }

    // The column header carries the same gutter as the rows and is sized
    // against the same width, so every column lines up under its heading.
    let body_w = table_body_w(inner);
    let bar_w = bar_width(body_w);
    let name_w = name_col(body_w, bar_w);
    p.line(&format!(
        "{gut}{d}{name:<name_w$} {s:>5} {l:>5} {up:>10} {tot:>11} {nxt:>6} {pad}{r}",
        gut = " ".repeat(SEL_GUTTER),
        d = c.dim(),
        r = c.reset(),
        name = "TORRENT",
        s = "S",
        l = "L",
        up = "↑ SPEED",
        tot = "UPLOADED",
        nxt = "NEXT",
        pad = " ".repeat(bar_w + 1),
    ));

    let n = f.rows.len();
    let (visible, more) = dash_rows(f.term_h, n);
    for (i, tv) in f.rows.iter().take(visible).enumerate() {
        let row = torrent_row(tv, c, inner, f.frame_peak_speed);
        list_row(p, &row, i == sel, f.marked.contains(&tv.info_hash));
    }
    if more {
        p.line(&format!("{}(+{} more)…{}", c.dim(), n - visible, c.reset()));
    }

    // The feed runs to the window's bottom; the frame pads it with blank rows.
    p.rule(Some("recent"));
    for ev in &f.feed {
        let row = event_row(ev, c, inner);
        p.line(&row);
    }
}

/// A list row with the selection gutter at the left: "› " (cyan caret) when
/// selected, "✓" when marked, else two spaces.
fn list_row(p: &mut Painter, content: &str, selected: bool, marked: bool) {
    let c = p.c;
    let (caret, mark_char) = if c.utf8 { ("›", "✓") } else { (">", "*") };
    let gutter = match (selected, marked) {
        (true, true) => format!(
            "{cy}{caret}{ok}{mark_char}{r}",
            cy = c.header(),
            ok = c.ok(),
            r = c.reset(),
        ),
        (true, false) => format!("{}{} {}", c.header(), caret, c.reset()),
        (false, true) => format!(" {ok}{mark_char}{r}", ok = c.ok(), r = c.reset()),
        (false, false) => " ".repeat(SEL_GUTTER),
    };
    p.line(&format!("{gutter}{content}"));
}

/// Width of a row's body: the bordered area minus the selection gutter.
fn table_body_w(inner: usize) -> usize {
    inner.saturating_sub(2).saturating_sub(SEL_GUTTER)
}

/// One torrent: status dot and name, seeders, leechers, speed, total, time
/// to the next announce, and a bar (download progress while downloading,
/// else the upload speed against the session's fastest torrent).
fn torrent_row(tv: &TorrentView, c: Caps, inner: usize, peak_speed: u64) -> String {
    let body_w = table_body_w(inner);
    let bar_w = bar_width(body_w);
    let name_w = name_col(body_w, bar_w);
    // The name column starts with a 1-cell dot and a space.
    let name = truncate(&tv.name, name_w.saturating_sub(2), c.utf8);
    let glyph = if c.utf8 { "●" } else { "*" };
    let colour = if tv.error_count > 0 {
        c.err()
    } else if tv.downloading {
        c.warn()
    } else if tv.up_speed > 0 {
        c.ok()
    } else {
        c.dim()
    };
    let speed = if tv.downloading {
        format!("DL {}%", tv.dl_percent)
    } else if tv.up_speed > 0 {
        format!("{}/s", format_bytes(tv.up_speed))
    } else {
        "idle".to_string()
    };
    let bar = if tv.downloading {
        progress_bar(tv.dl_percent as u64, 100, bar_w, c)
    } else {
        meter_bar(tv.up_speed as u64, peak_speed, bar_w, c)
    };
    let pad = name_w.saturating_sub(2 + dwidth(&name));
    format!(
        "{colour}{glyph}{r} {name}{namepad} {s}{sv:>5}{r} {l}{lv:>5}{r} {up}{speed:>10}{r} {tot:>11} {nxt}{nv:>6}{r} {bar}",
        r = c.reset(),
        namepad = " ".repeat(pad),
        s = c.ok(),
        sv = tv.seeders,
        l = c.warn(),
        lv = tv.leechers,
        up = if tv.up_speed > 0 { c.warn() } else { c.dim() },
        tot = format_bytes_u64(tv.uploaded),
        nxt = c.dim(),
        nv = fmt_mmss(tv.secs_to_announce),
    )
}

/// One event of the feed: time, glyph, torrent, message.
fn event_row(ev: &UiEvent, c: Caps, inner: usize) -> String {
    let ts = ev.at.format("%H:%M:%S").to_string();
    let glyph = if c.utf8 {
        ev.kind.glyph()
    } else {
        ev.kind.glyph_ascii()
    };
    let col = match ev.kind {
        EventKind::Done | EventKind::PeersUpdated | EventKind::Added | EventKind::Exported => {
            c.ok()
        }
        EventKind::UploadTick | EventKind::AnnounceSent | EventKind::Milestone => c.warn(),
        EventKind::Error => c.err(),
        EventKind::Removed => c.dim(),
    };
    let name = truncate(&ev.torrent, 18, c.utf8);
    let head = dwidth(&ts) + 1 + dwidth(glyph) + 1 + dwidth(&name) + 2;
    let msg = truncate(&ev.msg, inner.saturating_sub(2 + head), c.utf8);
    format!(
        "{d}{ts}{r} {col}{glyph}{r} {name}  {d}{msg}{r}",
        d = c.dim(),
        r = c.reset(),
    )
}

/// Width of the bar column (between its brackets), scaled to the terminal.
fn bar_width(inner: usize) -> usize {
    (inner / 6).clamp(6, 18)
}

/// Width of the name column given the fixed numeric columns and the bar.
fn name_col(inner: usize, bar_w: usize) -> usize {
    // fixed: S(5) L(5) speed(10) uploaded(11) next(6) + 5 separators + bar + 1
    let fixed = 5 + 5 + 10 + 11 + 6 + 5 + bar_w + 1;
    inner.saturating_sub(2).saturating_sub(fixed).clamp(8, 40)
}
