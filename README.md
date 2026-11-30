# Mirage

[![CI](https://github.com/mangetoncompost/mirage/actions/workflows/ci.yml/badge.svg)](https://github.com/mangetoncompost/mirage/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/mirage-tui)](https://crates.io/crates/mirage-tui)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

Mirage reports upload to BitTorrent trackers without uploading anything. It
reads your `.torrent` files, announces to their trackers the way Transmission
does, and shows the session in a terminal dashboard. It never connects to a
peer and never sends file data.

![Mirage in a terminal: six torrents uploading, a torrent's detail card, the
upload speeds, the ratio graph and the settings](https://raw.githubusercontent.com/mangetoncompost/mirage/master/assets/demo.gif)

Reporting upload you did not do breaks the rules of almost every tracker, and
can get your account banned. You use it at your own risk.

## Install

On macOS, download `Mirage.app.zip` from the
[latest release](https://github.com/mangetoncompost/mirage/releases/latest),
unzip it and move Mirage to Applications. The same page has binaries for
macOS, Linux and Windows.

With Rust 1.89 or later:

```sh
cargo install mirage-tui
```

The command is `mirage`.

## Use

Start Mirage: open the app, or run `mirage` in a terminal. Then give it
torrents, while it runs or before:

- drop `.torrent` files on its window, or on the app's icon;
- copy them into `~/Downloads/Mirage`;
- or run `mirage file.torrent`.

Each torrent first goes through a simulated download, then seeds. The keys 1
to 4 switch between the torrent list, the speeds, the ratio graph and the
settings, and `?` shows the other keys. To stop a torrent, select it and press
`x`, then `y`: its file moves to `~/Downloads/Mirage/removed`, and moving it
back resumes it. `q` quits after telling the trackers.

## What trackers see

Mirage announces as the Transmission installed on your Mac (Transmission
4.0.6 if there is none): the same peer id format, User-Agent, query and key.
The upload it reports follows a curve between the rates you set, and the total
it sends is the area under the curve the dashboard draws. It announces on each
tracker's schedule, never before its minimum interval unless you press `f`,
and after a failure waits 1, 2, 4 minutes and so on, up to an hour. Progress
is saved, so a restart resumes each torrent where it was.

## Configuration

Mirage needs no configuration. To change a setting, create
`~/.config/Mirage/config.toml` with the keys you need:

```toml
client = "auto"            # or a profile name, such as "Qbittorrent_4_4_2"
port = 51413               # announced, never opened; random by default
min_upload_rate = 8192     # bytes per second
max_upload_rate = 2097152
min_download_rate = 8192   # the simulated download
max_download_rate = 16777216
numwant = 80               # peers asked for; the client's own value by default
torrent_dir = "~/Downloads/Mirage"
output_stats = "~/mirage.json"  # the session as JSON; not written by default
per_leecher_kib_s = 64     # upload per leecher, to stay credible; off by default
notify_milestones = false  # notify at each ratio milestone (1, 1.5, 2...)
```

`mirage -c FILE` reads another file, and `s` on the Settings tab saves the
current values to it. Tracker URLs in the stats file are cut to scheme and
host, so a passkey never ends up in it; `www/index.html` displays that file when
served next to it as `mirage.json`. `MIRAGE_NO_UI=1` runs Mirage without the
dashboard, writing logs instead (`RUST_LOG=debug` for more).

## Build

```sh
cargo build --release
cargo test
scripts/make_app.sh --install   # macOS: builds Mirage.app into /Applications
vhs demo.tape                   # records assets/demo.gif
```

## License

[MIT](LICENSE). See [CONTRIBUTING.md](CONTRIBUTING.md) to contribute and
[CHANGELOG.md](CHANGELOG.md) for what changed.
