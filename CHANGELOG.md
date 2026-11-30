# Changelog

## v1.4.0 - 2026-11-30

### Added

- Torrents are added by dropping them: onto the dashboard window (bracketed paste turns the dropped paths into an import), onto the macOS app icon or with Open With in Finder, or on the command line (`mirage file.torrent ...`, `mirage --add file.torrent` to only copy). Files are checked before they land in the folder and never overwrite an existing one
- Single instance: a second launch with torrent files hands them to the running Mirage and exits; without files it exits with an error. Two instances used to announce the same torrents under two peer ids
- Config problems (bad value, unknown key such as `torrent-dir`, unreadable file) are reported in the feed and the logs; the other keys still apply
- Test suite: render tests of every tab and card at five sizes on four kinds of terminal, end-to-end tests of the real binary against a local tracker, a keymap test, and `TorrentDeTestPourMirage` fixtures checked against hashes computed by Python's hashlib
- `PAUSED` shows in the top border while uploads are paused
- `torrent_dir` and `output_stats` accept `~/` for the home directory

### Changed

- The dashboard has four tabs instead of ten: Torrents, Speeds, Ratio and Settings (keys 1 to 4). The Torrents (`2 tor`) and Logs (`8 log`) tabs repeated the torrent list and the event feed; Client, Network and Config are merged into Settings; the Schedule tab's countdown is in the torrent list and its reason in the detail card; the Trackers tab's list is in the detail card. The command palette is gone: every command has a key
- Removing a torrent (`x`) moves its file to `removed/` in the torrent folder, so it no longer comes back (and downloads again from zero) at the next launch; moving the file back resumes it
- The renderer is split into one module per tab and card around a `Painter` that owns the box's geometry; every frame was checked byte for byte against the previous code
- Announces no longer hold any lock across network I/O: each round freezes what it declares, talks to the trackers unlocked, then applies the answers. Rows never show `(announcing...)` any more, and removing or forcing a torrent never waits on a tracker
- Rounds run in their own tasks, at most 8 at once, so a slow tracker never delays another torrent; a forced announce (`f`) and a new torrent are announced at once instead of after the scheduler's current sleep
- The folder is read every two seconds instead of watched through file system events: files moved to the Trash are stopped, half-copied files load once complete, network shares work, and an unreadable folder stops nothing
- While downloading, a torrent announces at the tracker's interval instead of every 45 seconds, and `completed` goes out as soon as the download finishes (never before the tracker's `min interval`). The download starts once a tracker accepted `started`
- Failed rounds back off (1, 2, 4... minutes, up to an hour) instead of retrying every minute, or every 5 seconds for UDP-only torrents
- UDP announces resend a lost packet once, accept only the tracker's datagrams, work with IPv6 trackers, and send the raw peer id for client profiles that keep it URL-encoded
- In non-interactive mode, an empty folder no longer exits: Mirage waits for torrents
- Default log level is `info` (was `trace`)
- Lighter: one thread drives the whole engine instead of one per core; `notify`, `once_cell`, `futures-util`, `sanitize-filename` and `chrono` (unmaintained since September 2026, replaced by a 40-line UTC clock) are gone, `plist` is macOS-only and `xdg` Unix-only
- The macOS app is an AppleScript droplet, ad hoc signed
- The README is a short guide (install, use, what trackers see, configuration), its example config checked by a test; the demo GIF is re-recorded by a self-contained `demo.tape` that runs Mirage in a throwaway home against a stand-in tracker
- New app icon: an upload arrow before a desert sunset, mirrored under the horizon in heat-haze bands. It follows the macOS icon grid (it used to fill the whole canvas and looked bigger than its neighbours in the Dock) and is rendered at every size from `assets/icon.svg` by `scripts/make_icon.sh`
- Minimum Rust version 1.89

### Security

- Dependencies updated within their semver bounds (and Rust 1.89): `cargo audit` reported 18 known vulnerabilities in the lock file, among them in `rustls` and `rustls-webpki` (the TLS of every HTTPS announce), `h2`, `url` and `tokio`; it now reports none

### Fixed

- A torrent with several trackers was credited its upload once per tracker in Mirage's own total
- A tracker answer without `interval` made Mirage announce every 5 seconds
- Removing a torrent could silently drop other torrents that were announcing at that moment
- A save of the state file skipped (and so forgot) torrents that were announcing; on Windows the state file was never written (fsync on a read-only handle); two saves could interleave
- `s` saved the config to the default location even when Mirage was started with `-c`
- The HTTP key and the UDP key diverged after a key renewal; the dashboard showed the key as `0x5d8ba306` while trackers receive `5D8BA306`
- An unknown `client` emulated an empty client named `INVALID`; Transmission is emulated instead
- Tracker passkeys leaked into the stats file (meant to be served), the logs and the feed; only the tracker's origin is kept
- Pasting text, or dropping a file, onto the dashboard fired its letters as commands (`q` quit, `x` removed)
- HTTP responses are capped at 256 KiB, and `.torrent` files at 64 MiB, so a hostile server or a wrong file cannot exhaust memory
- Torrent names with quotes or backslashes produced invalid JSON in the stats file and exports
- The command palette and the ratio tab drew more rows than the window has, pushing the frame off screen; the ratio graph lost its last column; long names pushed the detail card's border out; the Torrents tab ran names into the state column; symbols such as `✓ ★ ❯ ⏎` were measured two cells wide, misaligning borders
- A deflate-compressed tracker answer could not be read (the emulated client advertises deflate)
- The detail card's wire view lost a few characters of the request at each line break, and misaligned its continuation lines; the rule after a colored title turned white

## v1.3.4 - 2026-05-31

### Fixed

- The torrent directory is now resolved to an absolute path, so Mirage reads the same folder whether launched from a terminal or the macOS app. A relative `torrent_dir` in the config is anchored to the config file's directory instead of the process working directory, which previously made the app find no torrents when opened from Applications

### Changed

- The default `torrent_dir` is now `~/Downloads/Mirage` (absolute and visible) instead of a `torrents/` folder relative to the launch directory. The macOS launcher no longer needs to guess a working directory

## v1.3.3 - 2026-05-31

### Fixed

- The info_hash is now the SHA-1 of the original info-dictionary bytes instead of a re-encode. A non-canonical (but valid) .torrent previously got the wrong hash, so the tracker rejected every announce and the torrent never earned ratio. Duplicate keys and trailing data after the metainfo dictionary are now rejected
- Control characters in torrent names (CR, LF, ESC) are stripped at parse time, so a hostile .torrent name can no longer corrupt or clear the terminal
- Multi-file torrents whose lengths overflow the total are rejected instead of wrapping to a wrong size
- The JSON stats file is written atomically (temp plus rename), so a reader or a crash never sees a truncated file
- Upload byte accumulation uses saturating_add, matching the rest of the accounting

## v1.3.2 - 2026-05-31

### Fixed

- With no torrents found, the dashboard now opens with the onboarding hint instead of exiting instantly with no visible message (the "No torrent, exiting" log was silent in TUI mode); in non-interactive mode it prints where it looked and exits
- The default `torrent_dir` is `torrents/` (relative to the launch directory), so a fresh checkout runs without setting `TORRENT_DIR` or a config path

## v1.3.1 - 2026-05-31

### Fixed

- The help overlay (`?`) is laid out in two columns so the full keymap fits the macOS app window (92x28) instead of clipping the tabs and session bindings; it falls back to one column on a narrow terminal

## v1.3.0 - 2026-05-31

### Added

- Trackers tab (`3 trk`): press `g` to toggle a by-tracker rollup (one row per host with torrent count, summed upload, speed, seeders/leechers, and errors, sorted by upload)
- Plausibility linter overlay (`!`): flags settings a private tracker might find implausible (upload far past the torrent size, near-line-speed upload to an almost empty swarm)
- Ratio tab (`0 rto`): ETA to the next ratio milestone, projected from the average credited rate
- Swarm-proportional upload cap: optional `per_leecher_kib_s` config key scales each torrent's fake speed with its leecher count, so Mirage never declares near-line-speed to an almost empty swarm. Off by default
- Discreet milestone notifications: optional `notify_milestones` config key emits a terminal OSC 9 escape and a best-effort `osascript`/`notify-send` notification on each ratio milestone. Off by default, no terminal bell
- Detail card wire sub-tab (`w`): the last announce exchange (request, status, response body) for the selected torrent

## v1.2.1 - 2026-05-31

### Changed

- Windows: detect a UTF-8 console (output code page 65001, also forced at startup) and truecolor on Windows Terminal / VS Code, so modern Windows terminals get Unicode box-drawing and 24-bit color instead of the ASCII / 256-color fallback
- Windows: the dashboard now reflows on window resize (no SIGWINCH on Windows; the key thread wakes a repaint on the resize event)

### Notes

- The Windows binary is built in CI but has not been verified at runtime on a real Windows machine; see the README install note

## v1.2.0 - 2026-05-30

### Added

- `j`/`k` and `h`/`l` as vim-style aliases for row selection and tab navigation, alongside the arrow keys
- Context-sensitive footer: each tab shows the keys actionable on it, degrading to `? q` on narrow terminals
- First-run onboarding on the Dashboard: with no torrents, a hint points to the watch directory and the `?`/`:` overlays

### Changed

- Removing torrents (`x`, or the palette remove command) now asks for `y`/`Esc` confirmation before stopping announces and dropping seeding state
- Keypresses wake the render loop immediately, so action feedback no longer waits up to one redraw tick
- macOS app window opens at 92x28 (was 110x34)

### Fixed

- Selecting a torrent row no longer shifts its content one column to the right (the selected-row gutter was 3 cells wide instead of 2)
- Ratio graph (tab 0) now draws the cumulative-upload curve as a filled staircase rising from 0 to the session total, with sub-cell ramp glyphs and start/end time labels; it previously rendered as an unreadable solid block
- Uploaded totals now climb live between announces (Dashboard, footer, Speeds, ratio graph, detail card) instead of staying flat until the next announce; the value declared to trackers is unchanged

## v1.1.0 - 2026-05-30

### Added

- 10th tab `[0]rto`: cumulative upload graph for the session (ASCII block raster, auto-scales)
- Schedule ledger (`[6]sch`): torrents sorted by time-to-next-announce with countdown bar and cadence reason (interval / warm-up / re-check / dl-tick)
- Per-row speed meter bar on seeding rows: color-coded green/amber/dim by share of session peak upload
- Command palette (`:` key): fuzzy search over all 19 actions with arrow navigation and Enter to execute
- Detail card overlay (`Enter` on a torrent): name, upload, peers, next announce, progress, tracker URLs
- Multi-select: `Space` toggles mark, `a` marks all visible, `A` clears; `f`/`x` act on the whole marked set
- Ratio cap (`g` key, `Cmd::SetRatioTarget`): per-torrent uploaded-bytes ceiling; auto-stops upload when reached; persisted in state.json
- Snapshot export (`e` key): writes a timestamped JSON file and copies the path to the clipboard via OSC-52
- Ratio milestone flash: footer highlights when the session ratio crosses 1.0x / 1.5x / 2.0x / 3.0x / 5.0x / 10.0x
- Help overlay updated with all new key bindings

### Changed

- state.json bumped to version 2 (adds `upload_target` field; v1 files load without changes)
- `can_upload()` also checks the per-torrent upload target
- Schedule tab rewritten as a live next-announce ledger

## v1.0.0 - 2026-05-30

### Added

- Live full-screen TUI dashboard with 9 tabs (dash, torrents, trackers, speeds, client, schedule, network, logs, config)
- HTTP (BEP-3) and UDP (BEP-15) tracker announce support
- Simulated leech-to-seed download phase with persistence across restarts
- Time-varying upload speed curve (sum of sines) with exact closed-form integral
- Global upload multiplier (0.25x to 8x) adjustable from the dashboard
- Automatic Transmission version detection and faithful wire-level emulation
- Filesystem watcher for hot add/remove of .torrent files
- JSON stats output file for external monitoring
- macOS app bundle (Mirage.app) via scripts/make_app.sh
- Pre-built binaries for Linux x86_64, macOS ARM, macOS Intel via GitHub Releases
