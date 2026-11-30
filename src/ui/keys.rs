//! The key reader: a detached OS thread, because `crossterm::event::read()`
//! blocks and would hold a runtime thread forever. It turns keys and pastes
//! into tab changes, overlay toggles and engine commands. `q` and Ctrl+C
//! (a key in raw mode, not SIGINT) ask for the same clean shutdown as a signal.

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::control::{self, Cmd};
use crate::ui::overlay;
use crate::ui::view::{self, View};

/// Settings rows of the Speeds tab: min and max upload, multiplier, min and
/// max download, numwant.
pub const SPEED_ROWS: usize = 6;

/// Spawn the reader. It lives until a quit key, or until `running` turns
/// false (shutdown came from a signal); `poll` rechecks that 10 times a second.
pub fn spawn(running: Arc<AtomicBool>, quit: tokio::sync::mpsc::UnboundedSender<()>) {
    let _ = std::thread::Builder::new()
        .name("mirage-keys".into())
        .spawn(move || {
            while running.load(Ordering::Relaxed) {
                match event::poll(Duration::from_millis(100)) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(_) => break, // stdin closed / terminal gone
                }
                match event::read() {
                    // Windows reports key releases too; one press acts once.
                    Ok(Event::Key(key)) if key.kind != KeyEventKind::Release => {
                        if handle_key(key.code, key.modifiers) == Flow::Quit {
                            let _ = quit.send(());
                            break;
                        }
                    }
                    Ok(Event::Paste(text)) => on_paste(&text),
                    // This thread owns the only `read()`, so it sees resizes
                    // (Windows has no SIGWINCH): fall through to a repaint.
                    Ok(Event::Resize(..)) => {}
                    _ => continue,
                }
                crate::ui::request_redraw();
            }
        });
}

#[derive(Debug, PartialEq, Eq)]
enum Flow {
    Continue,
    Quit,
}

fn handle_key(code: KeyCode, modifiers: KeyModifiers) -> Flow {
    if code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL) {
        return Flow::Quit;
    }
    // An open confirmation owns every key until it is answered, so nothing
    // fires underneath it.
    if overlay::confirm_remove_open() {
        match code {
            KeyCode::Char('y' | 'Y') | KeyCode::Enter => {
                for hash in overlay::confirm_targets() {
                    control::send(Cmd::Remove(hash));
                }
                view::clear_marks();
                overlay::close_confirm_remove();
            }
            KeyCode::Esc | KeyCode::Char('n' | 'N') => overlay::close_confirm_remove(),
            _ => {}
        }
        return Flow::Continue;
    }

    let active = view::active_view();
    match (code, active) {
        (KeyCode::Char('q'), _) => return Flow::Quit,
        (KeyCode::Char(digit @ '1'..='4'), _) => view::set_view(digit as usize - '1' as usize),
        (KeyCode::Right | KeyCode::Char('l'), _) => view::cycle_view(1),
        (KeyCode::Left | KeyCode::Char('h'), _) => view::cycle_view(-1),

        // Up/Down (and j/k) walk the list; elsewhere arrows walk the upload
        // multiplier, as they always did.
        (KeyCode::Up | KeyCode::Char('k'), View::Torrents) => view::bump_sel(-1, view::row_count()),
        (KeyCode::Down | KeyCode::Char('j'), View::Torrents) => {
            view::bump_sel(1, view::row_count())
        }
        (KeyCode::Up | KeyCode::Char('k'), View::Speeds) => view::bump_sel(-1, SPEED_ROWS),
        (KeyCode::Down | KeyCode::Char('j'), View::Speeds) => view::bump_sel(1, SPEED_ROWS),
        (KeyCode::Up, _) => {
            crate::torrent::bump_multiplier(1);
        }
        (KeyCode::Down, _) => {
            crate::torrent::bump_multiplier(-1);
        }
        (KeyCode::Char('+' | '='), _) => speed_edit(active, 1),
        (KeyCode::Char('-' | '_'), _) => speed_edit(active, -1),

        // The torrent list.
        (KeyCode::Enter, View::Torrents) => {
            if let Some(hash) = view::selected_hash() {
                overlay::open_detail(hash);
            }
        }
        (KeyCode::Char(' '), View::Torrents) => {
            if let Some(hash) = view::selected_hash() {
                view::toggle_mark(hash);
            }
        }
        (KeyCode::Char('a'), View::Torrents) => view::mark_all(),
        (KeyCode::Char('A'), View::Torrents) => view::clear_marks(),
        (KeyCode::Char('f'), View::Torrents) => {
            for hash in view::marked_or_selected() {
                control::send(Cmd::ForceAnnounce(hash));
            }
        }
        // Removing is destructive: `x` only asks, `y` confirms (above).
        (KeyCode::Char('x'), View::Torrents) => {
            overlay::open_confirm_remove(view::marked_or_selected());
        }

        // Settings.
        (KeyCode::Char('k'), View::Settings) => control::send(Cmd::ReinitClient),
        (KeyCode::Char('s'), View::Settings) => control::send(Cmd::SaveConfig),

        // Everywhere.
        (KeyCode::Char('i'), _) if overlay::detail_open() => overlay::show_wire(false),
        (KeyCode::Char('w'), _) if overlay::detail_open() => overlay::show_wire(true),
        (KeyCode::Char('e'), _) => control::send(Cmd::ExportSnapshot),
        (KeyCode::Char('p'), _) => {
            control::toggle_paused();
        }
        (KeyCode::Char('r'), _) => control::set_paused(false),
        (KeyCode::Char('?'), _) => overlay::toggle_help(),
        (KeyCode::Char('!'), _) => overlay::toggle_plausibility(),
        // Esc closes the open card, or goes back to the torrent list.
        (KeyCode::Esc, _) => {
            if overlay::help_open() {
                overlay::toggle_help();
            } else if overlay::plausibility_open() {
                overlay::toggle_plausibility();
            } else if overlay::detail_open() {
                overlay::close_detail();
            } else {
                view::set_view(0);
            }
        }
        _ => {}
    }
    Flow::Continue
}

/// A paste is a drop of files on the window (see `paste`). Never a stream of
/// command keys.
fn on_paste(text: &str) {
    let paths = crate::ui::paste::torrent_paths(text);
    if paths.is_empty() {
        crate::ui::emit(
            crate::ui::EventKind::Error,
            "-",
            "nothing to add: drop .torrent files on this window",
        );
    } else {
        control::send(Cmd::Import(paths));
    }
}

/// `+`/`-` on the Speeds tab: double or halve the selected setting (rates,
/// numwant), or step the multiplier, within sane bounds. Elsewhere, step the
/// multiplier.
fn speed_edit(active: View, dir: i32) {
    if active != View::Speeds {
        crate::torrent::bump_multiplier(if dir > 0 { 1 } else { -1 });
        return;
    }
    let mut cfg = (**crate::CONFIG.load()).clone();
    let step = |v: u32| -> u32 {
        if dir > 0 {
            v.saturating_mul(2).min(268_435_456)
        } else {
            (v / 2).max(4096)
        }
    };
    match view::sel() {
        0 => cfg.min_upload_rate = step(cfg.min_upload_rate).min(cfg.max_upload_rate),
        1 => cfg.max_upload_rate = step(cfg.max_upload_rate).max(cfg.min_upload_rate),
        2 => {
            crate::torrent::bump_multiplier(if dir > 0 { 1 } else { -1 });
            return;
        }
        3 => cfg.min_download_rate = step(cfg.min_download_rate).min(cfg.max_download_rate),
        4 => cfg.max_download_rate = step(cfg.max_download_rate).max(cfg.min_download_rate),
        5 => {
            let n = i32::from(cfg.numwant.unwrap_or(80)) + dir * 10;
            cfg.numwant = Some(n.clamp(1, 200) as u16);
        }
        _ => return,
    }
    crate::CONFIG.store(std::sync::Arc::new(cfg));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test for the whole keymap: the view state is process-global.
    #[test]
    fn keymap() {
        let press = |code| handle_key(code, KeyModifiers::NONE);
        assert_eq!(press(KeyCode::Char('3')), Flow::Continue);
        assert_eq!(view::active_view(), View::Ratio);
        press(KeyCode::Right);
        assert_eq!(view::active_view(), View::Settings);
        press(KeyCode::Right);
        assert_eq!(view::active_view(), View::Torrents, "tabs wrap around");
        press(KeyCode::Char('h'));
        assert_eq!(view::active_view(), View::Settings);
        press(KeyCode::Esc);
        assert_eq!(view::active_view(), View::Torrents);

        // Speeds: arrows pick a setting, never past the last one.
        press(KeyCode::Char('2'));
        for _ in 0..10 {
            press(KeyCode::Down);
        }
        assert_eq!(view::sel(), SPEED_ROWS - 1);

        // Help opens and Esc closes it without leaving the tab.
        press(KeyCode::Char('?'));
        assert!(overlay::help_open());
        press(KeyCode::Esc);
        assert!(!overlay::help_open());
        assert_eq!(view::active_view(), View::Speeds);

        assert_eq!(press(KeyCode::Char('q')), Flow::Quit);
        assert_eq!(
            handle_key(KeyCode::Char('c'), KeyModifiers::CONTROL),
            Flow::Quit
        );
        view::set_view(0);
    }
}
