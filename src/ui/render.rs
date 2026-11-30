//! Pure frame rendering: turns a [`Frame`] snapshot into one ready-to-write
//! `String` of ANSI. No I/O, no locks, no globals beyond reading env once for
//! the color/unicode gates. Every line is truncated to the terminal width and
//! followed by a clear-to-EOL so a shorter frame never leaves stale glyphs.

use crate::ui::events::{EventKind, UiEvent};
use crate::ui::snapshot::Frame;
use crate::ui::view::View;
use crate::utils::{format_bytes, format_bytes_u64};

// --- raw ANSI sequences -----------------------------------------------------
const CLR_EOL: &str = "\x1b[K"; // clear from cursor to end of line
const CLR_BELOW: &str = "\x1b[J"; // clear from cursor to end of screen
const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";

// --- spinner ----------------------------------------------------------------
const SPINNER_A: [&str; 4] = ["|", "/", "-", "\\"];

/// Terminal capabilities, resolved once per frame from the environment.
#[derive(Clone, Copy)]
struct Caps {
    color: bool,
    truecolor: bool,
    utf8: bool,
}

impl Caps {
    fn detect() -> Self {
        let color = std::env::var_os("NO_COLOR").is_none();

        // Truecolor: COLORTERM is the cross-platform signal. On Windows it is
        // normally unset even on terminals that pass 24-bit color through ConPTY,
        // so also accept Windows Terminal (WT_SESSION) and VS Code / WezTerm
        // (TERM_PROGRAM). These are env-only, so no OS API is needed here.
        let colorterm_truecolor = std::env::var("COLORTERM")
            .map(|v| v == "truecolor" || v == "24bit")
            .unwrap_or(false);
        let term_program_truecolor = matches!(
            std::env::var("TERM_PROGRAM").as_deref(),
            Ok("vscode") | Ok("WezTerm") | Ok("iTerm.app")
        );
        let truecolor = colorterm_truecolor
            || term_program_truecolor
            || std::env::var_os("WT_SESSION").is_some();

        // UTF-8: LC_ALL/LANG is the POSIX signal. On Windows those are normally
        // unset, so the env check alone made every UTF-8-capable Windows terminal
        // (Windows Terminal, modern conhost, VS Code) fall back to ASCII. Query
        // the active console output code page and treat 65001 (UTF-8) as capable,
        // OR-ed with the env check so an explicit LANG still wins. The code page
        // is also forced to 65001 at startup (see draw::enter_screen), so this is
        // true in practice on a real Windows console.
        let lang_utf8 = std::env::var("LC_ALL")
            .or_else(|_| std::env::var("LANG"))
            .map(|v| {
                let up = v.to_uppercase();
                up.contains("UTF-8") || up.contains("UTF8")
            })
            .unwrap_or(false);
        let utf8 = lang_utf8 || windows_console_is_utf8();

        Caps {
            color,
            truecolor,
            utf8,
        }
    }

    /// Foreground color span (empty when colors are disabled).
    fn fg(&self, rgb: (u8, u8, u8), idx256: u8) -> String {
        if !self.color {
            return String::new();
        }
        if self.truecolor {
            format!("\x1b[38;2;{};{};{}m", rgb.0, rgb.1, rgb.2)
        } else {
            format!("\x1b[38;5;{idx256}m")
        }
    }

    fn reset(&self) -> &'static str {
        if self.color { RESET } else { "" }
    }
}

/// True when the Windows console output code page is UTF-8 (65001). Windows
/// terminals rarely set LC_ALL/LANG, so without this the env-only check made
/// every Unicode-capable Windows console (Windows Terminal, modern conhost,
/// VS Code) fall back to ASCII box-drawing. `draw::enter_screen` forces the code
/// page to 65001 at startup, so this is normally true on a real Windows console.
/// Always false on non-Windows (the LC_ALL/LANG path governs there).
#[cfg(windows)]
fn windows_console_is_utf8() -> bool {
    // GetConsoleOutputCP is a Win32 console API; declare it directly to avoid a
    // new crate (project rule: zero new crates).
    unsafe extern "system" {
        fn GetConsoleOutputCP() -> u32;
    }
    const CP_UTF8: u32 = 65001;
    unsafe { GetConsoleOutputCP() == CP_UTF8 }
}

#[cfg(not(windows))]
fn windows_console_is_utf8() -> bool {
    false
}

// palette helpers -------------------------------------------------------------
fn c_header(c: &Caps) -> String {
    c.fg((0x4e, 0xc9, 0xff), 45)
} // cyan
fn c_ok(c: &Caps) -> String {
    c.fg((0x4e, 0xc9, 0x6a), 78)
} // green
fn c_warn(c: &Caps) -> String {
    c.fg((0xe5, 0xc0, 0x7b), 179)
} // yellow
fn c_err(c: &Caps) -> String {
    c.fg((0xe0, 0x6c, 0x75), 167)
} // red
fn c_dim(c: &Caps) -> String {
    c.fg((0x80, 0x80, 0x80), 244)
} // gray

/// Display width of a string in terminal cells: skips nothing (no ANSI here),
/// counts most chars as 1 and known wide ranges (emoji) as 2. Used by builders
/// that compose plain (un-escaped) fragments.
fn dwidth(s: &str) -> usize {
    s.chars().map(cell_width).sum()
}

/// Terminal cell width of a single char, per Unicode's East Asian Width and
/// emoji tables: 2 for CJK and emoji, 0 for combining marks and controls, 1
/// otherwise. Torrent names are arbitrary text: a wrong width here shifts the
/// box borders.
fn cell_width(ch: char) -> usize {
    unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0)
}

/// Measure the *visible* cell width of a string that may contain ANSI escapes,
/// and truncate it to `max` visible cells (preserving escapes, appending RESET
/// if a color was open). Returns (clamped_string, visible_width).
fn clamp_visible(s: &str, max: usize, color: bool) -> (String, usize) {
    let mut out = String::with_capacity(s.len());
    let mut vis = 0usize;
    let mut chars = s.chars().peekable();
    let mut truncated = false;
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            // copy the whole CSI/escape sequence verbatim (it has 0 width)
            out.push(ch);
            // ESC [ ... <final byte 0x40..0x7e>, or ESC <single>
            if chars.peek() == Some(&'[') {
                out.push(chars.next().unwrap());
                for c2 in chars.by_ref() {
                    out.push(c2);
                    if ('\x40'..='\x7e').contains(&c2) {
                        break;
                    }
                }
            } else if let Some(c2) = chars.next() {
                out.push(c2);
            }
            continue;
        }
        let cw = cell_width(ch);
        if vis + cw > max {
            truncated = true;
            break;
        }
        out.push(ch);
        vis += cw;
    }
    if truncated && color {
        out.push_str(RESET);
    }
    (out, vis)
}

/// Truncate `s` to at most `max` display *cells* (not chars), appending a
/// 1-cell ellipsis if cut. Cell-aware so wide glyphs (emoji/CJK) never push the
/// result past `max` - callers rely on `dwidth(truncate(..)) <= max` to keep
/// column widths exact.
fn truncate(s: &str, max: usize, utf8: bool) -> String {
    if dwidth(s) <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    // Reserve 1 cell for the ellipsis, then take chars by accumulated cell width.
    let budget = max - 1;
    let mut out = String::with_capacity(s.len());
    let mut w = 0usize;
    for ch in s.chars() {
        let cw = cell_width(ch);
        if w + cw > budget {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push_str(if utf8 { "…" } else { "~" });
    out
}

// box-drawing glyph set ------------------------------------------------------
struct Box {
    h: &'static str,
    v: &'static str,
    tl: &'static str,
    tr: &'static str,
    bl: &'static str,
    br: &'static str,
    ml: &'static str, // tee pointing right (left edge)
    mr: &'static str, // tee pointing left  (right edge)
}

fn box_set(utf8: bool) -> Box {
    if utf8 {
        Box {
            h: "─",
            v: "│",
            tl: "┌",
            tr: "┐",
            bl: "└",
            br: "┘",
            ml: "├",
            mr: "┤",
        }
    } else {
        Box {
            h: "-",
            v: "|",
            tl: "+",
            tr: "+",
            bl: "+",
            br: "+",
            ml: "+",
            mr: "+",
        }
    }
}

/// Maximum torrent rows we draw before collapsing the rest into "(+N more)".
const MAX_VISIBLE_ROWS: usize = 12;

/// The dashboard's torrent rows for a window `term_h` rows tall: how many are
/// drawn, and whether a "(+N more)" line follows. The rest of the window goes
/// to the event feed.
fn dash_rows(term_h: usize, n: usize) -> (usize, bool) {
    // Frame chrome (6), client line and its rule (2), column header (1),
    // the feed's rule (1).
    let room = term_h.saturating_sub(10);
    let visible = n.min(MAX_VISIBLE_ROWS).min(room);
    if visible < n {
        // Keep a row for the "(+N more)" line.
        let visible = visible.min(room.saturating_sub(1));
        (visible, true)
    } else {
        (visible, false)
    }
}

/// How many feed lines fit under the dashboard's torrent rows.
pub fn feed_capacity(term_h: u16, n_rows: usize) -> usize {
    let term_h = usize::from(term_h);
    let (visible, more) = dash_rows(term_h, n_rows);
    term_h
        .saturating_sub(10 + visible + usize::from(more))
        .min(60)
}

/// The tab labels, in `View` order; key `n` selects tab `n`.
const TAB_LABELS: [&str; 4] = ["torrents", "speeds", "ratio", "settings"];

/// Build the whole frame as one ANSI string ready for `draw::paint`.
///
/// `view` selects the tab; `sel` is the highlighted torrent (Torrents tab) or
/// setting (Speeds tab).
pub fn build_frame(
    f: &Frame,
    width: u16,
    view: View,
    sel: usize,
    overlay: crate::ui::overlay::Overlay,
) -> String {
    // The environment does not change while Mirage runs: detected once.
    static CAPS: std::sync::LazyLock<Caps> = std::sync::LazyLock::new(Caps::detect);
    build_frame_with(*CAPS, f, width, view, sel, overlay)
}

fn build_frame_with(
    c: Caps,
    f: &Frame,
    width: u16,
    view: View,
    sel: usize,
    overlay: crate::ui::overlay::Overlay,
) -> String {
    let b = box_set(c.utf8);

    // Too-small terminal: don't run the layout math on a degenerate size - show
    // a single centered hint instead of a broken, clipped box.
    if (width as usize) < 40 || f.term_h < 8 {
        let msg = "terminal too small (need 40x8)";
        let mut s = String::new();
        let pad_top = f.term_h / 2;
        for _ in 0..pad_top {
            s.push_str(CLR_EOL);
            s.push_str("\r\n");
        }
        let lpad = (width as usize).saturating_sub(msg.chars().count()) / 2;
        s.push_str(&" ".repeat(lpad));
        s.push_str(&c_warn(&c));
        s.push_str(msg);
        s.push_str(c.reset());
        s.push_str(CLR_EOL);
        s.push_str(CLR_BELOW);
        return s;
    }

    let w = width.max(20) as usize;
    let inner = w.saturating_sub(2); // space between the two vertical borders

    let mut out = String::with_capacity(w * 24);

    // helper: a horizontal rule with an optional inline label, e.g. "├─ recent ─┤"
    let rule = |left: &str, right: &str, label: Option<&str>| -> String {
        let mut s = String::new();
        s.push_str(left);
        match label {
            Some(lbl) => {
                // The label may carry colours: measure and cut it by visible
                // cells, so a long torrent name never pushes the border out
                // and an escape is never cut in half.
                let (lbl, lbl_w) = clamp_visible(lbl, inner.saturating_sub(3), c.color);
                s.push_str(b.h);
                s.push(' ');
                s.push_str(&lbl);
                s.push(' ');
                for _ in 0..inner.saturating_sub(lbl_w + 3) {
                    s.push_str(b.h);
                }
            }
            None => {
                for _ in 0..inner {
                    s.push_str(b.h);
                }
            }
        }
        s.push_str(right);
        s
    };

    // Bordered content line: "│ <content padded to inner> │". The content
    // carries its own ANSI; we measure its *visible* width ourselves (skipping
    // escapes, counting wide glyphs as 2) so the right border always lands at
    // column `w` no matter how the content was built. The `vis` argument is
    // ignored except as a hint - measuring is authoritative.
    let line = |out: &mut String, content: &str, _vis: usize| {
        let avail = inner.saturating_sub(2); // leading + trailing space
        let (clamped, vis) = clamp_visible(content, avail, c.color);
        out.push_str(&c_dim(&c));
        out.push_str(b.v);
        out.push_str(c.reset());
        out.push(' ');
        out.push_str(&clamped);
        let pad = avail.saturating_sub(vis);
        for _ in 0..pad {
            out.push(' ');
        }
        out.push(' ');
        out.push_str(&c_dim(&c));
        out.push_str(b.v);
        out.push_str(c.reset());
        out.push_str(CLR_EOL);
        out.push_str("\r\n");
    };

    // ---- header -------------------------------------------------------------
    // ASCII spinner everywhere: braille (⠋⠙…) is absent from most monospace
    // fonts (incl. the bundled JetBrains Mono), where it renders as a tofu □.
    let spin = SPINNER_A[f.spinner % SPINNER_A.len()];
    let uptime = fmt_hms((f.now - f.started).num_seconds().max(0) as u64);
    // top border with title on the left and spinner+uptime on the right:
    //   ┌─ Mirage ───────────────────── ⠹ 02:14:07 ─┐
    {
        let title = " Mirage ";
        // Global upload multiplier (always x1.00 in non-TTY mode). Two decimals
        // so the 0.25/0.50 sub-unity steps read exactly. The fill computation
        // below subtracts dwidth(&right), so the wider segment is auto-accounted.
        let mult = crate::torrent::speed_multiplier();
        let paused = crate::control::is_paused();
        let right = if paused {
            format!(" PAUSED  x{mult:.2} {spin} {uptime} ")
        } else {
            format!(" x{mult:.2} {spin} {uptime} ")
        };
        // inner cells consumed by title + right; the rest is horizontal fill.
        let fill = inner.saturating_sub(dwidth(title) + dwidth(&right));
        let mut top = String::new();
        top.push_str(&c_dim(&c));
        top.push_str(b.tl);
        top.push_str(c.reset());
        top.push_str(&c_header(&c));
        top.push_str(bold_if(c.color));
        top.push_str(title);
        top.push_str(c.reset());
        top.push_str(&c_dim(&c));
        for _ in 0..fill {
            top.push_str(b.h);
        }
        top.push_str(c.reset());
        top.push_str(&if paused { c_err(&c) } else { c_header(&c) });
        top.push_str(&right);
        top.push_str(c.reset());
        top.push_str(&c_dim(&c));
        top.push_str(b.tr);
        top.push_str(c.reset());
        top.push_str(CLR_EOL);
        top.push_str("\r\n");
        out.push_str(&top);
    }

    // ---- tab strip ----------------------------------------------------------
    // "[1]torrents [2]speeds [3]ratio [4]settings", the active tab highlighted;
    // bare "[1][2][3][4]" on a narrow terminal.
    {
        let active_idx = view as usize;
        let tab_key = |i: usize| (i + 1).to_string();
        let full_w: usize = TAB_LABELS
            .iter()
            .enumerate()
            .map(|(i, lbl)| dwidth(&format!(" [{}]{} ", tab_key(i), lbl)))
            .sum();
        let mut strip = String::new();
        let avail = inner.saturating_sub(2);
        if full_w <= avail {
            for (i, lbl) in TAB_LABELS.iter().enumerate() {
                let on = i == active_idx;
                let col = if on { c_header(&c) } else { c_dim(&c) };
                strip.push_str(&col);
                if on {
                    strip.push_str(bold_if(c.color));
                }
                strip.push_str(&format!(" [{}]{} ", tab_key(i), lbl));
                strip.push_str(c.reset());
            }
        } else {
            for i in 0..TAB_LABELS.len() {
                let on = i == active_idx;
                let col = if on { c_header(&c) } else { c_dim(&c) };
                strip.push_str(&col);
                if on {
                    strip.push_str(bold_if(c.color));
                }
                strip.push_str(&format!("[{}]", tab_key(i)));
                strip.push_str(c.reset());
            }
        }
        line(&mut out, &strip, full_w.min(avail));
    }

    // separator under the tab strip
    {
        out.push_str(&c_dim(&c));
        out.push_str(&rule(b.ml, b.mr, None));
        out.push_str(c.reset());
        out.push_str(CLR_EOL);
        out.push_str("\r\n");
    }

    // ---- view body ----------------------------------------------------------
    // The overlay (if any) replaces the body on any tab. Priority order is
    // enforced in overlay::active() which is called in render_once; build_frame
    // only renders whatever was already resolved there.
    use crate::ui::overlay::Overlay;
    match overlay {
        Overlay::Help => build_help(&mut out, &c, inner, f.term_h, &line),
        Overlay::Detail => build_detail(&mut out, f, &c, &b, inner, &line, &rule),
        Overlay::ConfirmRemove => build_confirm_remove(&mut out, f, &c, &b, inner, &line, &rule),
        Overlay::Plausibility => build_plausibility(&mut out, f, &c, inner, f.term_h, &line),
        Overlay::None => match view {
            View::Torrents => build_dash(&mut out, f, &c, &b, inner, sel, &line, &rule),
            View::Speeds => build_spd(&mut out, f, &c, &b, inner, sel, &line, &rule),
            View::Ratio => build_ratio(&mut out, f, &c, inner, &line),
            View::Settings => build_settings(&mut out, f, &c, &b, inner, &line, &rule),
        },
    }

    // ---- fit the window -----------------------------------------------------
    // The footer takes the last 3 rows (rule + totals + bottom border). A
    // shorter body is padded with blank bordered rows so the footer anchors to
    // the last terminal row; a taller one is cut at a row boundary, so no view
    // can ever push the frame off the screen.
    {
        let target = f.term_h.saturating_sub(3);
        let emitted = out.matches("\r\n").count();
        if emitted > target {
            if let Some((end, _)) = out.match_indices("\r\n").nth(target.saturating_sub(1)) {
                out.truncate(end + 2);
            }
        } else {
            for _ in emitted..target {
                line(&mut out, "", 0);
            }
        }
    }

    // ---- footer -------------------------------------------------------------
    {
        out.push_str(&c_dim(&c));
        out.push_str(&rule(b.ml, b.mr, None));
        out.push_str(c.reset());
        out.push_str(CLR_EOL);
        out.push_str("\r\n");
    }
    {
        let n = f.rows.len();
        let total_up: u64 = f.rows.iter().map(|t| t.uploaded).sum();
        let total_speed: u32 = f.rows.iter().map(|t| t.up_speed).sum();
        let total_err: u32 = f.rows.iter().map(|t| t.error_count as u32).sum();
        let n_marked = f.marked.len();
        let err_span = if total_err > 0 {
            format!("{}errors {}{}", c_err(&c), total_err, c.reset())
        } else {
            format!("{}errors 0{}", c_dim(&c), c.reset())
        };
        let mark_span = if n_marked > 0 {
            format!("   {}✓ {n_marked}{}", c_ok(&c), c.reset())
        } else {
            String::new()
        };
        let plain = format!(
            "{n} torrent{plural}   ↑ total {tot}   up {spd}/s   errors {err}{mark}",
            n = n,
            plural = if n == 1 { "" } else { "s" },
            tot = format_bytes_u64(total_up),
            spd = format_bytes(total_speed),
            err = total_err,
            mark = if n_marked > 0 {
                format!("   ✓ {n_marked}")
            } else {
                String::new()
            },
        );
        let mut txt = format!(
            "{bold}{n}{r} torrent{plural}   {ok}↑ total {tot}{r}   {warn}up {spd}/s{r}   {err}{mark}",
            bold = bold_if(c.color),
            r = c.reset(),
            n = n,
            plural = if n == 1 { "" } else { "s" },
            ok = c_ok(&c),
            tot = format_bytes_u64(total_up),
            warn = c_warn(&c),
            spd = format_bytes(total_speed),
            err = err_span,
            mark = mark_span,
        );
        // Right-aligned hint. When celebrating a ratio milestone the
        // hint is replaced by a festive label; the spinner's parity provides the
        // blink - `build_frame` stays deterministic for a given Frame snapshot.
        let (hint, hint_vis): (String, usize) = if f.celebrate && f.spinner.is_multiple_of(2) {
            let lbl = format!("★ {} ★", f.celebrate_label);
            let vis = dwidth(&lbl);
            (format!("{}{lbl}{}", c_warn(&c), c.reset()), vis)
        } else {
            let lbl = "←→ tabs · ? help · q quit";
            (lbl.to_string(), dwidth(lbl))
        };
        let avail = inner.saturating_sub(2);
        let used = dwidth(&plain);
        let mut vis = used;
        if f.celebrate && f.spinner.is_multiple_of(2) {
            // Celebration hint: already colored, use as-is if it fits.
            if used + 3 + hint_vis <= avail {
                let gap = avail - used - hint_vis;
                txt.push_str(&" ".repeat(gap));
                txt.push_str(&hint);
                vis = avail;
            }
        } else {
            // Static hint: a context-sensitive ladder that surfaces the keys
            // actionable on the CURRENT tab first, then degrades to the global
            // navigation/quit hint as width shrinks, so at least "? q" survives.
            let fallbacks = footer_hints(view, overlay);
            for &candidate in fallbacks {
                let cv = dwidth(candidate);
                if used + 3 + cv <= avail {
                    let gap = avail - used - cv;
                    txt.push_str(&" ".repeat(gap));
                    txt.push_str(&c_dim(&c));
                    txt.push_str(candidate);
                    txt.push_str(c.reset());
                    vis = avail;
                    break;
                }
            }
        }
        line(&mut out, &txt, vis.min(avail));
    }

    // Wipe any stale rows from a previously taller frame BEFORE the bottom
    // border, so clearing-below doesn't touch the last row we draw.
    out.push_str(CLR_BELOW);

    // bottom border - the LAST row of the frame. No trailing newline: that would
    // push the cursor onto a row below the box, leaving a blank line (with the
    // cursor) under the footer. Keeping the cursor on the bottom border makes
    // the box occupy exactly `term_h` rows.
    {
        out.push_str(&c_dim(&c));
        out.push_str(&rule(b.bl, b.br, None));
        out.push_str(c.reset());
        out.push_str(CLR_EOL);
    }
    out
}

// ============================================================================
// Per-view body builders. Each emits its rows through the shared `line`/`rule`
// closures handed down from build_frame, so they all keep identical width / box
// / color discipline. `Line` = bordered content row, `Rule` = horizontal rule.
// ============================================================================

type Line<'a> = dyn Fn(&mut String, &str, usize) + 'a;
type Rule<'a> = dyn Fn(&str, &str, Option<&str>) -> String + 'a;

/// Emit a horizontal rule line (with optional label) through the `rule` closure.
fn rule_line(out: &mut String, c: &Caps, b: &Box, rule: &Rule, label: Option<&str>) {
    out.push_str(&c_dim(c));
    out.push_str(&rule(b.ml, b.mr, label));
    out.push_str(c.reset());
    out.push_str(CLR_EOL);
    out.push_str("\r\n");
}

/// A simple "  key   value" row used by several settings-style views.
fn kv_row(out: &mut String, c: &Caps, inner: usize, line: &Line, key: &str, val: &str, col: &str) {
    let txt = format!(
        "{d} {k:<14} {r}{col}{v}{r}",
        d = c_dim(c),
        k = key,
        r = c.reset(),
        col = col,
        v = val,
    );
    let vis = (1 + 14 + 1 + dwidth(val)).min(inner.saturating_sub(2));
    line(out, &txt, vis);
}

// ---- [1] torrents : the torrent list and the event feed -----------------------
#[allow(clippy::too_many_arguments)]
fn build_dash(
    out: &mut String,
    f: &Frame,
    c: &Caps,
    b: &Box,
    inner: usize,
    sel: usize,
    line: &Line,
    rule: &Rule,
) {
    // client line
    {
        let (content, vis) = match &f.client {
            Some(cl) => {
                let peer = truncate(&cl.peer_id, 22, c.utf8);
                let txt = format!(
                    "{lab}client{r} {bold}{name}{r}   {lab}peer{r} {peer}   {lab}key{r} {key:08X}",
                    lab = c_dim(c),
                    r = c.reset(),
                    bold = bold_if(c.color),
                    name = cl.name,
                    peer = peer,
                    key = cl.key,
                );
                let vis = dwidth("client ")
                    + dwidth(&cl.name)
                    + dwidth("   peer ")
                    + dwidth(&peer)
                    + dwidth("   key ")
                    + 8;
                (txt, vis.min(inner.saturating_sub(2)))
            }
            None => {
                let txt = format!("{}waiting for client…{}", c_dim(c), c.reset());
                (txt, dwidth("waiting for client…"))
            }
        };
        line(out, &content, vis);
    }

    // separator
    rule_line(out, c, b, rule, None);

    // ---- first-run / empty state -------------------------------------------
    // Zero torrents is the exact state a new user lands on. Show a short
    // onboarding hint instead of a bare table header + empty feed, so the
    // default tab tells the user what to do next.
    if f.rows.is_empty() {
        let dir = crate::CONFIG.load().torrent_dir.display().to_string();
        let dir = truncate(&dir, inner.saturating_sub(48), c.utf8);
        line(out, "", 0);
        line(
            out,
            &format!(
                "{cy}{bold} No torrents yet.{r}",
                cy = c_header(c),
                bold = bold_if(c.color),
                r = c.reset()
            ),
            dwidth(" No torrents yet."),
        );
        line(
            out,
            &format!(
                "{d} Drop .torrent files on this window, or into {r}{cy}{dir}{r}",
                d = c_dim(c),
                cy = c_header(c),
                r = c.reset(),
                dir = dir,
            ),
            0,
        );
        line(
            out,
            &format!(
                "{d} Press {r}{cy}?{r}{d} for keys.{r}",
                d = c_dim(c),
                cy = c_header(c),
                r = c.reset(),
            ),
            0,
        );
        return;
    }

    // ---- torrent table ------------------------------------------------------
    // Header carries the same 2-cell selection gutter as the rows (drawn by
    // emit_row), and is sized against the same table_body_w, so every column
    // lines up exactly under its heading.
    {
        let body_w = table_body_w(inner);
        let bar_w = bar_width(body_w);
        let name_w = name_col(body_w, bar_w);
        let hdr = format!(
            "{gut}{d}{name:<name_w$} {s:>5} {l:>5} {up:>10} {tot:>11} {nxt:>6} {pad}{r}",
            gut = " ".repeat(SEL_GUTTER),
            d = c_dim(c),
            r = c.reset(),
            name = "TORRENT",
            name_w = name_w,
            s = "S",
            l = "L",
            up = "↑ SPEED",
            tot = "UPLOADED",
            nxt = "NEXT",
            pad = " ".repeat(bar_w + 1),
        );
        let vis = SEL_GUTTER + name_w + 1 + 5 + 1 + 5 + 1 + 10 + 1 + 11 + 1 + 6 + 1 + bar_w + 1;
        line(out, &hdr, vis.min(inner.saturating_sub(2)));
    }

    let n = f.rows.len();
    let (visible, more) = dash_rows(f.term_h, n);
    for (i, tv) in f.rows.iter().take(visible).enumerate() {
        let (content, vis) = render_torrent_row(tv, c, inner, f.frame_peak_speed);
        emit_row(
            out,
            c,
            inner,
            line,
            &content,
            vis,
            i == sel,
            f.marked.contains(&tv.info_hash),
        );
    }
    if more {
        let hidden = n - visible;
        let text = format!("(+{hidden} more)…");
        line(
            out,
            &format!("{}{text}{}", c_dim(c), c.reset()),
            dwidth(&text),
        );
    }

    // ---- feed pane ----------------------------------------------------------
    // The "recent" box extends to the window bottom: render events, then the
    // global fill in build_frame pads the rest as blank bordered rows.
    rule_line(out, c, b, rule, Some("recent"));
    for ev in f.feed.iter() {
        let (content, vis) = render_event_row(ev, c, inner);
        line(out, &content, vis);
    }
}

// ---- ? : help overlay (full keymap) ---------------------------------------
fn build_help(out: &mut String, c: &Caps, inner: usize, term_h: usize, line: &Line) {
    // The full keymap is taller than a short window (the macOS app opens at
    // 92x28), so a single column gets clipped. Lay the sections out in two
    // columns when the window is wide enough, falling back to one column on a
    // narrow terminal. Sections are kept whole (never split across columns).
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

    // Render one section into a Vec of (ansi, visible_width) lines: a colored
    // header then "  KEY  desc" rows with the key column padded to KEY_W cells.
    const KEY_W: usize = 10;
    let render_section = |sec: &Section| -> Vec<(String, usize)> {
        let mut lines: Vec<(String, usize)> = Vec::new();
        let (title, rows) = sec;
        lines.push((
            format!("{cy}{t}{r}", cy = c_header(c), t = title, r = c.reset()),
            dwidth(title),
        ));
        for (key, desc) in rows.iter() {
            let kw = dwidth(key);
            let pad = KEY_W.saturating_sub(kw);
            let ansi = format!(
                "  {cy}{key}{r}{sp}{d}{desc}{r}",
                cy = c_header(c),
                key = key,
                r = c.reset(),
                sp = " ".repeat(pad),
                d = c_dim(c),
                desc = desc,
            );
            lines.push((ansi, 2 + kw + pad + dwidth(desc)));
        }
        lines
    };

    // Go two-column once the body is wide enough for two readable columns. The
    // macOS app opens at 92 cols (inner ~88), so the threshold sits below that;
    // the column width is derived from the actual inner width and a content cell
    // is clamped to it by the shared `line` measurement, so a long description
    // is trimmed rather than overflowing.
    const GUTTER: usize = 2;
    let two_col = inner >= 76;
    let col_w = if two_col {
        (inner.saturating_sub(GUTTER)) / 2
    } else {
        inner
    };

    // Build the column buffers. In two-column mode, greedily fill the left
    // column with whole sections up to half the total height, then the rest go
    // right; this keeps related keys together and balances the columns.
    let rendered: Vec<Vec<(String, usize)>> = SECTIONS.iter().map(&render_section).collect();
    let total_lines: usize = rendered.iter().map(|s| s.len() + 1).sum(); // +1 blank between

    let mut left: Vec<(String, usize)> = Vec::new();
    let mut right: Vec<(String, usize)> = Vec::new();
    if two_col {
        let half = total_lines / 2;
        let mut acc = 0usize;
        for sec in &rendered {
            if acc < half || left.is_empty() {
                if !left.is_empty() {
                    left.push((String::new(), 0));
                }
                left.extend(sec.iter().cloned());
                acc += sec.len() + 1;
            } else {
                if !right.is_empty() {
                    right.push((String::new(), 0));
                }
                right.extend(sec.iter().cloned());
            }
        }
    } else {
        for (i, sec) in rendered.iter().enumerate() {
            if i > 0 {
                left.push((String::new(), 0));
            }
            left.extend(sec.iter().cloned());
        }
    }

    // Compose rows: zip the two columns, padding the left cell to col_w cells so
    // the right column aligns. The left cell is clamped to col_w first so a long
    // description never shoves the right column past the border. The shared
    // `line` closure measures visible width itself, so the border lands right.
    let budget = term_h.saturating_sub(6);
    line(out, "", 0);
    let rows = left.len().max(right.len());
    for i in 0..rows.min(budget.saturating_sub(1)) {
        let (l_ansi, l_vis) = left.get(i).cloned().unwrap_or((String::new(), 0));
        if let Some((r_ansi, r_vis)) = right.get(i).filter(|_| two_col) {
            let (l_clamped, l_vis) = clamp_visible(&l_ansi, col_w, c.color);
            let pad = (col_w + GUTTER).saturating_sub(l_vis);
            let composed = format!("{l_clamped}{sp}{r_ansi}", sp = " ".repeat(pad));
            line(out, &composed, l_vis + pad + r_vis);
        } else {
            line(out, &l_ansi, l_vis);
        }
    }
}

// ---- ! : plausibility linter overlay --------------------------------------
fn build_plausibility(
    out: &mut String,
    f: &Frame,
    c: &Caps,
    inner: usize,
    term_h: usize,
    line: &Line,
) {
    use crate::ui::snapshot::PlausibilityLevel;
    let mut scratch = String::new();
    let title = format!(
        "{cy} plausibility linter{r}{d}  (does this look fake to a tracker?){r}",
        cy = c_header(c),
        r = c.reset(),
        d = c_dim(c),
    );
    line(
        &mut scratch,
        &title,
        dwidth(" plausibility linter  (does this look fake to a tracker?)"),
    );
    line(&mut scratch, "", 0);

    for flag in &f.plausibility {
        // A colored tag per severity. Ok = green, Suspect = amber, Implausible = red.
        let (col, tag) = match flag.level {
            PlausibilityLevel::Ok => (c_ok(c), "ok  "),
            PlausibilityLevel::Suspect => (c_warn(c), "warn"),
            PlausibilityLevel::Implausible => (c_warn(c), "BAD "),
        };
        let subject = truncate(&flag.subject, 22, c.utf8);
        let body = format!(
            "  {col}[{tag}]{r} {cy}{subject:<22}{r} {d}{reason}{r}",
            col = col,
            tag = tag,
            r = c.reset(),
            cy = c_header(c),
            subject = subject,
            d = c_dim(c),
            reason = flag.reason,
        );
        let plain = format!("  [{tag}] {subject:<22} {reason}", reason = flag.reason);
        line(
            &mut scratch,
            &body,
            dwidth(&plain).min(inner.saturating_sub(2)),
        );
    }

    line(&mut scratch, "", 0);
    line(
        &mut scratch,
        &format!(
            "{d}  thresholds are conservative defaults. ! or Esc to close.{r}",
            d = c_dim(c),
            r = c.reset()
        ),
        dwidth("  thresholds are conservative defaults. ! or Esc to close."),
    );

    // Same clip discipline as build_help: header 3 + footer 3 rows reserved.
    let budget = term_h.saturating_sub(6);
    for segment in scratch.split_inclusive("\r\n").take(budget) {
        out.push_str(segment);
    }
}

/// Emit a list row with the `SEL_GUTTER`-cell selection gutter at the left:
/// "› " (cyan caret) when selected, else two spaces. `content` is already sized
/// for `table_body_w` (the bordered area minus the gutter), so gutter + content
/// fits the row exactly and the columns line up under the header.
#[allow(clippy::too_many_arguments)]
fn emit_row(
    out: &mut String,
    c: &Caps,
    inner: usize,
    line: &Line,
    content: &str,
    vis: usize,
    selected: bool,
    marked: bool,
) {
    // Gutter is always SEL_GUTTER (2) cells wide.
    // Selection caret: `›` when selected, ` ` otherwise.
    // Mark indicator: replaces the space after the caret with `✓`/`*` when marked.
    let (caret, mark_char) = if c.utf8 { ("›", "✓") } else { (">", "*") };
    let gutter = match (selected, marked) {
        (true, true) => format!(
            "{cy}{caret}{ok}{mark_char}{r}",
            cy = c_header(c),
            ok = c_ok(c),
            r = c.reset(),
        ),
        (true, false) => format!("{}{} {}", c_header(c), caret, c.reset()),
        (false, true) => format!(" {ok}{mark_char}{r}", ok = c_ok(c), r = c.reset()),
        (false, false) => " ".repeat(SEL_GUTTER),
    };
    let row = format!("{gutter}{content}");
    line(out, &row, (SEL_GUTTER + vis).min(inner.saturating_sub(2)));
}

// ---- [4] settings : emulated client, network, config file --------------------
fn build_settings(
    out: &mut String,
    f: &Frame,
    c: &Caps,
    b: &Box,
    inner: usize,
    line: &Line,
    rule: &Rule,
) {
    let cfg = crate::CONFIG.load();
    rule_line(out, c, b, rule, Some("emulated client"));
    match &f.client {
        Some(cl) => {
            kv_row(out, c, inner, line, "client", &cl.name, &c_ok(c));
            kv_row(out, c, inner, line, "peer_id", &cl.peer_id, &c_dim(c));
            kv_row(out, c, inner, line, "user-agent", &cl.user_agent, &c_dim(c));
            kv_row(
                out,
                c,
                inner,
                line,
                "key",
                &format!("{:08X}", cl.key),
                &c_dim(c),
            );
            // The announce exactly as sent, torrent-specific values as `…`,
            // wrapped between parameters.
            let get = format!("GET /announce{}", cl.sample_query);
            for text in wrap_query(&get, inner.saturating_sub(4).max(10)) {
                line(
                    out,
                    &format!("{d} {text}{r}", d = c_dim(c), r = c.reset()),
                    0,
                );
            }
        }
        None => line(
            out,
            &format!("{} waiting for client…{}", c_dim(c), c.reset()),
            0,
        ),
    }
    rule_line(out, c, b, rule, Some("network"));
    kv_row(
        out,
        c,
        inner,
        line,
        "port",
        &cfg.port.to_string(),
        &c_warn(c),
    );
    kv_row(
        out,
        c,
        inner,
        line,
        "torrents",
        &home_relative(&cfg.torrent_dir),
        &c_header(c),
    );
    let stats = cfg
        .output_stats
        .as_deref()
        .map_or_else(|| String::from("off"), home_relative);
    kv_row(out, c, inner, line, "stats file", &stats, &c_dim(c));
    rule_line(out, c, b, rule, Some("config file"));
    let path = crate::config::path()
        .map(std::path::Path::to_path_buf)
        .or_else(crate::config::default_path)
        .map_or_else(|| String::from("(none)"), |p| home_relative(&p));
    kv_row(out, c, inner, line, "path", &path, &c_dim(c));
    line(
        out,
        &format!(
            "{cy} k {r}{d}new client key   {r}{cy}s {r}{d}save config{r}",
            cy = c_header(c),
            d = c_dim(c),
            r = c.reset()
        ),
        0,
    );
}

/// Split a URL query into lines of at most `width` cells, breaking after a
/// `&` when one is in reach, mid-parameter only when a parameter is longer
/// than a line.
fn wrap_query(query: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for part in query.split_inclusive('&') {
        if !current.is_empty() && dwidth(&current) + dwidth(part) > width {
            lines.push(std::mem::take(&mut current));
        }
        current.push_str(part);
        while dwidth(&current) > width {
            let head: String = current.chars().take(width).collect();
            current = current.chars().skip(width).collect();
            lines.push(head);
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// A path with the home directory shown as `~`.
fn home_relative(path: &std::path::Path) -> String {
    let text = path.display().to_string();
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && text.starts_with(&home) => {
            format!("~{}", &text[home.len()..])
        }
        _ => text,
    }
}

// ---- [4] spd : upload/download bands + multiplier -------------------------
#[allow(clippy::too_many_arguments)]
fn build_spd(
    out: &mut String,
    f: &Frame,
    c: &Caps,
    b: &Box,
    inner: usize,
    sel: usize,
    line: &Line,
    rule: &Rule,
) {
    let cfg = crate::CONFIG.load();
    let setting = |out: &mut String, idx: usize, label: &str, val: &str, arrows: bool| {
        let on = idx == sel;
        let lc = if on { c_header(c) } else { c_dim(c) };
        let mut txt = format!(
            "{lc} {label:<14} {r}{d}[ {r}{warn}{val:<13}{r}{d}]{r}",
            lc = lc,
            label = label,
            r = c.reset(),
            d = c_dim(c),
            warn = c_warn(c),
            val = val,
        );
        let mut vis = 1 + 14 + 1 + 2 + 13 + 1;
        if on && arrows {
            txt.push_str(&format!(
                "{cy}  +/- edit{r}",
                cy = c_header(c),
                r = c.reset()
            ));
            vis += dwidth("  +/- edit");
        }
        line(out, &txt, vis.min(inner.saturating_sub(2)));
    };
    rule_line(out, c, b, rule, Some("upload band"));
    setting(
        out,
        0,
        "min upload",
        &format!("{}/s", format_bytes(cfg.min_upload_rate)),
        true,
    );
    setting(
        out,
        1,
        "max upload",
        &format!("{}/s", format_bytes(cfg.max_upload_rate)),
        true,
    );
    setting(
        out,
        2,
        "multiplier",
        &format!("x{:.2}", crate::torrent::speed_multiplier()),
        true,
    );
    rule_line(out, c, b, rule, Some("download phase"));
    setting(
        out,
        3,
        "min download",
        &format!("{}/s", format_bytes(cfg.min_download_rate)),
        true,
    );
    setting(
        out,
        4,
        "max download",
        &format!("{}/s", format_bytes(cfg.max_download_rate)),
        true,
    );
    setting(
        out,
        5,
        "numwant",
        &cfg.numwant.unwrap_or(80).to_string(),
        true,
    );
    rule_line(out, c, b, rule, Some("total upload (live)"));
    let total_up: u64 = f.rows.iter().map(|t| t.uploaded).sum();
    let total_speed: u32 = f.rows.iter().map(|t| t.up_speed).sum();
    let txt = format!(
        "{d}  up {r}{warn}{spd}/s{r}{d}   Σ {r}{ok}{tot}{r}",
        d = c_dim(c),
        r = c.reset(),
        warn = c_warn(c),
        spd = format_bytes(total_speed),
        ok = c_ok(c),
        tot = format_bytes_u64(total_up),
    );
    let vis = dwidth(&format!(
        "  up {}/s   Σ {}",
        format_bytes(total_speed),
        format_bytes_u64(total_up)
    ));
    line(out, &txt, vis.min(inner.saturating_sub(2)));
}

/// Width of one torrent row's body - the bordered area (`inner-2`) minus the
/// 2-cell selection gutter. Header and rows both size against this so columns
/// line up exactly under the header.
fn table_body_w(inner: usize) -> usize {
    inner.saturating_sub(2).saturating_sub(SEL_GUTTER)
}

/// Cells reserved at the left of every list row for the selection caret.
const SEL_GUTTER: usize = 2;

fn render_torrent_row(
    tv: &crate::ui::snapshot::TorrentView,
    c: &Caps,
    inner: usize,
    peak_speed: u64,
) -> (String, usize) {
    let body_w = table_body_w(inner);
    let bar_w = bar_width(body_w);
    let name_w = name_col(body_w, bar_w);

    // The name column total width is `name_w`, and the field starts with a
    // 1-cell dot + 1 space, so the name itself gets `name_w - 2` cells. (Earlier
    // this truncated to `name_w`, making truncated names 2 cells too wide and
    // shoving the S/L/… columns left of the header for short, untruncated names.)
    let name = truncate(&tv.name, name_w.saturating_sub(2), c.utf8);
    let glyph = if c.utf8 { "●" } else { "*" };
    let colour = if tv.error_count > 0 {
        c_err(c)
    } else if tv.downloading {
        // Downloading => active (yellow), not idle.
        c_warn(c)
    } else if tv.up_speed > 0 {
        c_ok(c)
    } else {
        c_dim(c)
    };
    let dot = format!("{colour}{glyph}{}", c.reset());
    // While downloading, show "DL NN%" instead of an upload speed (upload is 0).
    let speed = if tv.downloading {
        format!("DL {}%", tv.dl_percent)
    } else if tv.up_speed > 0 {
        format!("{}/s", format_bytes(tv.up_speed))
    } else {
        "idle".to_string()
    };
    let nxt = fmt_mmss(tv.secs_to_announce);
    // While downloading, the bar shows download progress. While seeding it shows
    // a colored SPEED METER: this torrent's upload speed against the
    // session-peak single-row speed, green when it's pulling its weight, dim when
    // idle. The next-announce countdown stays available numerically in the NEXT
    // column, so no information is lost by repurposing the bar.
    let bar = if tv.downloading {
        progress_bar(tv.dl_percent as u64, 100, bar_w, c)
    } else {
        meter_bar(tv.up_speed as u64, peak_speed, bar_w, c)
    };

    // Visible-width name column already includes the colored dot (1 cell) + space.
    let name_field = format!("{dot} {name}");
    let name_vis = 2 + dwidth(&name); // dot + space + name
    let pad = name_w.saturating_sub(name_vis);
    let txt = format!(
        "{name_field}{namepad} {s}{sv:>5}{r} {l}{lv:>5}{r} {up}{spd:>10}{r} {tot:>11} {nxt}{nv:>6}{r} {bar}",
        name_field = name_field,
        namepad = " ".repeat(pad),
        s = c_ok(c),
        sv = tv.seeders,
        l = c_warn(c),
        lv = tv.leechers,
        up = if tv.up_speed > 0 { c_warn(c) } else { c_dim(c) },
        spd = speed,
        r = c.reset(),
        tot = format_bytes_u64(tv.uploaded),
        nxt = c_dim(c),
        nv = nxt,
        bar = bar,
    );
    let vis = name_w + 1 + 5 + 1 + 5 + 1 + 10 + 1 + 11 + 1 + 6 + 1 + bar_w + 1;
    (txt, vis.min(body_w))
}

fn render_event_row(ev: &UiEvent, c: &Caps, inner: usize) -> (String, usize) {
    let ts = ev.at.format("%H:%M:%S").to_string();
    let glyph = if c.utf8 {
        ev.kind.glyph()
    } else {
        ev.kind.glyph_ascii()
    };
    let col = match ev.kind {
        EventKind::Done | EventKind::PeersUpdated | EventKind::Added | EventKind::Exported => {
            c_ok(c)
        }
        EventKind::UploadTick | EventKind::AnnounceSent | EventKind::Milestone => c_warn(c),
        EventKind::Error => c_err(c),
        EventKind::Removed => c_dim(c),
    };
    let name = truncate(&ev.torrent, 18, c.utf8);
    let head_vis = dwidth(&ts) + 1 + dwidth(glyph) + 1 + dwidth(&name) + 2;
    let avail = inner.saturating_sub(2).saturating_sub(head_vis);
    let msg = truncate(&ev.msg, avail, c.utf8);
    let txt = format!(
        "{d}{ts}{r} {col}{glyph}{r} {name}  {d}{msg}{r}",
        d = c_dim(c),
        r = c.reset(),
        ts = ts,
        col = col,
        glyph = glyph,
        name = name,
        msg = msg,
    );
    let vis = (head_vis + dwidth(&msg)).min(inner.saturating_sub(2));
    (txt, vis)
}

// --- small layout helpers ----------------------------------------------------

/// Context-sensitive footer hint ladder for the current view/overlay, widest
/// first. The footer picks the first entry that fits the remaining width, so the
/// per-tab actions show on wide terminals and degrade to the global help/quit
/// hint (and finally "? q") when space runs out.
fn footer_hints(view: View, overlay: crate::ui::overlay::Overlay) -> &'static [&'static str] {
    use crate::ui::overlay::Overlay;
    // Overlays own the screen, so hint at how to leave / drive them.
    match overlay {
        Overlay::Help => return &["? / Esc close", "Esc close"],
        Overlay::Detail => return &["i info · w wire · Esc close", "Esc close", "Esc"],
        Overlay::ConfirmRemove => return &["y confirm · Esc cancel", "y / Esc"],
        Overlay::Plausibility => return &["! / Esc close", "Esc close", "Esc"],
        Overlay::None => {}
    }
    match view {
        View::Torrents => &[
            "↑↓ select · ⏎ detail · space mark · f force · x remove · ? help · q quit",
            "↑↓ select · ⏎ detail · f force · x remove · ? help",
            "↑↓ · ⏎ · f · x · ? help · q quit",
            "? help · q quit",
            "? q",
        ],
        View::Speeds => &[
            "↑↓ row · +/- edit · p pause · ? help · q quit",
            "↑↓ · +/- edit · ? help",
            "? help · q quit",
            "? q",
        ],
        View::Ratio => &[
            "←→ tabs · ↑↓ multiplier · ? help · q quit",
            "? help · q quit",
            "? q",
        ],
        View::Settings => &[
            "k new client key · s save config · ? help · q quit",
            "k new key · s save · ? help",
            "? help · q quit",
            "? q",
        ],
    }
}

/// Width of the progress bar column (between brackets), scaled to terminal.
fn bar_width(inner: usize) -> usize {
    // bar grows with width but stays reasonable
    (inner / 6).clamp(6, 18)
}

/// Height of one ratio-graph column in eighths-of-a-cell: `value/max` scaled to
/// `body_h` rows, each row split into 8 sub-cell steps. Saturating at the top so
/// a value == max fills exactly `body_h*8`. Returns 0 when `max` is 0.
fn graph_eighths(value: u64, max: u64, body_h: usize) -> u64 {
    if max == 0 {
        return 0;
    }
    let full = body_h as u128 * 8;
    ((value as u128 * full) / max as u128).min(full) as u64
}

/// Width of the torrent-name column given the fixed numeric columns + bar.
fn name_col(inner: usize, bar_w: usize) -> usize {
    // fixed: S(5) L(5) speed(10) uploaded(11) next(6) + 5 separators + bar + 1
    let fixed = 5 + 5 + 10 + 11 + 6 + 5 + bar_w + 1;
    inner.saturating_sub(2).saturating_sub(fixed).clamp(8, 40)
}

/// A bracketed block progress bar: ▕████░░░▏
fn progress_bar(done: u64, total: u64, w: usize, c: &Caps) -> String {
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
    s.push_str(&c_dim(c));
    s.push_str(lb);
    s.push_str(&c_ok(c));
    for _ in 0..filled {
        s.push_str(full);
    }
    s.push_str(&c_dim(c));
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
fn meter_bar(val: u64, max: u64, w: usize, c: &Caps) -> String {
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
        c_ok(c) // green: pulling its weight
    } else if frac10 >= 2 {
        c_warn(c) // amber: middling
    } else {
        c_dim(c) // dim: idle / trickle
    };
    let mut s = String::new();
    s.push_str(&c_dim(c));
    s.push_str(lb);
    s.push_str(&fill_col);
    for _ in 0..filled {
        s.push_str(full);
    }
    s.push_str(&c_dim(c));
    for _ in 0..w.saturating_sub(filled) {
        s.push_str(empty);
    }
    s.push_str(rb);
    s.push_str(c.reset());
    s
}

fn fmt_hms(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

fn fmt_mmss(secs: u64) -> String {
    let m = secs / 60;
    let s = secs % 60;
    if m >= 100 {
        format!("{}h", m / 60)
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn bold_if(color: bool) -> &'static str {
    if color { BOLD } else { "" }
}

// ---- [detail] per-torrent detail card overlay ------------------------
fn build_detail(
    out: &mut String,
    f: &Frame,
    c: &Caps,
    b: &Box,
    inner: usize,
    line: &Line,
    rule: &Rule,
) {
    let hash = f.detail;
    let tv = hash.and_then(|h| f.rows.iter().find(|r| r.info_hash == h));
    match tv {
        None => {
            let msg = if hash.is_some() {
                " (this torrent was removed)"
            } else {
                " (no torrent selected - press Enter on a row)"
            };
            line(
                out,
                &format!("{d}{msg}{r}", d = c_dim(c), r = c.reset()),
                dwidth(msg),
            );
            line(
                out,
                &format!("{d} Esc to close{r}", d = c_dim(c), r = c.reset()),
                dwidth(" Esc to close"),
            );
        }
        Some(tv) => {
            // Header: name + sub-tab selector.
            let sub = usize::from(f.wire);
            let sub_strip = format!(
                " {i}{info}{r}  {w}{wire}{r} ",
                i = if sub == 0 { c_header(c) } else { c_dim(c) },
                info = "[i]nfo",
                r = c.reset(),
                w = if sub == 1 { c_header(c) } else { c_dim(c) },
                wire = "[w]ire",
            );
            rule_line(
                out,
                c,
                b,
                rule,
                Some(&format!("{}{}{}", tv.name, sub_strip, "")),
            );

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
                    let err_col = if tv.error_count > 0 {
                        c_err(c)
                    } else {
                        c_dim(c)
                    };
                    let state_str = if tv.downloading {
                        "downloading"
                    } else {
                        "seeding"
                    };
                    let state_col = if tv.downloading { c_warn(c) } else { c_ok(c) };
                    kv_row(out, c, inner, line, "name", &tv.name, c.reset());
                    kv_row(out, c, inner, line, "uploaded", &up_str, &c_ok(c));
                    kv_row(out, c, inner, line, "seeders", &s_str, &c_ok(c));
                    kv_row(out, c, inner, line, "leechers", &l_str, &c_warn(c));
                    kv_row(out, c, inner, line, "next announce", &nxt_str, &c_dim(c));
                    kv_row(out, c, inner, line, "errors", &err_str, &err_col);
                    kv_row(out, c, inner, line, "state", state_str, &state_col);
                    if tv.downloading {
                        let prog_str = format!("{}%", tv.dl_percent);
                        kv_row(out, c, inner, line, "progress", &prog_str, &c_warn(c));
                    }
                    for url in tv.urls.iter() {
                        let u = truncate(url, inner.saturating_sub(20), c.utf8);
                        line(
                            out,
                            &format!("{d}  {u}{r}", d = c_dim(c), r = c.reset()),
                            2 + dwidth(&u),
                        );
                    }
                }
                _ => {
                    match &tv.last_wire {
                        None => {
                            let msg = " no announce recorded yet";
                            line(
                                out,
                                &format!("{d}{msg}{r}", d = c_dim(c), r = c.reset()),
                                dwidth(msg),
                            );
                        }
                        Some(w) => {
                            // key column width (label + " : " + padding = 12 chars)
                            const KEY_W: usize = 12;
                            let val_w = inner.saturating_sub(KEY_W).max(1);

                            kv_row(out, c, inner, line, "proto", w.proto, &c_dim(c));

                            // Wrap req over multiple lines.
                            let req_chars: Vec<char> = w.req.chars().collect();
                            let mut start = 0;
                            let mut first = true;
                            while start < req_chars.len() || first {
                                let end = (start + val_w).min(req_chars.len());
                                let chunk: String = req_chars[start..end].iter().collect();
                                if first {
                                    kv_row(out, c, inner, line, "req", &chunk, &c_dim(c));
                                    first = false;
                                } else {
                                    let pad = " ".repeat(KEY_W);
                                    line(
                                        out,
                                        &format!("{d}{pad}{chunk}{r}", d = c_dim(c), r = c.reset()),
                                        KEY_W + dwidth(&chunk),
                                    );
                                }
                                if end == req_chars.len() {
                                    break;
                                }
                                start = end;
                            }

                            let status_col = if w.status.starts_with("HTTP 2") || w.status == "OK" {
                                c_ok(c)
                            } else {
                                c_err(c)
                            };
                            kv_row(out, c, inner, line, "status", &w.status, &status_col);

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
                                    kv_row(out, c, inner, line, "resp", &chunk, &c_dim(c));
                                    first = false;
                                } else {
                                    let pad = " ".repeat(KEY_W);
                                    line(
                                        out,
                                        &format!("{d}{pad}{chunk}{r}", d = c_dim(c), r = c.reset()),
                                        KEY_W + dwidth(&chunk),
                                    );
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
            line(
                out,
                &format!(
                    "{d} Esc close · i info · w wire{r}",
                    d = c_dim(c),
                    r = c.reset()
                ),
                dwidth(" Esc close · i info · w wire"),
            );
        }
    }
}

// ---- [confirm] destructive-remove guard overlay -----------------------------
// Names the torrents about to be removed and waits for an explicit y/Enter.
// Targets were captured when `x` was pressed (overlay::open_confirm_remove), so
// a list change between prompt and confirm cannot retarget the action.
fn build_confirm_remove(
    out: &mut String,
    f: &Frame,
    c: &Caps,
    b: &Box,
    inner: usize,
    line: &Line,
    rule: &Rule,
) {
    let targets = &f.confirm;
    let n = targets.len();
    rule_line(out, c, b, rule, Some("confirm remove"));
    line(out, "", 0);
    let head = format!(
        "{rd}{bold} Remove {n} torrent{plural}?{r}",
        rd = c_err(c),
        bold = bold_if(c.color),
        n = n,
        plural = if n == 1 { "" } else { "s" },
        r = c.reset(),
    );
    line(
        out,
        &head,
        dwidth(&format!(
            " Remove {n} torrent{}?",
            if n == 1 { "" } else { "s" }
        )),
    );
    line(
        out,
        &format!(
            "{d} Each file moves to removed/ in the torrent folder and stopped is announced.{r}",
            d = c_dim(c),
            r = c.reset()
        ),
        0,
    );
    line(
        out,
        &format!(
            "{d} Move a file back to resume where it left off.{r}",
            d = c_dim(c),
            r = c.reset()
        ),
        0,
    );
    line(out, "", 0);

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
        line(
            out,
            &format!(
                "{d}   • {r}{name}",
                d = c_dim(c),
                r = c.reset(),
                name = name
            ),
            4 + dwidth(&name),
        );
    }
    if n > shown {
        let extra = n - shown;
        line(
            out,
            &format!("{d}   (+{extra} more)…{r}", d = c_dim(c), r = c.reset()),
            dwidth(&format!("   (+{extra} more)…")),
        );
    }
    line(out, "", 0);
    line(
        out,
        &format!(
            "{ok} y{r}{d} / Enter confirm   {r}{cy}Esc{r}{d} / n cancel{r}",
            ok = c_ok(c),
            cy = c_header(c),
            d = c_dim(c),
            r = c.reset(),
        ),
        dwidth(" y / Enter confirm   Esc / n cancel"),
    );
}

// ---- [0/rto] ratio: cumulative upload graph --------------------------
fn build_ratio(out: &mut String, f: &Frame, c: &Caps, inner: usize, line: &Line) {
    let uptime = (f.now - f.started).num_seconds().max(0) as u64;
    let total_up = f.rows.iter().map(|t| t.uploaded).sum::<u64>();

    if f.up_history.len() < 2 {
        line(
            out,
            &format!(
                "{d} (no history yet - accumulates after the first tick){r}",
                d = c_dim(c),
                r = c.reset()
            ),
            dwidth(" (no history yet - accumulates after the first tick)"),
        );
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
        line(
            out,
            &format!(
                "{d} (no upload yet - graph fills as the session progresses){r}",
                d = c_dim(c),
                r = c.reset()
            ),
            dwidth(" (no upload yet - graph fills as the session progresses)"),
        );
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
            d = c_dim(c),
            r = c.reset(),
            label_w = label_w
        ));
        let row_base = row as u64 * 8; // eighths at the bottom of this cell
        for &h in &eighths {
            if h >= row_base + 8 {
                // fully filled cell
                graph_row.push_str(&c_ok(c));
                graph_row.push(ramp[7]);
                graph_row.push_str(c.reset());
            } else if h > row_base {
                // partial top cell: 1..=7 eighths
                let frac = (h - row_base) as usize; // 1..=7
                graph_row.push_str(&c_ok(c));
                graph_row.push(ramp[frac - 1]);
                graph_row.push_str(c.reset());
            } else {
                graph_row.push_str(&c_dim(c));
                graph_row.push(' ');
                graph_row.push_str(c.reset());
            }
        }
        let vis = label_w + 1 + graph_w;
        line(out, &graph_row, vis);
    }

    // X axis with start/end time labels under the corners.
    if graph_rows > 0 {
        let axis = {
            let mut s = format!("{d}{:>label_w$} ", "", d = c_dim(c), label_w = label_w);
            for _ in 0..graph_w {
                s.push('─');
            }
            s.push_str(c.reset());
            s
        };
        line(out, &axis, label_w + 1 + graph_w);
        {
            let left = fmt_hms(first_secs.max(0) as u64);
            let right = fmt_hms(last_secs.max(0) as u64);
            let gap = graph_w.saturating_sub(dwidth(&left) + dwidth(&right));
            let xlabels = format!(
                "{pad}{d}{left}{sp}{right}{r}",
                pad = " ".repeat(label_w + 1),
                d = c_dim(c),
                left = left,
                sp = " ".repeat(gap),
                right = right,
                r = c.reset(),
            );
            line(out, &xlabels, label_w + 1 + graph_w);
        }
    }

    // Summary footer.
    let peak_speed = f.frame_peak_speed;
    let summary = format!(
        "{d} session {uptime}  total ↑ {tot}  peak {pk}/s{r}",
        d = c_dim(c),
        r = c.reset(),
        uptime = fmt_hms(uptime),
        tot = crate::utils::format_bytes_u64(total_up),
        pk = crate::utils::format_bytes(peak_speed.min(u32::MAX as u64) as u32),
    );
    let vis = dwidth(&format!(
        " session {}  total ↑ {}  peak {}/s",
        fmt_hms(uptime),
        crate::utils::format_bytes_u64(total_up),
        crate::utils::format_bytes(peak_speed.min(u32::MAX as u64) as u32)
    ));
    line(out, &summary, vis.min(inner.saturating_sub(2)));

    // ETA to the next ratio milestone, resolved in render_once. Hidden once the
    // top milestone is reached or before any credited rate exists.
    if let Some(secs) = f.eta_next_milestone_secs {
        let plain = format!(" next {} in {}", f.next_milestone_label, fmt_hms(secs));
        let eta = format!(
            "{d} next {ok}{m}{d} in {hms}{r}",
            d = c_dim(c),
            ok = c_ok(c),
            m = f.next_milestone_label,
            hms = fmt_hms(secs),
            r = c.reset(),
        );
        line(out, &eta, dwidth(&plain).min(inner.saturating_sub(2)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_width_basics() {
        assert_eq!(cell_width('a'), 1);
        assert_eq!(cell_width('─'), 1); // box drawing
        assert_eq!(cell_width('⠋'), 1); // braille spinner
        assert_eq!(cell_width('█'), 1); // progress block
        assert_eq!(cell_width('↑'), 1); // up arrow
        assert_eq!(cell_width('📡'), 2); // emoji (announce)
        assert_eq!(cell_width('🌱'), 2); // emoji (peers)
        assert_eq!(cell_width('日'), 2); // CJK
        // Narrow symbols the dashboard draws: one cell each.
        for ch in ['❯', '✓', '★', '⏎', '●', '⇩', '▲', '›'] {
            assert_eq!(cell_width(ch), 1, "{ch}");
        }
        assert_eq!(cell_width('\u{301}'), 0); // combining acute accent
    }

    #[test]
    fn truncate_never_exceeds_max_cells() {
        // ASCII: trivial
        assert_eq!(truncate("hello world", 5, true), "hell…");
        assert!(dwidth(&truncate("hello world", 5, true)) <= 5);
        // wide glyphs must NOT overflow the cell budget
        let s = "🔌🔌🔌test";
        for max in 1..=12 {
            let out = truncate(s, max, true);
            assert!(
                dwidth(&out) <= max,
                "truncate({s:?},{max}) = {out:?} has width {} > {max}",
                dwidth(&out)
            );
        }
        // fits-as-is returns unchanged
        assert_eq!(truncate("abc", 10, true), "abc");
    }

    #[test]
    fn clamp_visible_closes_color_on_truncation() {
        let colored = format!(
            "{}{}HELLO{}",
            c_ok(&Caps {
                color: true,
                truecolor: false,
                utf8: true
            }),
            "",
            RESET
        );
        let (out, vis) = clamp_visible(&colored, 3, true);
        assert!(vis <= 3);
        assert!(
            out.ends_with(RESET),
            "truncated colored span must end with RESET: {out:?}"
        );
    }

    #[test]
    fn meter_bar_fill_scales_and_clamps() {
        // Color off + ASCII so the body is plain '#' (full) / '-' (empty)
        // between '[' and ']' - easy to count without parsing ANSI.
        let c = Caps {
            color: false,
            truecolor: false,
            utf8: false,
        };
        let fills = |s: &str| s.matches('#').count();
        // Always the same total width: '[' + w cells + ']'.
        for (val, max, w) in [(0u64, 100u64, 10usize), (50, 100, 10), (100, 100, 10)] {
            let bar = meter_bar(val, max, w, &c);
            assert_eq!(bar.chars().count(), w + 2, "bar must be w+2 chars: {bar:?}");
        }
        assert_eq!(fills(&meter_bar(0, 100, 10, &c)), 0); // idle: empty
        assert_eq!(fills(&meter_bar(50, 100, 10, &c)), 5); // half
        assert_eq!(fills(&meter_bar(100, 100, 10, &c)), 10); // full
        // Over-max never overflows the bar width.
        assert_eq!(fills(&meter_bar(999, 100, 10, &c)), 10);
        // max==0 (no peak yet) must not divide-by-zero; treated as empty.
        let bar = meter_bar(5, 0, 10, &c);
        assert_eq!(bar.chars().count(), 12);
    }

    #[test]
    fn graph_eighths_scales_and_saturates() {
        // body_h = 10 rows => 80 eighths full scale.
        assert_eq!(graph_eighths(0, 100, 10), 0); // empty
        assert_eq!(graph_eighths(50, 100, 10), 40); // half => 40/80
        assert_eq!(graph_eighths(100, 100, 10), 80); // full
        // Over-max saturates, never exceeds body_h*8 (no overflow into a phantom row).
        assert_eq!(graph_eighths(200, 100, 10), 80);
        // max == 0 must not divide by zero.
        assert_eq!(graph_eighths(5, 0, 10), 0);
        // A monotone-increasing cumulative series yields non-decreasing heights -
        // this is the property that makes the curve a staircase, not a solid block.
        let max = 1000u64;
        let series = [0u64, 100, 100, 250, 600, 1000];
        let heights: Vec<u64> = series.iter().map(|&v| graph_eighths(v, max, 8)).collect();
        assert!(
            heights.windows(2).all(|w| w[0] <= w[1]),
            "must be monotone: {heights:?}"
        );
        assert_eq!(*heights.first().unwrap(), 0);
        assert_eq!(*heights.last().unwrap(), 64); // 8 rows * 8 == full
    }

    use crate::torrent::ScheduleReason;
    use crate::ui::overlay::Overlay;
    use crate::ui::snapshot::{ClientView, Frame, TorrentView, lint_plausibility};

    const OVERLAYS: [Overlay; 5] = [
        Overlay::None,
        Overlay::Help,
        Overlay::Detail,
        Overlay::ConfirmRemove,
        Overlay::Plausibility,
    ];
    const SIZES: [(u16, u16); 5] = [(80, 24), (92, 28), (140, 40), (60, 14), (40, 8)];

    fn row(name: &str, hash: u8, downloading: bool, errors: u16) -> TorrentView {
        TorrentView {
            name: name.to_string(),
            info_hash: [hash; 20],
            seeders: 12,
            leechers: 3,
            up_speed: if downloading { 0 } else { 1_572_864 },
            uploaded: 7_340_032_000,
            length: 734_003_200,
            secs_to_announce: 1234,
            error_count: errors,
            downloading,
            schedule_reason: ScheduleReason::Interval,
            dl_percent: if downloading { 42 } else { 100 },
            urls: vec![
                String::from("https://tracker.example.org/announce"),
                String::from("udp://tracker.example.net:6969/announce"),
            ],
            last_wire: None,
        }
    }

    fn frame(term_h: u16) -> Frame {
        let rows = vec![
            row("TorrentDeTestPourMirage", 1, false, 0),
            row("TorrentDeTestPourMirage (multi-file)", 2, true, 0),
            row(
                "TorrentDeTestPourMirage 日本語 with a very long name that must be cut",
                3,
                false,
                2,
            ),
        ];
        // A fixed instant and a fixed feed: the frame is the same on every run.
        let now = chrono::DateTime::from_timestamp(1_764_504_000, 0).unwrap();
        let event = |secs: i64, kind, torrent: &str, msg: &str| crate::ui::events::UiEvent {
            at: now - chrono::Duration::seconds(secs),
            kind,
            torrent: torrent.into(),
            msg: msg.into(),
        };
        use crate::ui::events::EventKind as K;
        let feed = vec![
            event(
                300,
                K::Added,
                "TorrentDeTestPourMirage",
                "added, 2 tracker(s)",
            ),
            event(
                299,
                K::AnnounceSent,
                "TorrentDeTestPourMirage",
                "2 tracker(s) [started]",
            ),
            event(
                298,
                K::PeersUpdated,
                "TorrentDeTestPourMirage",
                "S:12 L:3 int:1800s",
            ),
            event(120, K::UploadTick, "TorrentDeTestPourMirage", "+1.2 GB"),
            event(
                60,
                K::Error,
                "TorrentDeTestPourMirage 日本語",
                "unreachable: timed out",
            ),
            event(
                5,
                K::Done,
                "config",
                "saved to ~/.config/Mirage/config.toml",
            ),
        ];
        Frame {
            client: Some(ClientView {
                name: String::from("transmission-4.1.1"),
                peer_id: String::from("-TR4110-abcdefghijkl"),
                key: 0x5D8B_A306,
                user_agent: String::from("Transmission/4.1.1"),
                sample_query: String::from(
                    "?info_hash=…&peer_id=-TR4110-abcdefghijkl&port=51413&uploaded=…\
                     &downloaded=…&left=…&numwant=80&key=5D8BA306&compact=1\
                     &supportcrypto=1&event=started",
                ),
            }),
            started: now - chrono::Duration::seconds(5000),
            now,
            detail: Some([1; 20]),
            wire: false,
            confirm: vec![[1; 20], [2; 20]],
            plausibility: lint_plausibility(&rows, 2_097_152),
            feed: feed
                .into_iter()
                .rev()
                .take(feed_capacity(term_h, 3))
                .rev()
                .collect(),
            term_h: term_h as usize,
            spinner: 3,
            up_history: (0..120)
                .map(|i| (i * 40, (i as u64) * 61_000_000))
                .collect(),
            frame_peak_speed: 2_097_152,
            celebrate: false,
            celebrate_label: String::new(),
            eta_next_milestone_secs: Some(3_725),
            next_milestone_label: String::from("10.0×"),
            marked: Default::default(),
            rows,
        }
    }

    /// The frame as the terminal shows it: escapes removed, one string per row.
    fn screen(frame: &str) -> Vec<String> {
        let mut text = String::with_capacity(frame.len());
        let mut chars = frame.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch != '\x1b' {
                text.push(ch);
                continue;
            }
            match chars.next() {
                // CSI: parameters, then one final byte in @..~
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC: up to BEL
                Some(']') => {
                    for c in chars.by_ref() {
                        if c == '\x07' {
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
        let mut rows: Vec<String> = text.split("\r\n").map(String::from).collect();
        if rows.last().is_some_and(|r| r.is_empty()) {
            rows.pop();
        }
        rows
    }

    /// Every terminal kind: colour or not, UTF-8 or ASCII.
    const CAPS: [Caps; 4] = [
        Caps {
            color: true,
            truecolor: true,
            utf8: true,
        },
        Caps {
            color: true,
            truecolor: false,
            utf8: false,
        },
        Caps {
            color: false,
            truecolor: false,
            utf8: true,
        },
        Caps {
            color: false,
            truecolor: false,
            utf8: false,
        },
    ];

    /// Render every view under every overlay, the overlay's data set up first.
    fn each_render(caps: &[Caps], mut check: impl FnMut(u16, u16, View, Overlay, Vec<String>)) {
        for &c in caps {
            for (w, h) in SIZES {
                let f = frame(h);
                for view in View::ALL {
                    for ov in OVERLAYS {
                        let out = build_frame_with(c, &f, w, view, 1, ov);
                        check(w, h, view, ov, screen(&out));
                    }
                }
            }
        }
    }

    #[test]
    fn every_view_fits_the_terminal() {
        each_render(&CAPS, |w, h, view, ov, rows| {
            assert!(
                rows.len() <= h as usize,
                "{view:?}/{ov:?} at {w}x{h}: {} rows",
                rows.len()
            );
            let too_small = w < 40 || h < 8;
            for (i, r) in rows.iter().enumerate() {
                // The box is drawn edge to edge: every row is exactly as wide
                // as the window, so a border can never drift.
                assert!(
                    too_small || dwidth(r) == w as usize,
                    "{view:?}/{ov:?} at {w}x{h}, row {i} is {} cells: {r:?}",
                    dwidth(r)
                );
            }
            assert!(
                too_small || rows.len() == h as usize,
                "{view:?}/{ov:?} at {w}x{h}: {} rows, the box must fill the window",
                rows.len()
            );
        });
    }

    #[test]
    fn queries_wrap_between_parameters() {
        let q = "GET /announce?info_hash=…&peer_id=-TR4140-abcdefghijkl&port=51413&uploaded=…";
        let lines = wrap_query(q, 40);
        assert_eq!(lines.concat(), q, "nothing lost");
        assert!(lines.iter().all(|l| dwidth(l) <= 40), "{lines:?}");
        assert_eq!(lines[0], "GET /announce?info_hash=…&");
        // A parameter longer than a line is cut where it must.
        let long = wrap_query(&"x".repeat(25), 10);
        assert_eq!(long, vec!["x".repeat(10), "x".repeat(10), "x".repeat(5)]);
    }

    #[test]
    fn dash_rows_leave_room_for_the_more_line() {
        assert_eq!(dash_rows(28, 3), (3, false));
        assert_eq!(dash_rows(28, 30), (12, true));
        assert_eq!(dash_rows(14, 30), (3, true)); // 4 rows of room
        assert_eq!(dash_rows(8, 3), (0, true));
        assert_eq!(feed_capacity(28, 3), 15);
    }

    #[test]
    fn the_torrent_list_shows_names_and_progress() {
        let f = frame(28);
        let rows = screen(&build_frame_with(
            CAPS[0],
            &f,
            92,
            View::Torrents,
            0,
            Overlay::None,
        ))
        .join("\n");
        assert!(rows.contains("TorrentDeTestPourMirage"), "{rows}");
        assert!(
            rows.contains("DL 42%"),
            "downloading row shows its progress"
        );
        assert!(
            rows.contains("transmission-4.1.1"),
            "client line in the header"
        );
    }

    /// Writes every frame, as plain text (`.txt`, to review a layout by eye)
    /// and as sent to the terminal (`.ansi`, to diff a refactor byte for
    /// byte): `MIRAGE_DUMP_DIR=/tmp/views cargo test dump_views -- --ignored`.
    #[test]
    #[ignore]
    fn dump_views() {
        let dir = std::env::var_os("MIRAGE_DUMP_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("mirage-views"));
        std::fs::create_dir_all(&dir).unwrap();
        // The settings the frames show, fixed.
        crate::CONFIG.store(std::sync::Arc::new(crate::config::Config {
            port: 51413,
            ..crate::config::Config::default()
        }));
        for (i, &c) in CAPS.iter().enumerate() {
            for (w, h) in SIZES {
                let f = frame(h);
                for view in View::ALL {
                    for ov in OVERLAYS {
                        let out = build_frame_with(c, &f, w, view, 1, ov);
                        let name = format!("caps{i}-{w}x{h}-{view:?}-{ov:?}");
                        std::fs::write(dir.join(format!("{name}.ansi")), &out).unwrap();
                        std::fs::write(
                            dir.join(format!("{name}.txt")),
                            screen(&out).join("\n") + "\n",
                        )
                        .unwrap();
                    }
                }
            }
        }
        eprintln!("views written to {}", dir.display());
    }
}
