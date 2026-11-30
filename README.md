# Mirage

[![Build](https://img.shields.io/github/actions/workflow/status/mangetoncompost/mirage/ci.yml?branch=master)](https://github.com/mangetoncompost/mirage/actions)
[![Release](https://img.shields.io/github/v/release/mangetoncompost/mirage)](https://github.com/mangetoncompost/mirage/releases/latest)
[![Crates.io](https://img.shields.io/crates/v/mirage-tui)](https://crates.io/crates/mirage-tui)
[![License](https://img.shields.io/github/license/mangetoncompost/mirage)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.89%2B-orange?logo=rust)](https://www.rust-lang.org)
[![Platform](https://img.shields.io/badge/platform-linux%20%7C%20macos%20%7C%20windows-lightgrey)](https://github.com/mangetoncompost/mirage/releases/latest)

![Mirage dashboard demo](assets/demo.gif)

Report fake BitTorrent upload to trackers, without connecting to any peer or
transferring any data.

Mirage is a command-line tool that announces fake BitTorrent upload to trackers
in order to increase a user's ratio on private or public trackers. It reads real
.torrent files, emulates a legitimate BitTorrent client at the wire level
(peer_id, key, User-Agent, announce parameters), models a full leech-then-seed
lifecycle, and sends periodic HTTP and UDP tracker announces declaring a
time-varying upload curve whose declared integral exactly matches the area under
the curve displayed in the live dashboard.

It does not connect to peers, does not transfer data, and does not modify any
torrent file. The only network traffic it generates is tracker announces.

## Features

- Emulates a real client at the wire level (peer_id, key, User-Agent, announce
  parameters), auto-detecting the locally installed Transmission version
- Models a full leech-then-seed lifecycle, so upload is never declared on a file
  that was never downloaded
- Time-varying upload curve with per-torrent harmonics and jitter to defeat
  pattern fingerprinting; declared upload always matches what the dashboard shows
- Optional swarm-proportional cap, so Mirage never declares near-line-speed to an
  almost empty swarm
- HTTP (BEP-3) and UDP (BEP-15) trackers, every URL in the announce-list
- Adding torrents is a drop: onto the dashboard window, onto the macOS app, into
  the torrent folder, or on the command line (`mirage *.torrent`), even while
  Mirage runs
- Live 10-tab dashboard with a plausibility linter, command palette, and ratio
  graph
- Atomic state persistence: download progress survives restarts
- Robust by construction: no lock is ever held across network I/O, failing
  trackers back off, one Mirage at a time, tested end to end
- Light: one thread drives everything, a single static binary, no runtime
  dependencies, no peer connections

## Disclaimer

Mirage is provided for educational and research purposes. Reporting upload you
did not perform violates the terms of service of effectively every public and
private tracker, and can result in a ban or other consequences on the trackers
you use it against. You are solely responsible for how you use this tool and for
complying with the rules of any tracker and with applicable law. The authors
accept no liability. Use at your own risk.

## Quickstart

```
cargo install mirage-tui          # or grab a binary from the releases page
mirage ~/Downloads/*.torrent      # copies them into the torrent folder, then starts
```

Mirage announces every `.torrent` in its torrent folder, `~/Downloads/Mirage`
by default (an absolute path, so it is the same folder however you launch
Mirage: terminal, Launchpad, or the macOS app). It picks a client to emulate
(`auto` detects your local Transmission) and opens the live dashboard. No
config file is required; see [Configuration](#configuration) to set a
different `torrent_dir`.

To add torrents later, any of these works, with Mirage running or not:

- drop `.torrent` files onto the dashboard window (the terminal pastes their
  paths, Mirage copies them into the folder);
- drop them onto the Mirage app icon, or open them with Mirage from Finder;
- copy them into the torrent folder;
- run `mirage file.torrent` again: the running Mirage picks them up.

## How it works

### Client emulation

Mirage uses the `fake-torrent-client` crate to impersonate a real torrent
client. The `client` config key selects which client to emulate. With the
default value `"auto"`, Mirage reads the locally installed Transmission's
`Info.plist` to extract the exact version string, then builds a peer_id and
User-Agent that match that version character for character. If Transmission is
not found at `/Applications/Transmission.app`, it falls back to a built-in
Transmission 4.0.6 profile.

Any client profile supported by `fake-torrent-client` can be specified by name
(for example `"Qbittorrent_4_4_2"`). The key (the `key=` parameter in the HTTP
announce query) is refreshed periodically by a background task for clients whose
profile specifies a refresh interval.

### Download phase simulation

Declaring upload on a file that was never downloaded is the most common ratio
cheating tell. Mirage prevents this by modeling a realistic leech phase. Each
torrent starts in a `Downloading` state. Once a tracker has accepted the
`started` announce (before that, a real client has no peers to download
from), a simulated download rate drawn from
`[min_download_rate, max_download_rate]` advances it. Regular announces, at the
tracker's interval, declare `downloaded` and `left` values that grow toward
`length`. When the simulated download completes, a `completed` event is sent
right away (or as soon as the tracker's `min interval` allows) and the torrent
seeds, after which upload can be declared.

Download progress is saved at least every minute (see State persistence
below), so a restart resumes from the last saved position rather than
re-downloading from scratch, which would itself be detectable.

### Upload speed curve

Upload speed is modelled as a sum of four sinusoidal components:

- A slow mean-drift oscillation (period ~1200 s)
- Three texture oscillations (periods ~90 s, ~23 s, ~7 s)

Each component's phase and period are seeded by a per-torrent random value so
no two torrents share a harmonic spectrum. The period is also jittered by up to
+/-6% to defeat FFT-based fingerprinting.

The declared upload bytes sent to trackers are computed as the closed-form
integral of this curve over the window `[last_announce, now]`. The dashboard
displays the instantaneous value of the same curve. Because both the declared
integral and the displayed value derive from the same analytic function, the
total uploaded displayed in the dashboard always matches what was declared to
the trackers.

A global upload multiplier (stepped through `[0.25, 0.5, 1.0, 2.0, 4.0, 8.0]`
with the Up/Down arrow keys) scales the entire curve without breaking the
declared-equals-displayed invariant, because the same scalar is applied to both
the instantaneous value and the integral.

Upload is declared to zero (and `can_upload()` returns false) if:

- The torrent is still in the download phase
- The global pause flag is set
- The swarm reports no leechers (no one to upload to)

### Tracker announces

Mirage supports both HTTP (BEP-3) and UDP (BEP-15) trackers. All URLs from a
torrent's announce-list are contacted. One announce round declares the same
upload window to every tracker of the torrent, computed once from the speed
curve integral, and credits it once when at least one tracker accepts it.

A round freezes what it declares under the torrent's lock, talks to the
trackers with no lock held, then applies the answers under the lock. The
dashboard, the state file and the stats file therefore never wait on the
network, and two rounds of the same torrent never overlap, so no window is
ever declared twice.

The scheduler is a single loop that walks the torrents, advances their
simulated downloads, starts each round that is due in its own task (so a slow
tracker never delays another torrent, with at most 8 rounds talking to
trackers at once), saves the state, and sleeps until the next thing to do. A
new torrent or a forced announce wakes it at once.

- Every torrent announces `started` first, retried until a tracker accepts it.
- A tracker's `interval` sets the cadence (30 minutes when it sends none) and
  its `min interval` is never undercut. Counts and intervals from several
  trackers are merged: the most leechers seen, the longest interval.
- A failed round is retried after 1 minute, then 2, 4, 8... up to an hour,
  instead of hammering a dead tracker.
- UDP announces resend a lost packet once (BEP-15) and ignore datagrams that
  are not the tracker's answer.

On clean exit (Ctrl+C, `q` key, SIGTERM, or closing the macOS Terminal window),
`stopped` is announced for every torrent at once, within 8 seconds, then the
download state is saved and the process exits.


## Installation

### Install from crates.io

If you have a Rust toolchain, install the latest release with Cargo:

```
cargo install mirage-tui
```

The crate is published as `mirage-tui` (the name `mirage` was already taken on
crates.io). The installed binary is still `mirage`, so run it with:

```
mirage
```

### Download a pre-built binary

Pre-compiled binaries for Linux, macOS, and Windows are available on the
[releases page](https://github.com/mangetoncompost/mirage/releases/latest).

| File | Platform |
|------|----------|
| `mirage-linux-x86_64` | Linux x86_64 (static, no dependencies) |
| `mirage-macos-aarch64` | macOS Apple Silicon |
| `mirage-macos-x86_64` | macOS Intel |
| `mirage-windows-x86_64.exe` | Windows x86_64 |
| `Mirage.app.zip` | macOS app bundle (double-click to launch) |

> Windows note: the Windows binary builds in CI and the code is written to be
> cross-platform (UTF-8 console code page, truecolor detection for Windows
> Terminal and VS Code, window-resize handling). It has not been verified at
> runtime on a real Windows machine. Development and testing happen on macOS and
> Linux. Run a UTF-8 capable terminal (Windows Terminal or the VS Code terminal)
> for the intended box-drawing and colors. Reports of Windows issues are welcome.

On Linux and macOS, make the binary executable after downloading:

```
chmod +x mirage-linux-x86_64
./mirage-linux-x86_64
```

On macOS, unzip `Mirage.app.zip` and move `Mirage.app` to `/Applications`. It
opens the live dashboard in a Terminal.app window sized to 92x28 columns.
Drop `.torrent` files onto its icon (or choose Open With > Mirage in Finder) to
add them; Mirage is offered for torrents without becoming their default app.

### Build from source

Requires Rust stable (edition 2024):

```
cargo build --release
```

The release binary is `target/release/mirage`.

To build the macOS app bundle:

```
cargo build --release && scripts/make_app.sh
# or, to install directly to /Applications:
scripts/make_app.sh --install
```


## Configuration

On first run, Mirage looks for a config file at the XDG config path:

```
~/.config/Mirage/config.toml
```

(`%APPDATA%\Mirage\config.toml` on Windows.) If the file does not exist,
Mirage uses defaults. All fields are optional; any omitted field uses its
default value. A value of the wrong type, or a key Mirage does not know (a typo
such as `torrent-dir`), is reported in the dashboard's feed and in the logs,
and the other keys still apply.

```toml
# Client to emulate.
# "auto" detects the locally installed Transmission and emulates its exact version.
# Any ClientVersion name from the fake-torrent-client crate is also valid, e.g.:
#   "Qbittorrent_4_4_2", "Transmission_3_00", "Deluge_2_1_1"
client = "auto"

# Listening port declared in announces (not actually bound).
# Default: random in 49152-65534.
port = 51413

# Upload speed band (bytes/s). The speed curve oscillates within this range.
min_upload_rate = 8192       # 8 KiB/s
max_upload_rate = 2097152    # 2 MiB/s

# Simulated download speed band (bytes/s). Used during the leech phase.
min_download_rate = 8192
max_download_rate = 16777216  # 16 MiB/s

# Number of peers requested from trackers.
# Default: client profile default (80 for Transmission).
numwant = 80

# Directory to watch for .torrent files.
# Defaults to ~/Downloads/Mirage. A relative value here is resolved against this
# config file's directory, not the launch directory, so the path is stable no
# matter how Mirage is started. Override with the TORRENT_DIR environment
# variable or this key.
torrent_dir = "/path/to/torrents"

# Write a PID file to the XDG runtime directory (mirage.pid).
use_pid_file = false

# Path to a JSON stats file written after each scheduler tick.
# Optional; no file is written if absent.
output_stats = "/tmp/mirage.json"

# Discreet desktop notification on each ratio milestone (1.0, 1.5, 2.0, 3.0,
# 5.0, 10.0). Off by default. When on, Mirage emits a terminal OSC 9 escape
# (shown natively by terminals that support it) and a best-effort osascript
# (macOS) / notify-send (Linux) notification. No terminal bell is ever used.
notify_milestones = false

# Swarm-proportional upload cap (KiB/s of fake upload budget per leecher).
# Optional; absent means the speed curve ignores swarm size (original behaviour).
# When set, each torrent's fake speed scales with its leecher count toward
# max_upload_rate, so Mirage never declares near-line-speed to an almost empty
# swarm (a common ratio-faking tell). Example: 64 = 64 KiB/s per leecher.
per_leecher_kib_s = 64
```

A specific config file can be passed at launch:

```
mirage -c /path/to/config.toml
mirage --config /path/to/config.toml
```

The `s` key in the dashboard's Config tab saves the current in-memory config
(including live Speeds edits) back to the config file in use: the one given
with `-c`, else the default location.

### Command line

```
mirage [OPTIONS] [FILE.torrent ...]

  FILE.torrent ...    Copy these torrents into the torrent folder first. If
                      Mirage is already running, it picks them up.
  -c, --config PATH   Use this config file
      --add           Copy the torrents into the folder, then exit
  -h, --help          Show this help
  -V, --version       Show the version
```

Only one Mirage runs at a time: two would announce the same torrents under two
peer ids and overwrite each other's state. A second launch with torrent files
hands them to the running one and exits; without files, it exits with an
error.

### Environment variables

`MIRAGE_NO_UI` disables the live dashboard even on an interactive terminal and
falls back to classic log output. Any value triggers it:

```
MIRAGE_NO_UI=1 mirage
```

`RUST_LOG` controls the log level in non-TUI mode. Valid values are `error`,
`warn`, `info`, `debug`, `trace`. Default is `info`. Logs never contain a
tracker's full URL (private trackers put the passkey in it), only its origin.

```
RUST_LOG=info mirage
```

In TUI mode the `tracing` subscriber is not initialised, so `RUST_LOG` has no
effect and log output does not corrupt the alternate screen.


## Torrent management

The torrent folder (`torrent_dir`, default `~/Downloads/Mirage`) is the source
of truth: every `.torrent` in it is announced, and a torrent whose file leaves
it (deleted, moved, sent to the Trash) is announced stopped and unloaded.
Torrents with no supported tracker URL are reported and skipped.

Mirage reads the folder every two seconds rather than relying on file system
events. A directory listing every two seconds costs nothing, and it cannot miss
what event APIs miss or coalesce: a file moved to the Trash (a rename, not a
deletion), a copy still being written when its creation is reported, a network
share, an editor's save-by-rename. A file that does not parse is retried once
it changes, so a half-copied file loads as soon as the copy completes, and a
broken one is reported once. An unreadable folder (an unmounted share) stops
nothing.

When the folder is empty, Mirage keeps running and waits for torrents; the
dashboard shows where to drop them.

Files dropped onto the dashboard, onto the macOS app or named on the command
line are checked (a file that is not a torrent is refused), then copied into
the folder under a temporary name and renamed, so the scan never sees half a
file. An existing file is never overwritten: a different torrent with the same
file name gets a numbered copy (`name (2).torrent`).

Duplicate torrents (same info-hash) are loaded once and a note appears in the
dashboard feed; if the file that loaded it goes, the duplicate takes over.


## Live dashboard

When stdout is an interactive terminal and `MIRAGE_NO_UI` is not set, Mirage
enters the alternate screen and displays a full-screen dashboard redrawn
approximately 2.5 times per second. The dashboard is composed of ten tabs
navigated by number keys 1-9 and 0 (the ratio graph), the Left/Right arrow
keys, or `h`/`l`.

The dashboard captures key input in raw mode with bracketed paste on: a paste
arrives whole instead of as a stream of keys that would fire commands. A
terminal turns files dropped on its window into a pasted list of paths, so
dropping `.torrent` files onto the dashboard adds them.

SIGWINCH (window resize) triggers an immediate repaint. SIGCONT (resume after
Ctrl+Z suspend) re-enters the alternate screen and raw mode that the shell may
have dropped.

### Tabs

**1 dash** - The main overview. Shows the emulated client identity (name,
peer_id, key), a table of all loaded torrents, and a scrolling feed of recent
events (connects, announces, upload ticks, watcher events, errors).

The torrent table columns are: torrent name, seeders (S), leechers (L), current
upload speed, total uploaded, and a countdown to the next announce paired with a
progress bar. During the download phase, the progress bar shows download
completion percentage instead of the announce countdown, and the speed column
shows `DL NN%`.

**2 tor** - Full torrent list with state (downloading/seeding/error), seeder and
leecher counts, and total uploaded per torrent.

**3 trk** - Per-torrent tracker host with current seeder and leecher counts.
Press `g` to toggle a by-tracker rollup: one row per host with the torrent
count, summed upload, summed speed, summed seeders/leechers, and error count,
sorted by upload. Press `g` again to return to the per-torrent view.

**4 spd** - Upload and download speed band editor, multiplier, and numwant. Use
Up/Down to move between the six settings rows and +/- to double or halve values.
numwant steps by 10.

**5 cli** - Client identity: name, peer_id, User-Agent, and key. Shows the
`GET /announce?...` query exactly as sent (torrent-specific values shown as
`…`). The `k` key regenerates the client (new key, new peer_id).

**6 sch** - Seed mode and global pause state.

**7 net** - Network settings: port, numwant, torrent directory, PID file status.

**8 log** - The in-process event ring (same events as the dashboard feed, kept
for up to 50 entries).

**9 cfg** - Mirror of the active `config.toml` values. The `s` key saves the
current config to disk.

**0 rto** - Cumulative upload graph over the session, a summary line (uptime,
total uploaded, peak speed), and an ETA to the next ratio milestone projected
from the average credited rate (hidden until there is enough history).

The per-torrent detail card (Enter on a list row) has two sub-tabs: `i` info
(name, totals, trackers, state) and `w` wire (the last announce exchange: the
request URL or summary, the response status, and the response body).

Press `!` from any tab to open the plausibility linter: a read-only card that
flags settings a private tracker might find implausible (upload far past the
torrent size, near-line-speed upload to an almost empty swarm). Press `!` or
`Esc` to close.

### Keys

Navigation:

| Key | Action |
|-----|--------|
| 1-9, 0 | Jump to tab (0 = ratio graph) |
| Left, Right or h, l | Previous / next tab |
| Up, Down or k, j | Select row on list and Speeds tabs |
| Up, Down | Walk the upload multiplier on non-list tabs |
| Enter | Open the detail card for the selected torrent |
| Esc | Back to Dashboard, or close the open overlay |
| ? | Toggle the help overlay |
| ! | Toggle the plausibility linter overlay |
| : | Open the command palette (fuzzy-search all actions) |

Actions:

| Key | Action |
|-----|--------|
| f | Force-announce the selected torrent (resets its countdown) |
| x | Remove the selected/marked torrent(s); asks `y`/`Esc` to confirm (announces Stopped) |
| p | Toggle global pause (all upload stops) |
| r | Resume (clear global pause) |
| Space | Toggle the multi-select mark on the selected row |
| a / A | Mark all visible rows / clear all marks |
| e | Export the session snapshot to JSON (and the clipboard) |
| g | On Trackers tab: toggle per-torrent / by-tracker view |
| i / w | In the detail card: info / wire sub-tab |
| + or = | On Speeds tab: double the selected rate; elsewhere: increase multiplier |
| - or _ | On Speeds tab: halve the selected rate; elsewhere: decrease multiplier |
| k | On Client tab: re-init the emulated client (new key) |
| s | On Config tab: save config.toml |
| q or Ctrl+C | Quit (announces Stopped for all torrents, saves state) |

Force-announce (`f`) works on both seeding and downloading torrents. It resets
`last_announce` far enough back that the scheduler's download-tick gate fires on
the next wake.

Rows stay complete and selectable while their torrent announces: the
dashboard never waits on the network.


## State persistence

Download phase state (info-hash, length, downloaded bytes, seeding flag) is
written to:

```
~/.local/state/Mirage/state.json
```

or, if the XDG state directory is not available:

```
<torrent_dir>/.mirage_state.json
```

The write is atomic: a temp file is written and flushed to disk, then renamed
over the target, and it only happens when something changed. Mirage reads this
file at startup and applies matching entries to loaded torrents, so a torrent
that was 40% downloaded at last run continues from 40% rather than restarting.

The file keeps every torrent seen, so a torrent whose file is removed and later
put back resumes too. Removing a torrent from the dashboard (`x`) forgets it. A
corrupt state file is set aside as `state.json.corrupt` (reported in the feed)
and downloads restart from zero.

The single-instance lock (`mirage.lock`) lives in the same directory. The
operating system releases it when Mirage exits, however it exits.


## JSON stats output

If `output_stats` is configured, Mirage rewrites a JSON file whenever the
session changes (in practice after each announce). The file contains a
snapshot of all active torrents. Tracker URLs are cut to their origin: private
trackers put the passkey in the URL, and this file is meant to be served.

```json
{
  "started": "2024-01-15T10:30:00Z",
  "client": "transmission-4.0.6",
  "torrents": [
    {
      "name": "ubuntu-20.04.iso",
      "length": 3145728000,
      "private": false,
      "uploaded": 10737418240,
      "seeders": 42,
      "leechers": 7,
      "next_upload_speed": 1048576,
      "downloaded": 3145728000,
      "left": 0,
      "state": "seeding",
      "urls": ["https://tracker.example.com"]
    }
  ],
  "total_uploaded": 10737418240
}
```

The file is written atomically (temp + rename). A write failure is reported
once in the dashboard feed.


## Building from source

```
cargo build           # debug build
cargo build --release # release build, required for scripts/make_app.sh
cargo test            # run the test suite
```

The test suite has three layers:

- Unit tests in each module: bencode and torrent parsing (including every
  truncation of a real file), the speed curve against a numeric integral,
  announce rounds (one credit per round, backoff, merged counts), HTTP response
  shapes, UDP packets and a BEP-15 exchange with packet loss against a local
  tracker, the folder scan (half-copied files, duplicates, the Trash),
  imports, config parsing, state persistence, the command line and dropped
  paths.
- Render tests: every tab under every overlay, at five window sizes and on
  four kinds of terminal (colour or not, UTF-8 or ASCII), must fill the window
  exactly, so no layout can push the frame off screen.
  `MIRAGE_DUMP_DIR=/tmp/views cargo test dump_views -- --ignored` writes them
  all as text, to review a layout by eye.
- End-to-end tests (`tests/e2e.rs`): the real binary, in a throwaway home,
  against a tracker on loopback: `started` then `stopped` with a stable key and
  peer id, no passkey in the logs or the stats file, a second launch handing its
  torrents over, the folder watched both ways.

The test torrents in `tests/fixtures/` are named `TorrentDeTestPourMirage`;
their info hashes were computed with Python's `hashlib`, independently of
Mirage's parser.


## Project structure

```
src/
  main.rs              Entry point: startup, shutdown, logs
  cli.rs               Command line parsing
  config.rs            Config file (table-driven, every problem reported), emulated client
  registry.rs          The loaded torrents: short state locks, one announce round at a time
  torrent.rs           Torrent model and parser, speed curve, download phase
  bencode.rs           Bencode decoder
  directory.rs         The torrent folder: two-second scan, imports
  state.rs             Download phase persistence, single-instance lock
  engine.rs            Dashboard commands (import, remove, force, save, export)
  control.rs           Global pause flag and command channel
  transmission.rs      Transmission version auto-detection (Info.plist)
  json_output.rs       Session document: stats file and export
  utils.rs             Formatting, percent-encoding, JSON strings, URL redaction, atomic writes
  announcer/
    mod.rs             Announce rounds: prepare, send, apply; backoff, warm-up, re-check
    scheduler.rs       The announce clock
    http.rs            HTTP(S) announces and response parsing
    udp.rs             UDP announces (BEP-15)
  ui/
    mod.rs             TUI entry point, render loop, SIGWINCH/SIGCONT handling
    draw.rs            Terminal I/O: alternate screen, raw mode, paint, OSC-52 clipboard
    render.rs          Frame builder: all ten tab views, overlays, ANSI output
    overlay.rs         Help, command palette, detail card, confirm-remove state
    snapshot.rs        State snapshots for the renderer
    history.rs         Time-series ring buffer for the ratio graph and speed meter
    events.rs          In-process event ring buffer
    view.rs            Tab and row selection
    paste.rs           Files dropped on the window (pasted paths)
    notify.rs          Ratio-milestone desktop notifications (OSC 9 / osascript / notify-send)
    keys.rs            Blocking key reader (OS thread)
scripts/
  make_app.sh          macOS .app bundle builder (AppleScript droplet)
  make_icon.sh         Renders the app icon (PNG, ICNS) from its SVG source
assets/
  icon.svg             App icon source (vector)
  Mirage.png, .icns    App icon, rendered by scripts/make_icon.sh
tests/
  e2e.rs               End-to-end tests against a local tracker
  fixtures/            TorrentDeTestPourMirage test torrents
```

## Star history

[![Star History Chart](https://api.star-history.com/svg?repos=mangetoncompost/mirage&type=Date&theme=dark)](https://star-history.com/#mangetoncompost/mirage&Date)

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## Resources

- [Changelog](CHANGELOG.md)
- [Contributing guide](CONTRIBUTING.md)
- [Security policy](SECURITY.md)
- [Code of conduct](CODE_OF_CONDUCT.md)
- [License (MIT)](LICENSE)
