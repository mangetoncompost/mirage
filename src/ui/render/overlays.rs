//! Cards drawn over a tab: help, a torrent's detail, the remove
//! confirmation, the plausibility linter.

use super::Painter;
use super::text::{clamp_visible, dwidth, fmt_mmss, truncate};
use super::torrents::MAX_VISIBLE_ROWS;
use crate::ui::snapshot::Frame;

/// The keymap. Two columns when the window is wide enough (the macOS app opens
/// at 92 columns), one otherwise; a section is never split across columns.
pub(super) fn help(p: &mut Painter) {
    let c = p.c;
    type Section = (&'static str, &'static [(&'static str, &'static str)]);
    const SECTIONS: &[Section] = &[
        (
            "tabs",
            &[
                ("1 2 3 4", "jump to a tab"),
                ("← → / h l", "previous / next tab"),
                ("Esc", "back to torrents / close a card"),
            ],
        ),
        (
            "torrents",
            &[
                ("↑ ↓ / k j", "select a torrent"),
                ("Enter", "detail card (i info, w wire)"),
                ("f", "announce now (selected/marked)"),
                ("x", "remove: file to removed/ (y/Esc)"),
                ("Space", "mark · a all · A none"),
            ],
        ),
        (
            "upload",
            &[
                ("p / r", "pause or resume all uploads"),
                ("↑ ↓", "multiplier (ratio, settings)"),
                ("+ -", "[speeds] edit the selected row"),
            ],
        ),
        (
            "settings",
            &[
                ("k", "new client key and peer id"),
                ("s", "save config.toml"),
            ],
        ),
        (
            "session",
            &[
                ("e", "export the session to JSON"),
                ("!", "plausibility linter"),
                ("?", "this help"),
                ("q / ^C", "quit (announces stopped)"),
            ],
        ),
    ];

    // A colored title, then "  KEY  description" rows, keys padded to KEY_W.
    const KEY_W: usize = 10;
    let render_section = |(title, rows): &Section| -> Vec<String> {
        let mut lines = vec![format!("{cy}{title}{r}", cy = c.header(), r = c.reset())];
        for (key, desc) in rows.iter() {
            lines.push(format!(
                "  {cy}{key}{r}{sp}{d}{desc}{r}",
                cy = c.header(),
                r = c.reset(),
                sp = " ".repeat(KEY_W.saturating_sub(dwidth(key))),
                d = c.dim(),
            ));
        }
        lines
    };

    const GUTTER: usize = 2;
    let two_col = p.inner >= 76;
    let col_w = p.inner.saturating_sub(GUTTER) / 2;

    // Fill the left column with whole sections up to half the total height,
    // the rest go right: related keys stay together, the columns balance.
    let rendered: Vec<Vec<String>> = SECTIONS.iter().map(render_section).collect();
    let total_lines: usize = rendered.iter().map(|s| s.len() + 1).sum(); // +1 blank between
    let mut left: Vec<String> = Vec::new();
    let mut right: Vec<String> = Vec::new();
    let mut acc = 0usize;
    for sec in &rendered {
        let column = if !two_col || acc < total_lines / 2 || left.is_empty() {
            acc += sec.len() + 1;
            &mut left
        } else {
            &mut right
        };
        if !column.is_empty() {
            column.push(String::new());
        }
        column.extend(sec.iter().cloned());
    }

    // Zip the columns. The left cell is cut to its column first, so a long
    // description never shoves the right column into the border. The frame
    // cuts a keymap taller than the window.
    p.line("");
    for i in 0..left.len().max(right.len()) {
        let l = left.get(i).map_or("", String::as_str);
        match right.get(i) {
            Some(r) => {
                let (l, l_vis) = clamp_visible(l, col_w, c.color);
                let pad = (col_w + GUTTER).saturating_sub(l_vis);
                p.line(&format!("{l}{sp}{r}", sp = " ".repeat(pad)));
            }
            None => p.line(l),
        }
    }
}

/// The plausibility linter: settings a private tracker might find
/// implausible, worst first.
pub(super) fn plausibility(p: &mut Painter, f: &Frame) {
    use crate::ui::snapshot::PlausibilityLevel;
    let c = p.c;
    let title = format!(
        "{cy} plausibility linter{r}{d}  (does this look fake to a tracker?){r}",
        cy = c.header(),
        r = c.reset(),
        d = c.dim(),
    );
    p.line(&title);
    p.line("");

    for flag in &f.plausibility {
        // A colored tag per severity. Ok = green, Suspect = amber, Implausible = red.
        let (col, tag) = match flag.level {
            PlausibilityLevel::Ok => (c.ok(), "ok  "),
            PlausibilityLevel::Suspect => (c.warn(), "warn"),
            PlausibilityLevel::Implausible => (c.warn(), "BAD "),
        };
        let subject = truncate(&flag.subject, 22, c.utf8);
        let body = format!(
            "  {col}[{tag}]{r} {cy}{subject:<22}{r} {d}{reason}{r}",
            col = col,
            tag = tag,
            r = c.reset(),
            cy = c.header(),
            subject = subject,
            d = c.dim(),
            reason = flag.reason,
        );
        p.line(&body);
    }

    p.line("");
    p.line(&format!(
        "{d}  thresholds are conservative defaults. ! or Esc to close.{r}",
        d = c.dim(),
        r = c.reset()
    ));

    // A list taller than the window is cut by the frame.
}

// ---- [detail] per-torrent detail card overlay ------------------------
pub(super) fn detail(p: &mut Painter, f: &Frame) {
    let c = p.c;
    let inner = p.inner;

    let hash = f.detail;
    let tv = hash.and_then(|h| f.rows.iter().find(|r| r.info_hash == h));
    match tv {
        None => {
            let msg = if hash.is_some() {
                " (this torrent was removed)"
            } else {
                " (no torrent selected - press Enter on a row)"
            };
            p.line(&format!("{d}{msg}{r}", d = c.dim(), r = c.reset()));
            p.line(&format!("{d} Esc to close{r}", d = c.dim(), r = c.reset()));
        }
        Some(tv) => {
            // Header: name + sub-tab selector.
            let sub = usize::from(f.wire);
            let sub_strip = format!(
                " {i}{info}{r}  {w}{wire}{r} ",
                i = if sub == 0 { c.header() } else { c.dim() },
                info = "[i]nfo",
                r = c.reset(),
                w = if sub == 1 { c.header() } else { c.dim() },
                wire = "[w]ire",
            );
            p.rule(Some(&format!("{}{}{}", tv.name, sub_strip, "")));

            match sub {
                0 => {
                    // Info sub-view: key facts. Bind temporaries so &String lives
                    // long enough across the kv_row call.
                    let up_str = crate::utils::format_bytes_u64(tv.uploaded);
                    let s_str = tv.seeders.to_string();
                    let l_str = tv.leechers.to_string();
                    let nxt_str = format!(
                        "{} ({})",
                        fmt_mmss(tv.secs_to_announce),
                        tv.schedule_reason.label()
                    );
                    let err_str = tv.error_count.to_string();
                    let err_col = if tv.error_count > 0 { c.err() } else { c.dim() };
                    let state_str = if tv.downloading {
                        "downloading"
                    } else {
                        "seeding"
                    };
                    let state_col = if tv.downloading { c.warn() } else { c.ok() };
                    p.kv("name", &tv.name, c.reset());
                    p.kv("uploaded", &up_str, &c.ok());
                    p.kv("seeders", &s_str, &c.ok());
                    p.kv("leechers", &l_str, &c.warn());
                    p.kv("next announce", &nxt_str, &c.dim());
                    p.kv("errors", &err_str, &err_col);
                    p.kv("state", state_str, &state_col);
                    if tv.downloading {
                        let prog_str = format!("{}%", tv.dl_percent);
                        p.kv("progress", &prog_str, &c.warn());
                    }
                    for url in tv.urls.iter() {
                        let u = truncate(url, inner.saturating_sub(20), c.utf8);
                        p.line(&format!("{d}  {u}{r}", d = c.dim(), r = c.reset()));
                    }
                }
                _ => {
                    match &tv.last_wire {
                        None => {
                            let msg = " no announce recorded yet";
                            p.line(&format!("{d}{msg}{r}", d = c.dim(), r = c.reset()));
                        }
                        Some(w) => {
                            // key column width (label + " : " + padding = 12 chars)
                            const KEY_W: usize = 12;
                            let val_w = inner.saturating_sub(KEY_W).max(1);

                            p.kv("proto", w.proto, &c.dim());

                            // Wrap req over multiple lines.
                            let req_chars: Vec<char> = w.req.chars().collect();
                            let mut start = 0;
                            let mut first = true;
                            while start < req_chars.len() || first {
                                let end = (start + val_w).min(req_chars.len());
                                let chunk: String = req_chars[start..end].iter().collect();
                                if first {
                                    p.kv("req", &chunk, &c.dim());
                                    first = false;
                                } else {
                                    let pad = " ".repeat(KEY_W);
                                    p.line(&format!(
                                        "{d}{pad}{chunk}{r}",
                                        d = c.dim(),
                                        r = c.reset()
                                    ));
                                }
                                if end == req_chars.len() {
                                    break;
                                }
                                start = end;
                            }

                            let status_col = if w.status.starts_with("HTTP 2") || w.status == "OK" {
                                c.ok()
                            } else {
                                c.err()
                            };
                            p.kv("status", &w.status, &status_col);

                            // Wrap resp over multiple lines.
                            let resp_str = if w.resp.is_empty() {
                                "(empty)"
                            } else {
                                &w.resp
                            };
                            let resp_chars: Vec<char> = resp_str.chars().collect();
                            let mut start = 0;
                            let mut first = true;
                            while start < resp_chars.len() || first {
                                let end = (start + val_w).min(resp_chars.len());
                                let chunk: String = resp_chars[start..end].iter().collect();
                                if first {
                                    p.kv("resp", &chunk, &c.dim());
                                    first = false;
                                } else {
                                    let pad = " ".repeat(KEY_W);
                                    p.line(&format!(
                                        "{d}{pad}{chunk}{r}",
                                        d = c.dim(),
                                        r = c.reset()
                                    ));
                                }
                                if end == resp_chars.len() {
                                    break;
                                }
                                start = end;
                            }
                        }
                    }
                }
            }
            // Navigation hint - always visible at the bottom of the card.
            p.line(&format!(
                "{d} Esc close · i info · w wire{r}",
                d = c.dim(),
                r = c.reset()
            ));
        }
    }
}

// ---- [confirm] destructive-remove guard overlay -----------------------------
// Names the torrents about to be removed and waits for an explicit y/Enter.
// Targets were captured when `x` was pressed (overlay::open_confirm_remove), so
// a list change between prompt and confirm cannot retarget the action.
pub(super) fn confirm_remove(p: &mut Painter, f: &Frame) {
    let c = p.c;
    let inner = p.inner;

    let targets = &f.confirm;
    let n = targets.len();
    p.rule(Some("confirm remove"));
    p.line("");
    let head = format!(
        "{rd}{bold} Remove {n} torrent{plural}?{r}",
        rd = c.err(),
        bold = c.bold(),
        n = n,
        plural = if n == 1 { "" } else { "s" },
        r = c.reset(),
    );
    p.line(&head);
    p.line(&format!(
        "{d} Each file moves to removed/ in the torrent folder and stopped is announced.{r}",
        d = c.dim(),
        r = c.reset()
    ));
    p.line(&format!(
        "{d} Move a file back to resume where it left off.{r}",
        d = c.dim(),
        r = c.reset()
    ));
    p.line("");

    // Name the affected torrents (capped), resolving each hash against the frame.
    let shown = n.min(MAX_VISIBLE_ROWS);
    for h in targets.iter().take(shown) {
        let name = f
            .rows
            .iter()
            .find(|r| r.info_hash == *h)
            .map(|r| r.name.as_str())
            .unwrap_or("(removed)");
        let name = truncate(name, inner.saturating_sub(6), c.utf8);
        p.line(&format!(
            "{d}   • {r}{name}",
            d = c.dim(),
            r = c.reset(),
            name = name
        ));
    }
    if n > shown {
        let extra = n - shown;
        p.line(&format!(
            "{d}   (+{extra} more)…{r}",
            d = c.dim(),
            r = c.reset()
        ));
    }
    p.line("");
    p.line(&format!(
        "{ok} y{r}{d} / Enter confirm   {r}{cy}Esc{r}{d} / n cancel{r}",
        ok = c.ok(),
        cy = c.header(),
        d = c.dim(),
        r = c.reset(),
    ));
}
