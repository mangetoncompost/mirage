//! The Ratio tab: the cumulative upload graph and the next milestone.

use super::Painter;
use super::text::{dwidth, fmt_hms};
use crate::ui::snapshot::Frame;

/// The cumulative upload of the session as a staircase graph, its summary,
/// and the time to the next ratio milestone.
pub(super) fn draw(p: &mut Painter, f: &Frame) {
    let c = p.c;
    let inner = p.inner;

    let uptime = (f.now - f.started).num_seconds().max(0) as u64;
    let total_up = f.rows.iter().map(|t| t.uploaded).sum::<u64>();

    if f.up_history.len() < 2 {
        p.line(&format!(
            "{d} (no history yet - accumulates after the first tick){r}",
            d = c.dim(),
            r = c.reset()
        ));
        return;
    }

    // Graph height: what the window leaves after the frame's chrome (6 rows)
    // and the lines under the graph (axis, time labels, summary, and the ETA
    // when shown), up to 20 rows. Too short a window shows the summary only.
    let under = 3 + usize::from(f.eta_next_milestone_secs.is_some());
    let body_h = f.term_h.saturating_sub(6 + under).min(20);
    let label_w = 9usize; // "12.3 GB  " right-aligned Y axis
    // label + its space + graph fill the row inside the borders' padding.
    let graph_w = inner.saturating_sub(label_w + 3).max(10);

    // If no bytes have been uploaded yet, show a flat empty graph rather than
    // filling the whole chart at zero (which happens when threshold == 0
    // makes every v >= threshold true).
    let max_up_raw = f.up_history.iter().map(|(_, v)| *v).max().unwrap_or(0);
    if max_up_raw == 0 {
        p.line(&format!(
            "{d} (no upload yet - graph fills as the session progresses){r}",
            d = c.dim(),
            r = c.reset()
        ));
        return;
    }
    let max_up = max_up_raw;
    // X axis spans the REAL recorded window [first_secs, last_secs], not [0, now].
    // Anchoring on the first sample avoids a flat dead band on the left before any
    // data existed, which is what made the old chart read as a half-empty block.
    let first_secs = f.up_history.first().map(|(s, _)| *s).unwrap_or(0);
    let last_secs = f.up_history.last().map(|(s, _)| *s).unwrap_or(first_secs);
    let span_secs = (last_secs - first_secs).max(1) as u64;

    // Each column = the latest cumulative value at-or-before that column's time
    // offset (a step/sample-and-hold), so the curve is monotone non-decreasing
    // and never dips to 0 between sparse samples the way nearest-sample did.
    let cols: Vec<u64> = (0..graph_w)
        .map(|col| {
            let target = first_secs as u64 + (col as u64 * span_secs) / graph_w.max(1) as u64;
            f.up_history
                .iter()
                .rfind(|(s, _)| (*s as u64) <= target)
                .or_else(|| f.up_history.first())
                .map(|(_, v)| *v)
                .unwrap_or(0)
        })
        .collect();

    // Sub-cell glyph ramp: each column's height is value/max scaled to body_h in
    // EIGHTHS, so the top cell of the curve shows a partial block (▁▂▃▄▅▆▇█)
    // instead of an all-or-nothing step. Fill below the top cell is solid.
    let ramp = if c.utf8 {
        ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█']
    } else {
        ['.', '.', ':', ':', '|', '|', '#', '#']
    };
    let eighths: Vec<u64> = cols
        .iter()
        .map(|&v| graph_eighths(v, max_up, body_h))
        .collect();

    // Draw graph top-to-bottom. Row r (0 = bottom) is "lit" for a column when the
    // column's height reaches into that row. A window too short for a readable
    // graph gets the summary alone.
    let graph_rows = if body_h >= 2 { body_h } else { 0 };
    for row in (0..graph_rows).rev() {
        let y_label = if row == body_h - 1 {
            crate::utils::format_bytes_u64(max_up)
        } else if row == 0 {
            "0 B".to_string()
        } else {
            String::new()
        };
        let mut graph_row = String::new();
        graph_row.push_str(&format!(
            "{d}{:>label_w$} {r}",
            y_label,
            d = c.dim(),
            r = c.reset(),
            label_w = label_w
        ));
        let row_base = row as u64 * 8; // eighths at the bottom of this cell
        for &h in &eighths {
            if h >= row_base + 8 {
                // fully filled cell
                graph_row.push_str(&c.ok());
                graph_row.push(ramp[7]);
                graph_row.push_str(c.reset());
            } else if h > row_base {
                // partial top cell: 1..=7 eighths
                let frac = (h - row_base) as usize; // 1..=7
                graph_row.push_str(&c.ok());
                graph_row.push(ramp[frac - 1]);
                graph_row.push_str(c.reset());
            } else {
                graph_row.push_str(&c.dim());
                graph_row.push(' ');
                graph_row.push_str(c.reset());
            }
        }
        p.line(&graph_row);
    }

    // X axis with start/end time labels under the corners.
    if graph_rows > 0 {
        let axis = {
            let mut s = format!("{d}{:>label_w$} ", "", d = c.dim(), label_w = label_w);
            for _ in 0..graph_w {
                s.push('─');
            }
            s.push_str(c.reset());
            s
        };
        p.line(&axis);
        {
            let left = fmt_hms(first_secs.max(0) as u64);
            let right = fmt_hms(last_secs.max(0) as u64);
            let gap = graph_w.saturating_sub(dwidth(&left) + dwidth(&right));
            let xlabels = format!(
                "{pad}{d}{left}{sp}{right}{r}",
                pad = " ".repeat(label_w + 1),
                d = c.dim(),
                left = left,
                sp = " ".repeat(gap),
                right = right,
                r = c.reset(),
            );
            p.line(&xlabels);
        }
    }

    // Summary footer.
    let peak_speed = f.frame_peak_speed;
    let summary = format!(
        "{d} session {uptime}  total ↑ {tot}  peak {pk}/s{r}",
        d = c.dim(),
        r = c.reset(),
        uptime = fmt_hms(uptime),
        tot = crate::utils::format_bytes_u64(total_up),
        pk = crate::utils::format_bytes(peak_speed.min(u32::MAX as u64) as u32),
    );
    p.line(&summary);

    // ETA to the next ratio milestone, resolved in render_once. Hidden once the
    // top milestone is reached or before any credited rate exists.
    if let Some(secs) = f.eta_next_milestone_secs {
        let eta = format!(
            "{d} next {ok}{m}{d} in {hms}{r}",
            d = c.dim(),
            ok = c.ok(),
            m = f.next_milestone_label,
            hms = fmt_hms(secs),
            r = c.reset(),
        );
        p.line(&eta);
    }
}

/// Height of one ratio-graph column in eighths-of-a-cell: `value/max` scaled to
/// `body_h` rows, each row split into 8 sub-cell steps. Saturating at the top so
/// a value == max fills exactly `body_h*8`. Returns 0 when `max` is 0.
pub(super) fn graph_eighths(value: u64, max: u64, body_h: usize) -> u64 {
    if max == 0 {
        return 0;
    }
    let full = body_h as u128 * 8;
    ((value as u128 * full) / max as u128).min(full) as u64
}
