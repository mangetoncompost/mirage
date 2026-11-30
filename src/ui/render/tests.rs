//! Render tests: text measurement, widgets, and every tab and card drawn on
//! every kind of terminal, which must fill the window exactly.

use super::ratio::graph_eighths;
use super::text::{cell_width, clamp_visible, dwidth, truncate, wrap_text};
use super::torrents::{dash_rows, feed_capacity};
use super::widgets::meter_bar;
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
    let caps = Caps {
        color: true,
        truecolor: false,
        utf8: true,
    };
    let colored = format!("{}HELLO{}", caps.ok(), RESET);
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
        let bar = meter_bar(val, max, w, c);
        assert_eq!(bar.chars().count(), w + 2, "bar must be w+2 chars: {bar:?}");
    }
    assert_eq!(fills(&meter_bar(0, 100, 10, c)), 0); // idle: empty
    assert_eq!(fills(&meter_bar(50, 100, 10, c)), 5); // half
    assert_eq!(fills(&meter_bar(100, 100, 10, c)), 10); // full
    // Over-max never overflows the bar width.
    assert_eq!(fills(&meter_bar(999, 100, 10, c)), 10);
    // max==0 (no peak yet) must not divide-by-zero; treated as empty.
    let bar = meter_bar(5, 0, 10, c);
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
    let now = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_764_504_000);
    let event = |secs: u64, kind, torrent: &str, msg: &str| crate::ui::events::UiEvent {
        at: now - std::time::Duration::from_secs(secs),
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
        started: now - std::time::Duration::from_secs(5000),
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
    let lines = wrap_text(q, 40);
    assert_eq!(lines.concat(), q, "nothing lost");
    assert!(lines.iter().all(|l| dwidth(l) <= 40), "{lines:?}");
    assert_eq!(lines[0], "GET /announce?info_hash=…&");
    // A parameter longer than a line is cut where it must.
    let long = wrap_text(&"x".repeat(25), 10);
    assert_eq!(long, vec!["x".repeat(10), "x".repeat(10), "x".repeat(5)]);
}

#[test]
fn the_wire_view_shows_the_whole_exchange() {
    // A real announce, longer than any row: once wrapped, every character
    // must still be on screen (the old wrap lost a few at each cut).
    let req = "http://127.0.0.1:18081/announce?info_hash=%7B%3A%3EO%0F%F3%87%83%26%B9Q\
               %E9%F4%07%CEM%3Bd%BCL&peer_id=-TR4140-g3rv0j9ic7zr&port=51413&uploaded=0\
               &downloaded=788529152&left=0&numwant=80&key=9D80D48C&compact=1\
               &supportcrypto=1&event=started";
    let resp = "d8:completei810e10:incompletei26e8:intervali1800e5:peers0:e";
    let mut f = frame(28);
    f.wire = true;
    f.rows[0].last_wire = Some(crate::torrent::WireCapture {
        proto: "HTTP",
        req: req.into(),
        status: "HTTP 200".into(),
        resp: resp.into(),
    });
    for (w, h) in [(80, 24), (92, 28), (140, 40)] {
        f.term_h = h;
        let out = build_frame_with(CAPS[0], &f, w, View::Torrents, 0, Overlay::Detail);
        let text: String = screen(&out).concat().replace([' ', '│'], "");
        assert!(text.contains(req), "request cut at {w}x{h}:\n{text}");
        assert!(text.contains(resp), "response cut at {w}x{h}");
    }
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
