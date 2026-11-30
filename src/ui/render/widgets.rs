//! Bars drawn inside rows.

use super::Caps;

/// A bracketed block progress bar: ▕████░░░▏
pub(super) fn progress_bar(done: u64, total: u64, w: usize, c: Caps) -> String {
    let filled = (w as u64 * done)
        .checked_div(total)
        .unwrap_or(0)
        .min(w as u64) as usize;
    let (lb, rb, full, empty) = if c.utf8 {
        ("▕", "▏", "█", "░")
    } else {
        ("[", "]", "#", "-")
    };
    let mut s = String::new();
    s.push_str(&c.dim());
    s.push_str(lb);
    s.push_str(&c.ok());
    for _ in 0..filled {
        s.push_str(full);
    }
    s.push_str(&c.dim());
    for _ in 0..w.saturating_sub(filled) {
        s.push_str(empty);
    }
    s.push_str(rb);
    s.push_str(c.reset());
    s
}

/// A bracketed speed meter: like [`progress_bar`] but the fill is `val / max`
/// (a torrent's upload speed against the session-peak summed speed) and the
/// filled glyphs are colored by how hot the row is - green when it's carrying a
/// healthy share of the upload, amber in the mid-band, dim when nearly idle.
/// More upload is *good* for a ratio tool, so a fuller bar is greener, never red.
pub(super) fn meter_bar(val: u64, max: u64, w: usize, c: Caps) -> String {
    let max = max.max(1);
    let filled = ((w as u128 * val as u128) / max as u128).min(w as u128) as usize;
    let (lb, rb, full, empty) = if c.utf8 {
        ("▕", "▏", "▆", "░")
    } else {
        ("[", "]", "#", "-")
    };
    // Color by fill fraction (in tenths) so the scale is stable across widths.
    let frac10 = (filled * 10) / w.max(1);
    let fill_col = if frac10 >= 6 {
        c.ok() // green: pulling its weight
    } else if frac10 >= 2 {
        c.warn() // amber: middling
    } else {
        c.dim() // dim: idle / trickle
    };
    let mut s = String::new();
    s.push_str(&c.dim());
    s.push_str(lb);
    s.push_str(&fill_col);
    for _ in 0..filled {
        s.push_str(full);
    }
    s.push_str(&c.dim());
    for _ in 0..w.saturating_sub(filled) {
        s.push_str(empty);
    }
    s.push_str(rb);
    s.push_str(c.reset());
    s
}
