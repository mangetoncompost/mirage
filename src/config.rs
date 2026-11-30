//! Configuration (`config.toml`) and the emulated client.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use arc_swap::ArcSwapOption;
use fake_torrent_client::Client;
use fake_torrent_client::clients::ClientVersion;
use tracing::info;

use crate::transmission;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Client to emulate: "auto" (the local Transmission) or a profile name.
    pub client: String,
    /// Listening port declared in announces (never bound).
    pub port: u16,
    /// Upload speed band (bytes/s).
    pub min_upload_rate: u32,
    pub max_upload_rate: u32,
    /// Simulated download speed band (bytes/s).
    pub min_download_rate: u32,
    pub max_download_rate: u32,
    /// Peers requested from trackers; the client profile's value when absent.
    pub numwant: Option<u16>,
    /// Folder of `.torrent` files, always absolute.
    pub torrent_dir: PathBuf,
    pub use_pid_file: bool,
    /// Session stats file, written after each scheduler pass.
    pub output_stats: Option<PathBuf>,
    /// Desktop notification on each ratio milestone.
    pub notify_milestones: bool,
    /// Swarm-proportional upload cap: per-leecher upload budget in KiB/s. When
    /// set, each torrent's speed scales with its leecher count toward
    /// `max_upload_rate`, so Mirage never declares near-line-speed to an
    /// almost empty swarm.
    pub per_leecher_kib_s: Option<u32>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            client: String::from("auto"),
            // Unprivileged range, outside the well-known BitTorrent ports.
            port: fastrand::u16(49152..65534),
            min_upload_rate: 8 * 1024,
            max_upload_rate: 2 * 1024 * 1024,
            min_download_rate: 8 * 1024,
            max_download_rate: 16 * 1024 * 1024,
            numwant: None,
            torrent_dir: std::env::var_os("TORRENT_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(default_torrent_dir),
            use_pid_file: false,
            output_stats: None,
            notify_milestones: false,
            per_leecher_kib_s: None,
        }
    }
}

/// The keys `config.toml` may hold. Anything else is reported, so a typo
/// (`torrent-dir`) does not silently fall back to a default.
const KEYS: [&str; 12] = [
    "client",
    "port",
    "min_upload_rate",
    "max_upload_rate",
    "min_download_rate",
    "max_download_rate",
    "numwant",
    "torrent_dir",
    "use_pid_file",
    "output_stats",
    "notify_milestones",
    "per_leecher_kib_s",
];

/// Visible, user-facing default folder for `.torrent` files: `~/Downloads/Mirage`.
/// Absolute, so it does not depend on where Mirage was launched from (terminal,
/// Finder, `Mirage.app`).
pub fn default_torrent_dir() -> PathBuf {
    match std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        Some(home) => PathBuf::from(home).join("Downloads").join("Mirage"),
        None => PathBuf::from("Mirage"),
    }
}

/// The config file used when none is given with `-c`.
pub fn default_path() -> Option<PathBuf> {
    #[cfg(unix)]
    return xdg::BaseDirectories::with_prefix("Mirage").get_config_file("config.toml");
    #[cfg(not(unix))]
    return std::env::var_os("APPDATA")
        .map(|d| PathBuf::from(d).join("Mirage").join("config.toml"));
}

/// The config file in use, where the dashboard saves (`s`).
static PATH: OnceLock<PathBuf> = OnceLock::new();

pub fn path() -> Option<&'static Path> {
    PATH.get().map(PathBuf::as_path)
}

impl Config {
    /// Load `path`, which becomes the file the dashboard saves to. A missing
    /// file means defaults. Returns the problems found, for the user to see.
    pub fn load(path: &Path) -> (Config, Vec<String>) {
        let _ = PATH.set(path.to_path_buf());
        let base = path.parent().unwrap_or(Path::new("."));
        match std::fs::read_to_string(path) {
            Ok(text) => Config::parse(&text, base),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Config::default(), Vec::new()),
            Err(e) => (
                Config::default(),
                vec![format!(
                    "cannot read {}: {e}; using defaults",
                    path.display()
                )],
            ),
        }
    }

    /// Parse a config file's text. Relative paths are anchored to `base` (the
    /// config's directory), never to the working directory, so a terminal
    /// launch and `Mirage.app` read the same folder. A bad value is reported
    /// and its default kept; the other keys still apply.
    pub fn parse(text: &str, base: &Path) -> (Config, Vec<String>) {
        let mut cfg = Config::default();
        let table = match text.parse::<toml::Table>() {
            Ok(table) => table,
            Err(e) => {
                let first_line = e.to_string().lines().next().unwrap_or_default().to_string();
                return (
                    cfg,
                    vec![format!("config ignored, invalid TOML: {first_line}")],
                );
            }
        };
        let mut r = Reader {
            table: &table,
            warnings: Vec::new(),
        };
        if let Some(v) = r.string("client") {
            cfg.client = v;
        }
        if let Some(v) = r.int("port", 1, 65_535) {
            cfg.port = v;
        }
        let rate_max = i64::from(u32::MAX);
        if let Some(v) = r.int("min_upload_rate", 0, rate_max) {
            cfg.min_upload_rate = v;
        }
        if let Some(v) = r.int("max_upload_rate", 0, rate_max) {
            cfg.max_upload_rate = v;
        }
        if let Some(v) = r.int("min_download_rate", 0, rate_max) {
            cfg.min_download_rate = v;
        }
        if let Some(v) = r.int("max_download_rate", 0, rate_max) {
            cfg.max_download_rate = v;
        }
        if let Some(v) = r.int("numwant", 1, 65_535) {
            cfg.numwant = Some(v);
        }
        if let Some(v) = r.string("torrent_dir") {
            cfg.torrent_dir = resolve_path(base, &v);
        }
        if let Some(v) = r.boolean("use_pid_file") {
            cfg.use_pid_file = v;
        }
        if let Some(v) = r.string("output_stats") {
            cfg.output_stats = Some(resolve_path(base, &v));
        }
        if let Some(v) = r.boolean("notify_milestones") {
            cfg.notify_milestones = v;
        }
        if let Some(v) = r.int("per_leecher_kib_s", 1, rate_max) {
            cfg.per_leecher_kib_s = Some(v);
        }
        let mut warnings = r.warnings;
        for key in table.keys().filter(|k| !KEYS.contains(&k.as_str())) {
            warnings.push(format!("unknown key `{key}` ignored"));
        }
        if cfg.min_upload_rate > cfg.max_upload_rate {
            warnings.push(String::from("min_upload_rate > max_upload_rate, swapped"));
            std::mem::swap(&mut cfg.min_upload_rate, &mut cfg.max_upload_rate);
        }
        if cfg.min_download_rate > cfg.max_download_rate {
            warnings.push(String::from(
                "min_download_rate > max_download_rate, swapped",
            ));
            std::mem::swap(&mut cfg.min_download_rate, &mut cfg.max_download_rate);
        }
        (cfg, warnings)
    }

    /// The config as `config.toml` text, read back identically by `parse`.
    pub fn to_toml(&self) -> String {
        use toml::Value;
        let mut t = toml::Table::new();
        t.insert("client".into(), Value::String(self.client.clone()));
        t.insert("port".into(), Value::Integer(self.port.into()));
        t.insert(
            "min_upload_rate".into(),
            Value::Integer(self.min_upload_rate.into()),
        );
        t.insert(
            "max_upload_rate".into(),
            Value::Integer(self.max_upload_rate.into()),
        );
        t.insert(
            "min_download_rate".into(),
            Value::Integer(self.min_download_rate.into()),
        );
        t.insert(
            "max_download_rate".into(),
            Value::Integer(self.max_download_rate.into()),
        );
        if let Some(n) = self.numwant {
            t.insert("numwant".into(), Value::Integer(n.into()));
        }
        t.insert(
            "torrent_dir".into(),
            Value::String(self.torrent_dir.to_string_lossy().into_owned()),
        );
        t.insert("use_pid_file".into(), Value::Boolean(self.use_pid_file));
        if let Some(p) = &self.output_stats {
            t.insert(
                "output_stats".into(),
                Value::String(p.to_string_lossy().into_owned()),
            );
        }
        t.insert(
            "notify_milestones".into(),
            Value::Boolean(self.notify_milestones),
        );
        if let Some(k) = self.per_leecher_kib_s {
            t.insert("per_leecher_kib_s".into(), Value::Integer(k.into()));
        }
        t.to_string()
    }
}

/// A path from the config: `~/` is the home directory, a relative path is
/// relative to the config's directory (never the working directory).
fn resolve_path(base: &Path, value: &str) -> PathBuf {
    let in_home = if value == "~" {
        Some("")
    } else {
        value.strip_prefix("~/")
    };
    match (in_home, std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => base.join(value),
    }
}

/// Typed access to the config table, collecting what is wrong.
struct Reader<'a> {
    table: &'a toml::Table,
    warnings: Vec<String>,
}

impl Reader<'_> {
    fn get<T>(
        &mut self,
        key: &str,
        expected: impl FnOnce() -> String,
        convert: impl FnOnce(&toml::Value) -> Option<T>,
    ) -> Option<T> {
        let value = self.table.get(key)?;
        let converted = convert(value);
        if converted.is_none() {
            self.warnings
                .push(format!("`{key}` ignored: expected {}", expected()));
        }
        converted
    }

    fn int<T: TryFrom<i64>>(&mut self, key: &str, min: i64, max: i64) -> Option<T> {
        self.get(
            key,
            || format!("an integer from {min} to {max}"),
            |v| {
                v.as_integer()
                    .filter(|n| (min..=max).contains(n))
                    .and_then(|n| T::try_from(n).ok())
            },
        )
    }

    fn string(&mut self, key: &str) -> Option<String> {
        self.get(
            key,
            || String::from("a string"),
            |v| v.as_str().map(String::from),
        )
    }

    fn boolean(&mut self, key: &str) -> Option<bool> {
        self.get(key, || String::from("true or false"), toml::Value::as_bool)
    }
}

/// The emulated client, shared by every announce. Swapped whole on re-init and
/// key renewal, so an announce always sees one consistent client.
static CLIENT: ArcSwapOption<Client> = ArcSwapOption::const_empty();
/// The task renewing the key, for clients whose profile asks for it.
static RENEWER: Mutex<Option<tokio::task::JoinHandle<()>>> = Mutex::new(None);

pub fn client() -> Option<Arc<Client>> {
    CLIENT.load_full()
}

/// Build the emulated client from the config and install it. Returns a
/// warning when the configured profile does not exist (Transmission is
/// emulated instead). Must run inside the runtime: it (re)starts the key
/// renewer when the profile has one.
pub fn init_client(config: &Config) -> Option<String> {
    let (client, warning) = build_client(&config.client);
    info!(
        "Client {} (key: {:08X}, peer ID: {})",
        client.name, client.key, client.peer_id
    );
    let refresh = client.key_refresh_every;
    CLIENT.store(Some(Arc::new(client)));
    let mut renewer = RENEWER.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(old) = renewer.take() {
        old.abort();
    }
    if let Some(secs) = refresh.filter(|&s| s > 0) {
        *renewer = Some(tokio::spawn(renew_key(u64::from(secs))));
    }
    warning
}

fn build_client(name: &str) -> (Client, Option<String>) {
    if name.eq_ignore_ascii_case("auto") {
        // The locally installed Transmission (or the nearest fallback),
        // followed on each launch.
        return (transmission::build_auto_client(), None);
    }
    match ClientVersion::from_str(name) {
        Ok(version) => {
            let mut c = Client::default();
            c.build(version);
            ensure_client_key(&mut c);
            (c, None)
        }
        // An unbuilt default client would announce as "INVALID" with no
        // User-Agent: a real client is the only safe fallback.
        Err(_) => (
            transmission::build_auto_client(),
            Some(format!(
                "unknown client `{name}`, emulating Transmission instead"
            )),
        ),
    }
}

/// Renew the key on the profile's period, as the emulated client does.
async fn renew_key(every_secs: u64) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(every_secs)).await;
        if let Some(current) = CLIENT.load_full() {
            let mut next = (*current).clone();
            next.generate_key();
            ensure_client_key(&mut next);
            CLIENT.store(Some(Arc::new(next)));
        }
    }
}

/// Ensure the client carries a non-zero tracker key. fake-torrent-client's
/// `generate_key()` can leave `key == 0` (it parses a hex string as decimal),
/// and a constant zero key is a fingerprint.
pub fn ensure_client_key(client: &mut Client) {
    if client.key == 0 {
        client.key = fastrand::u32(1..=u32::MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> (Config, Vec<String>) {
        Config::parse(text, Path::new("/home/u/.config/Mirage"))
    }

    #[test]
    fn empty_config_is_the_default() {
        let (cfg, warnings) = parse("");
        assert!(warnings.is_empty());
        assert_eq!(
            cfg,
            Config {
                port: cfg.port,
                ..Config::default()
            }
        );
    }

    #[test]
    fn every_key_is_read() {
        let (cfg, warnings) = parse(
            r#"
            client = "Qbittorrent_4_4_2"
            port = 51413
            min_upload_rate = 1000
            max_upload_rate = 2000
            min_download_rate = 3000
            max_download_rate = 4000
            numwant = 50
            torrent_dir = "/data/TorrentDeTestPourMirage"
            use_pid_file = true
            output_stats = "stats.json"
            notify_milestones = true
            per_leecher_kib_s = 64
            "#,
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.client, "Qbittorrent_4_4_2");
        assert_eq!(cfg.port, 51413);
        assert_eq!((cfg.min_upload_rate, cfg.max_upload_rate), (1000, 2000));
        assert_eq!((cfg.min_download_rate, cfg.max_download_rate), (3000, 4000));
        assert_eq!(cfg.numwant, Some(50));
        assert_eq!(
            cfg.torrent_dir,
            PathBuf::from("/data/TorrentDeTestPourMirage")
        );
        assert!(cfg.use_pid_file && cfg.notify_milestones);
        assert_eq!(
            cfg.output_stats,
            Some(PathBuf::from("/home/u/.config/Mirage/stats.json"))
        );
        assert_eq!(cfg.per_leecher_kib_s, Some(64));
    }

    #[test]
    fn relative_paths_anchor_to_the_config_directory() {
        let (cfg, _) = parse(r#"torrent_dir = "torrents""#);
        assert_eq!(
            cfg.torrent_dir,
            PathBuf::from("/home/u/.config/Mirage/torrents")
        );
    }

    #[test]
    fn the_readme_example_is_a_valid_config() {
        let readme = include_str!("../README.md");
        let start = readme.find("```toml\n").expect("a TOML example") + "```toml\n".len();
        let example = &readme[start..start + readme[start..].find("```").unwrap()];
        let (cfg, warnings) = parse(example);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.client, "auto");
        assert_eq!(cfg.per_leecher_kib_s, Some(64));
    }

    #[test]
    fn a_tilde_is_the_home_directory() {
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return;
        };
        let (cfg, _) = parse("torrent_dir = \"~/Torrents\"\noutput_stats = \"~\"");
        assert_eq!(cfg.torrent_dir, home.join("Torrents"));
        assert_eq!(cfg.output_stats, Some(home));
        // A tilde elsewhere is part of the name.
        let (cfg, _) = parse("torrent_dir = \"a~b\"");
        assert_eq!(cfg.torrent_dir, PathBuf::from("/home/u/.config/Mirage/a~b"));
    }

    #[test]
    fn bad_values_are_reported_and_the_rest_applies() {
        let (cfg, warnings) = parse(
            r#"
            port = 70000
            numwant = "many"
            use_pid_file = "yes"
            torrent-dir = "/typo"
            max_upload_rate = 409600
            "#,
        );
        assert_eq!(cfg.max_upload_rate, 409_600, "valid keys still apply");
        assert_eq!(cfg.numwant, None);
        assert!(!cfg.use_pid_file);
        assert_eq!(warnings.len(), 4, "{warnings:?}");
        assert!(warnings.iter().any(|w| w.contains("`port`")));
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("unknown key `torrent-dir`"))
        );
    }

    #[test]
    fn inverted_bands_are_swapped() {
        let (cfg, warnings) = parse("min_upload_rate = 9000\nmax_upload_rate = 1000");
        assert_eq!((cfg.min_upload_rate, cfg.max_upload_rate), (1000, 9000));
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn invalid_toml_keeps_the_defaults() {
        let (cfg, warnings) = parse("port = ");
        assert_eq!(cfg.client, "auto");
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].starts_with("config ignored"));
    }

    #[test]
    fn to_toml_round_trips() {
        let cfg = Config {
            client: String::from("Deluge_2_1_1"),
            port: 6881,
            numwant: Some(30),
            torrent_dir: PathBuf::from("/srv/torrents \"quoted\""),
            output_stats: Some(PathBuf::from("/var/www/mirage.json")),
            per_leecher_kib_s: Some(16),
            ..Config::default()
        };
        let (back, warnings) = parse(&cfg.to_toml());
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(back, cfg);
    }

    #[test]
    fn client_profiles() {
        let (c, warning) = build_client("Qbittorrent_4_4_2");
        assert!(warning.is_none());
        assert!(c.user_agent.contains("qBittorrent"), "{}", c.user_agent);
        assert_ne!(c.key, 0);

        let (c, warning) = build_client("NoSuchClient_1_0");
        assert!(warning.is_some());
        assert!(c.peer_id.starts_with("-TR"), "falls back to Transmission");
        assert!(c.user_agent.starts_with("Transmission/"));
    }

    #[test]
    fn default_torrent_dir_is_absolute_under_home() {
        if std::env::var_os("HOME").is_some() {
            let dir = default_torrent_dir();
            assert!(dir.is_absolute());
            assert!(dir.ends_with("Downloads/Mirage"));
        }
    }
}
