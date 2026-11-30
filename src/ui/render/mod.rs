//! Pure frame rendering: turns a [`Frame`] snapshot into one ready-to-write
//! `String` of ANSI. No I/O, no locks. Every row is cut to the terminal width
//! and followed by a clear-to-EOL, so a shorter frame never leaves stale
//! glyphs, and the frame always fills the window exactly.
//!
//! The frame is a box: a top border, the tab strip, the active tab's body (or
//! an overlay card), and a footer. Each tab and card lives in its own module
//! and draws through a [`Painter`], which owns the box's geometry and glyphs.

mod overlays;
mod ratio;
mod settings;
mod speeds;
mod text;
mod torrents;
mod widgets;

#[cfg(test)]
mod tests;

pub use torrents::feed_capacity;

use crate::ui::overlay::Overlay;
use crate::ui::snapshot::Frame;
use crate::ui::view::View;
use crate::utils::{format_bytes, format_bytes_u64};
use text::{clamp_visible, dwidth, fmt_hms};

// --- raw ANSI sequences -----------------------------------------------------
const CLR_EOL: &str = "\x1b[K"; // clear from cursor to end of line
const CLR_BELOW: &str = "\x1b[J"; // clear from cursor to end of screen
const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";

/// ASCII spinner everywhere: braille (⠋⠙…) is absent from most monospace
/// fonts, where it renders as a tofu box.
const SPINNER: [&str; 4] = ["|", "/", "-", "\\"];

/// The tab labels, in `View` order; key `n` selects tab `n`.
const TAB_LABELS: [&str; 4] = ["torrents", "speeds", "ratio", "settings"];

/// Terminal capabilities, detected once from the environment.
#[derive(Clone, Copy, Debug)]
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
        // unset, so the active console code page counts too (65001 is UTF-8;
        // `draw::enter_screen` forces it at startup).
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

    fn header(&self) -> String {
        self.fg((0x4e, 0xc9, 0xff), 45) // cyan
    }
    fn ok(&self) -> String {
        self.fg((0x4e, 0xc9, 0x6a), 78) // green
    }
    fn warn(&self) -> String {
        self.fg((0xe5, 0xc0, 0x7b), 179) // yellow
    }
    fn err(&self) -> String {
        self.fg((0xe0, 0x6c, 0x75), 167) // red
    }
    fn dim(&self) -> String {
        self.fg((0x80, 0x80, 0x80), 244) // gray
    }
    fn bold(&self) -> &'static str {
        if self.color { BOLD } else { "" }
    }
    fn reset(&self) -> &'static str {
        if self.color { RESET } else { "" }
    }
}

/// True when the Windows console output code page is UTF-8 (65001).
#[cfg(windows)]
fn windows_console_is_utf8() -> bool {
    // A Win32 console API, declared directly rather than through a crate.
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

/// Box-drawing glyphs, Unicode or ASCII.
struct Glyphs {
    h: &'static str,
    v: &'static str,
    tl: &'static str,
    tr: &'static str,
    bl: &'static str,
    br: &'static str,
    ml: &'static str, // tee pointing right (left edge)
    mr: &'static str, // tee pointing left  (right edge)
}

impl Glyphs {
    fn new(utf8: bool) -> Self {
        if utf8 {
            Glyphs {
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
            Glyphs {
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
}

/// The frame being drawn: every view writes its rows through it, so all of
/// them keep the same borders, widths and colors.
struct Painter {
    c: Caps,
    g: Glyphs,
    out: String,
    /// Cells between the two vertical borders.
    inner: usize,
}

impl Painter {
    fn new(c: Caps, width: usize, term_h: usize) -> Self {
        Painter {
            c,
            g: Glyphs::new(c.utf8),
            out: String::with_capacity(width * term_h * 2),
            inner: width.saturating_sub(2),
        }
    }

    /// A bordered row: `│ content │`. The content carries its own escapes;
    /// its visible width is measured (wide glyphs count two) and cut to fit,
    /// so the right border always lands on the last column.
    fn line(&mut self, content: &str) {
        let avail = self.inner.saturating_sub(2); // leading + trailing space
        let (clamped, vis) = clamp_visible(content, avail, self.c.color);
        let dim = self.c.dim();
        self.out.push_str(&dim);
        self.out.push_str(self.g.v);
        self.out.push_str(self.c.reset());
        self.out.push(' ');
        self.out.push_str(&clamped);
        for _ in 0..avail.saturating_sub(vis) {
            self.out.push(' ');
        }
        self.out.push(' ');
        self.out.push_str(&dim);
        self.out.push_str(self.g.v);
        self.out.push_str(self.c.reset());
        self.out.push_str(CLR_EOL);
        self.out.push_str("\r\n");
    }

    /// A rule across the box, optionally labelled: `├─ label ───┤`.
    fn rule(&mut self, label: Option<&str>) {
        let rule = self.border(self.g.ml, self.g.mr, label);
        self.push_dim(&rule);
        self.out.push_str("\r\n");
    }

    /// A "key   value" row, the value in `col`.
    fn kv(&mut self, key: &str, val: &str, col: &str) {
        let c = self.c;
        self.line(&format!(
            "{d} {key:<14} {r}{col}{val}{r}",
            d = c.dim(),
            r = c.reset(),
        ));
    }

    /// A key with a value on several rows, each aligned under the first.
    fn kv_lines(&mut self, key: &str, lines: &[String], col: &str) {
        for (i, line) in lines.iter().enumerate() {
            self.kv(if i == 0 { key } else { "" }, line, col);
        }
    }

    /// Cells left for a `kv` value: the row minus the key column.
    fn value_width(&self) -> usize {
        self.inner.saturating_sub(2 + 16).max(10)
    }

    /// A horizontal border from `left` to `right`, with an optional label. A
    /// label may carry colors: it is measured and cut by visible cells, so a
    /// long torrent name never pushes the border out and an escape is never
    /// cut in half.
    fn border(&self, left: &str, right: &str, label: Option<&str>) -> String {
        let mut s = String::from(left);
        match label {
            Some(lbl) => {
                let (lbl, lbl_w) = clamp_visible(lbl, self.inner.saturating_sub(3), self.c.color);
                s.push_str(self.g.h);
                s.push(' ');
                s.push_str(&lbl);
                // The label's own colors end with a reset: back to the
                // rule's gray for the rest of it.
                s.push_str(&self.c.dim());
                s.push(' ');
                for _ in 0..self.inner.saturating_sub(lbl_w + 3) {
                    s.push_str(self.g.h);
                }
            }
            None => {
                for _ in 0..self.inner {
                    s.push_str(self.g.h);
                }
            }
        }
        s.push_str(right);
        s
    }

    /// `text` in the dim color, then clear to the end of the line.
    fn push_dim(&mut self, text: &str) {
        let dim = self.c.dim();
        self.out.push_str(&dim);
        self.out.push_str(text);
        self.out.push_str(self.c.reset());
        self.out.push_str(CLR_EOL);
    }

    /// Rows written so far.
    fn rows(&self) -> usize {
        self.out.matches("\r\n").count()
    }

    /// Make the frame exactly `rows` rows so far: blank bordered rows when
    /// short, cut at a row boundary when long, so no view can ever push the
    /// frame off the screen.
    fn fit(&mut self, rows: usize) {
        let written = self.rows();
        if written > rows {
            if let Some((end, _)) = self.out.match_indices("\r\n").nth(rows.saturating_sub(1)) {
                self.out.truncate(end + 2);
            }
        } else {
            for _ in written..rows {
                self.line("");
            }
        }
    }
}

/// Build the whole frame as one ANSI string ready for `draw::paint`.
///
/// `view` selects the tab; `sel` is the highlighted torrent (Torrents tab) or
/// setting (Speeds tab).
pub fn build_frame(f: &Frame, width: u16, view: View, sel: usize, overlay: Overlay) -> String {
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
    overlay: Overlay,
) -> String {
    // Too-small terminal: don't run the layout math on a degenerate size - show
    // a single centered hint instead of a broken, clipped box.
    if (width as usize) < 40 || f.term_h < 8 {
        return too_small(c, width, f.term_h);
    }
    let mut p = Painter::new(c, width.max(20) as usize, f.term_h);

    top_border(&mut p, f);
    tab_strip(&mut p, view);
    let separator = p.border(p.g.ml, p.g.mr, None);
    p.push_dim(&separator);
    p.out.push_str("\r\n");

    // The overlay (if any) replaces the body on any tab.
    match overlay {
        Overlay::Help => overlays::help(&mut p),
        Overlay::Detail => overlays::detail(&mut p, f),
        Overlay::ConfirmRemove => overlays::confirm_remove(&mut p, f),
        Overlay::Plausibility => overlays::plausibility(&mut p, f),
        Overlay::None => match view {
            View::Torrents => torrents::draw(&mut p, f, sel),
            View::Speeds => speeds::draw(&mut p, f, sel),
            View::Ratio => ratio::draw(&mut p, f),
            View::Settings => settings::draw(&mut p, f),
        },
    }

    // The footer takes the last 3 rows (rule + totals + bottom border).
    p.fit(f.term_h.saturating_sub(3));
    p.rule(None);
    footer(&mut p, f, view, overlay);
    // Wipe any stale rows from a previously taller frame BEFORE the bottom
    // border, so clearing-below doesn't touch the last row we draw.
    p.out.push_str(CLR_BELOW);
    // The bottom border is the LAST row, with no newline after it: the cursor
    // stays on it, so the box occupies exactly `term_h` rows.
    let bottom = p.border(p.g.bl, p.g.br, None);
    p.push_dim(&bottom);
    p.out
}

/// A single centered hint, instead of a box too small to be drawn.
fn too_small(c: Caps, width: u16, term_h: usize) -> String {
    let msg = "terminal too small (need 40x8)";
    let mut s = String::new();
    for _ in 0..term_h / 2 {
        s.push_str(CLR_EOL);
        s.push_str("\r\n");
    }
    let lpad = (width as usize).saturating_sub(msg.chars().count()) / 2;
    s.push_str(&" ".repeat(lpad));
    s.push_str(&c.warn());
    s.push_str(msg);
    s.push_str(c.reset());
    s.push_str(CLR_EOL);
    s.push_str(CLR_BELOW);
    s
}

/// `┌ Mirage ──────────── PAUSED  x1.00 / 02:14:07 ┐`: the global upload
/// multiplier (two decimals, so 0.25 and 0.50 read exactly), the spinner and
/// the uptime, with the pause in red when it is on.
fn top_border(p: &mut Painter, f: &Frame) {
    let c = p.c;
    let spin = SPINNER[f.spinner % SPINNER.len()];
    let uptime = fmt_hms(crate::clock::secs_between(f.started, f.now));
    let title = " Mirage ";
    let mult = crate::torrent::speed_multiplier();
    let paused = crate::control::is_paused();
    let right = if paused {
        format!(" PAUSED  x{mult:.2} {spin} {uptime} ")
    } else {
        format!(" x{mult:.2} {spin} {uptime} ")
    };
    let fill = p.inner.saturating_sub(dwidth(title) + dwidth(&right));
    let mut top = String::new();
    top.push_str(&c.dim());
    top.push_str(p.g.tl);
    top.push_str(c.reset());
    top.push_str(&c.header());
    top.push_str(c.bold());
    top.push_str(title);
    top.push_str(c.reset());
    top.push_str(&c.dim());
    for _ in 0..fill {
        top.push_str(p.g.h);
    }
    top.push_str(c.reset());
    top.push_str(&if paused { c.err() } else { c.header() });
    top.push_str(&right);
    top.push_str(c.reset());
    top.push_str(&c.dim());
    top.push_str(p.g.tr);
    top.push_str(c.reset());
    top.push_str(CLR_EOL);
    top.push_str("\r\n");
    p.out.push_str(&top);
}

/// "[1]torrents [2]speeds [3]ratio [4]settings", the active tab highlighted;
/// bare "[1][2][3][4]" on a narrow terminal.
fn tab_strip(p: &mut Painter, view: View) {
    let c = p.c;
    let active = view as usize;
    let full_w: usize = TAB_LABELS
        .iter()
        .enumerate()
        .map(|(i, lbl)| dwidth(&format!(" [{}]{} ", i + 1, lbl)))
        .sum();
    let wide = full_w <= p.inner.saturating_sub(2);
    let mut strip = String::new();
    for (i, lbl) in TAB_LABELS.iter().enumerate() {
        let on = i == active;
        strip.push_str(&if on { c.header() } else { c.dim() });
        if on {
            strip.push_str(c.bold());
        }
        if wide {
            strip.push_str(&format!(" [{}]{} ", i + 1, lbl));
        } else {
            strip.push_str(&format!("[{}]", i + 1));
        }
        strip.push_str(c.reset());
    }
    p.line(&strip);
}

/// Session totals on the left; on the right, a ratio milestone being
/// celebrated, or the keys that act on the current tab.
fn footer(p: &mut Painter, f: &Frame, view: View, overlay: Overlay) {
    let c = p.c;
    let n = f.rows.len();
    let total_up: u64 = f.rows.iter().map(|t| t.uploaded).sum();
    let total_speed: u32 = f.rows.iter().map(|t| t.up_speed).sum();
    let total_err: u32 = f.rows.iter().map(|t| t.error_count as u32).sum();
    let n_marked = f.marked.len();
    let plural = if n == 1 { "" } else { "s" };
    let err_span = if total_err > 0 {
        format!("{}errors {}{}", c.err(), total_err, c.reset())
    } else {
        format!("{}errors 0{}", c.dim(), c.reset())
    };
    let (mark_span, mark_plain) = if n_marked > 0 {
        (
            format!("   {}✓ {n_marked}{}", c.ok(), c.reset()),
            format!("   ✓ {n_marked}"),
        )
    } else {
        (String::new(), String::new())
    };
    let plain = format!(
        "{n} torrent{plural}   ↑ total {tot}   up {spd}/s   errors {total_err}{mark_plain}",
        tot = format_bytes_u64(total_up),
        spd = format_bytes(total_speed),
    );
    let mut txt = format!(
        "{bold}{n}{r} torrent{plural}   {ok}↑ total {tot}{r}   {warn}up {spd}/s{r}   {err_span}{mark_span}",
        bold = c.bold(),
        r = c.reset(),
        ok = c.ok(),
        tot = format_bytes_u64(total_up),
        warn = c.warn(),
        spd = format_bytes(total_speed),
    );
    let avail = p.inner.saturating_sub(2);
    let used = dwidth(&plain);
    // The spinner's parity makes the milestone label blink; the frame stays a
    // pure function of its snapshot.
    if f.celebrate && f.spinner.is_multiple_of(2) {
        let label = format!("★ {} ★", f.celebrate_label);
        let vis = dwidth(&label);
        if used + 3 + vis <= avail {
            txt.push_str(&" ".repeat(avail - used - vis));
            txt.push_str(&c.warn());
            txt.push_str(&label);
            txt.push_str(c.reset());
        }
    } else if let Some(hint) = footer_hints(view, overlay)
        .iter()
        .find(|h| used + 3 + dwidth(h) <= avail)
    {
        // The widest hint that fits: the current tab's keys first, down to
        // "? q" on a narrow terminal.
        txt.push_str(&" ".repeat(avail - used - dwidth(hint)));
        txt.push_str(&c.dim());
        txt.push_str(hint);
        txt.push_str(c.reset());
    }
    p.line(&txt);
}

/// The footer's hints for the current tab or card, widest first.
fn footer_hints(view: View, overlay: Overlay) -> &'static [&'static str] {
    // Cards own the screen: hint at how to drive and leave them.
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
