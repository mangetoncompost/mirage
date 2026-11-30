//! End to end: the real `mirage` binary, in a throwaway home, against a
//! tracker on loopback that records every announce.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MIRAGE: &str = env!("CARGO_BIN_EXE_mirage");
const NAME: &str = "TorrentDeTestPourMirage";
const LENGTH: u64 = 1_048_576;
const WAIT: Duration = Duration::from_secs(15);

// ---- a throwaway home ------------------------------------------------------

struct Home {
    dir: PathBuf,
}

impl Home {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "mirage-e2e-{tag}-{}-{}",
            std::process::id(),
            nanos()
        ));
        std::fs::create_dir_all(dir.join("torrents")).unwrap();
        Home { dir }
    }

    fn torrents(&self) -> PathBuf {
        self.dir.join("torrents")
    }

    fn stats(&self) -> PathBuf {
        self.dir.join("stats.json")
    }

    fn state(&self) -> PathBuf {
        self.dir.join("state/Mirage/state.json")
    }

    fn config(&self) -> PathBuf {
        let path = self.dir.join("config.toml");
        let toml_path = |p: PathBuf| p.to_string_lossy().replace('\\', "\\\\");
        std::fs::write(
            &path,
            format!(
                "torrent_dir = \"{}\"\noutput_stats = \"{}\"\nport = 51413\n",
                toml_path(self.torrents()),
                toml_path(self.stats()),
            ),
        )
        .unwrap();
        path
    }

    /// `mirage -c <config> args...`, isolated in this home, logs to files.
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(MIRAGE);
        cmd.arg("-c")
            .arg(self.config())
            .args(args)
            .env("HOME", &self.dir)
            .env("XDG_CONFIG_HOME", self.dir.join("config"))
            .env("XDG_STATE_HOME", self.dir.join("state"))
            .env("XDG_RUNTIME_DIR", &self.dir)
            .env("MIRAGE_NO_UI", "1")
            .env("RUST_LOG", "trace")
            .env_remove("TORRENT_DIR")
            .stdin(Stdio::null());
        cmd
    }

    fn spawn(&self) -> Mirage {
        let out = std::fs::File::create(self.dir.join("stdout.log")).unwrap();
        let err = std::fs::File::create(self.dir.join("stderr.log")).unwrap();
        let child = self
            .command(&[])
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err))
            .spawn()
            .expect("mirage starts");
        Mirage { child }
    }

    fn logs(&self) -> String {
        let read = |f: &str| std::fs::read_to_string(self.dir.join(f)).unwrap_or_default();
        read("stdout.log") + &read("stderr.log")
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

// ---- the mirage process ----------------------------------------------------

struct Mirage {
    child: Child,
}

impl Mirage {
    fn is_running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    /// Ask for a clean exit (SIGTERM) and wait for it.
    #[cfg(unix)]
    fn terminate(&mut self) -> std::process::ExitStatus {
        let status = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "mirage did not exit on SIGTERM");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Mirage {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---- a tracker on loopback -------------------------------------------------

#[derive(Debug, Clone)]
struct Announce {
    path: String,
    params: HashMap<String, String>,
    user_agent: Option<String>,
}

impl Announce {
    fn get(&self, key: &str) -> &str {
        self.params.get(key).map(String::as_str).unwrap_or("")
    }

    fn event(&self) -> &str {
        self.get("event")
    }
}

struct Tracker {
    port: u16,
    announces: Arc<Mutex<Vec<Announce>>>,
}

impl Tracker {
    /// Answers every announce with 5 seeders, 3 leechers, a 30 min interval.
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let announces = Arc::new(Mutex::new(Vec::new()));
        let log = announces.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let log = log.clone();
                std::thread::spawn(move || serve(stream, &log));
            }
        });
        Tracker { port, announces }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    /// The first announce matching `pred`, waiting for it.
    fn wait_for(&self, what: &str, pred: impl Fn(&Announce) -> bool) -> Announce {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(a) = self.announces.lock().unwrap().iter().find(|a| pred(a)) {
                return a.clone();
            }
            assert!(
                Instant::now() < deadline,
                "no {what} announce; got {:#?}",
                self.announces.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn count(&self, pred: impl Fn(&Announce) -> bool) -> usize {
        self.announces
            .lock()
            .unwrap()
            .iter()
            .filter(|a| pred(a))
            .count()
    }
}

fn serve(stream: TcpStream, log: &Mutex<Vec<Announce>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
    }
    let mut user_agent = None;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("user-agent")
        {
            user_agent = Some(value.trim().to_string());
        }
    }
    let target = request_line.split_whitespace().nth(1).unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let params = query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    log.lock().unwrap().push(Announce {
        path: path.to_string(),
        params,
        user_agent,
    });
    let body = b"d8:completei5e10:incompletei3e8:intervali1800e5:peers0:e";
    let mut stream = stream;
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(body);
}

// ---- torrents --------------------------------------------------------------

enum B<'a> {
    Int(u64),
    Str(&'a [u8]),
    Dict(Vec<(&'a str, B<'a>)>),
}

fn bencode(value: &B, out: &mut Vec<u8>) {
    match value {
        B::Int(n) => out.extend_from_slice(format!("i{n}e").as_bytes()),
        B::Str(s) => {
            out.extend_from_slice(format!("{}:", s.len()).as_bytes());
            out.extend_from_slice(s);
        }
        B::Dict(entries) => {
            out.push(b'd');
            for (k, v) in entries {
                bencode(&B::Str(k.as_bytes()), out);
                bencode(v, out);
            }
            out.push(b'e');
        }
    }
}

/// A valid single-file torrent named `name`, announcing to `announce`.
/// Returns the file's bytes and the URL-encoded info hash.
fn torrent(name: &str, announce: &str) -> (Vec<u8>, String) {
    let pieces = [0x5Au8; 80]; // 4 pieces of 256 KiB
    let info = B::Dict(vec![
        ("length", B::Int(LENGTH)),
        ("name", B::Str(name.as_bytes())),
        ("piece length", B::Int(262_144)),
        ("pieces", B::Str(&pieces)),
    ]);
    let mut info_bytes = Vec::new();
    bencode(&info, &mut info_bytes);
    let mut file = Vec::new();
    bencode(
        &B::Dict(vec![
            ("announce", B::Str(announce.as_bytes())),
            ("info", info),
        ]),
        &mut file,
    );
    let mut sha = sha1_smol::Sha1::new();
    sha.update(&info_bytes);
    (file, url_encode(&sha.digest().bytes()))
}

/// RFC 3986 percent-encoding, as BitTorrent clients encode the info hash.
fn url_encode(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn write_torrent(dir: &Path, file_name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(file_name);
    std::fs::write(&path, bytes).unwrap();
    path
}

fn run(home: &Home, args: &[&str]) -> Output {
    home.command(args).output().expect("mirage runs")
}

// ---- tests -------------------------------------------------------------------

#[test]
fn help_version_and_bad_options() {
    let home = Home::new("cli");
    let help = run(&home, &["--help"]);
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("Usage: mirage"));

    let version = run(&home, &["--version"]);
    assert!(version.status.success());
    assert_eq!(
        String::from_utf8_lossy(&version.stdout).trim(),
        format!("mirage {}", env!("CARGO_PKG_VERSION"))
    );

    let bad = run(&home, &["--frobnicate"]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad.stderr).contains("unknown option `--frobnicate`"));
}

#[test]
fn add_copies_torrents_into_the_folder_and_refuses_junk() {
    let home = Home::new("add");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/TorrentDeTestPourMirage.torrent");
    let added = run(&home, &["--add", fixture.to_str().unwrap()]);
    assert!(added.status.success(), "{added:?}");
    assert!(String::from_utf8_lossy(&added.stdout).contains(&format!("Added {NAME}")));
    let copy = home.torrents().join("TorrentDeTestPourMirage.torrent");
    assert_eq!(
        std::fs::read(&copy).unwrap(),
        std::fs::read(&fixture).unwrap()
    );

    let again = run(&home, &["--add", fixture.to_str().unwrap()]);
    assert!(again.status.success());
    assert!(String::from_utf8_lossy(&again.stdout).contains("Already there"));

    let junk = write_torrent(&home.dir, "junk.torrent", b"<html>not a torrent</html>");
    let refused = run(&home, &["--add", junk.to_str().unwrap()]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(!home.torrents().join("junk.torrent").exists());
}

#[cfg(unix)]
#[test]
fn announces_started_on_launch_and_stopped_on_exit() {
    let tracker = Tracker::start();
    let home = Home::new("lifecycle");
    let (bytes, hash) = torrent(NAME, &tracker.url("/announce"));
    write_torrent(&home.torrents(), "TorrentDeTestPourMirage.torrent", &bytes);

    let mut mirage = home.spawn();
    let started = tracker.wait_for("started", |a| a.event() == "started");
    assert_eq!(started.path, "/announce");
    assert_eq!(started.get("info_hash"), hash);
    assert!(started.get("peer_id").starts_with("-TR"), "{started:?}");
    assert_eq!(started.get("peer_id").len(), 20);
    assert_eq!(started.get("port"), "51413");
    assert_eq!(started.get("uploaded"), "0");
    assert_eq!(started.get("downloaded"), "0");
    assert_eq!(
        started.get("left"),
        LENGTH.to_string(),
        "the download starts at 0"
    );
    assert_eq!(started.get("numwant"), "80");
    assert_eq!(started.get("compact"), "1");
    let key = started.get("key");
    assert!(
        key.len() == 8
            && key
                .chars()
                .all(|c| c.is_ascii_digit() || c.is_ascii_uppercase()),
        "key {key:?} is 8 uppercase hex digits"
    );
    assert!(
        started
            .user_agent
            .as_deref()
            .is_some_and(|ua| ua.starts_with("Transmission/")),
        "{started:?}"
    );

    // The stats file follows the tracker's answer.
    let deadline = Instant::now() + WAIT;
    let stats = loop {
        let stats = std::fs::read_to_string(home.stats()).unwrap_or_default();
        if stats.contains("\"seeders\":5") {
            break stats;
        }
        assert!(
            Instant::now() < deadline,
            "stats never showed the swarm: {stats}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(stats.contains(&format!("\"name\":\"{NAME}\"")), "{stats}");
    assert!(stats.contains("\"leechers\":3"), "{stats}");

    assert!(mirage.terminate().success(), "{}", home.logs());
    let stopped = tracker.wait_for("stopped", |a| a.event() == "stopped");
    assert_eq!(stopped.get("info_hash"), hash);
    assert_eq!(
        stopped.get("numwant"),
        "0",
        "a real client asks no peers when stopping"
    );
    assert_eq!(stopped.get("key"), key, "one key for the whole session");
    assert_eq!(stopped.get("peer_id"), started.get("peer_id"));

    let state = std::fs::read_to_string(home.state()).expect("state saved on exit");
    let hex: String = {
        let raw = hash.as_bytes();
        let mut out = String::new();
        let mut i = 0;
        while i < raw.len() {
            if raw[i] == b'%' {
                out.push_str(&String::from_utf8_lossy(&raw[i + 1..i + 3]).to_lowercase());
                i += 3;
            } else {
                out.push_str(&format!("{:02x}", raw[i]));
                i += 1;
            }
        }
        out
    };
    assert!(state.contains(&hex), "{state}");
}

#[cfg(unix)]
#[test]
fn passkeys_never_reach_the_logs_or_the_stats_file() {
    let tracker = Tracker::start();
    let home = Home::new("passkey");
    let secret = "SECRETPASSKEY0123456789abcdef";
    let announce = tracker.url(&format!("/{secret}/announce"));
    let (bytes, _) = torrent(NAME, &announce);
    write_torrent(&home.torrents(), "private.torrent", &bytes);

    let mut mirage = home.spawn();
    let started = tracker.wait_for("started", |a| a.event() == "started");
    assert_eq!(
        started.path,
        format!("/{secret}/announce"),
        "the tracker gets it"
    );
    let deadline = Instant::now() + WAIT;
    while !std::fs::read_to_string(home.stats())
        .unwrap_or_default()
        .contains("\"seeders\":5")
    {
        assert!(Instant::now() < deadline, "no stats file");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(mirage.terminate().success());

    let stats = std::fs::read_to_string(home.stats()).unwrap();
    assert!(!stats.contains(secret), "stats leak the passkey: {stats}");
    assert!(
        stats.contains(&tracker.url("")),
        "the tracker's origin is kept: {stats}"
    );
    let logs = home.logs();
    assert!(
        logs.contains("Announced"),
        "trace logs were written: {logs}"
    );
    assert!(!logs.contains(secret), "logs leak the passkey:\n{logs}");
}

#[cfg(unix)]
#[test]
fn a_second_launch_hands_its_torrents_to_the_running_one() {
    let tracker = Tracker::start();
    let home = Home::new("handover");
    let (first, first_hash) = torrent(NAME, &tracker.url("/announce"));
    write_torrent(&home.torrents(), "first.torrent", &first);
    let mut mirage = home.spawn();
    tracker.wait_for("first started", |a| a.get("info_hash") == first_hash);

    let (second, second_hash) = torrent(&format!("{NAME} (2)"), &tracker.url("/announce"));
    let elsewhere = write_torrent(&home.dir, "second.torrent", &second);
    let handover = run(&home, &[elsewhere.to_str().unwrap()]);
    assert!(handover.status.success(), "{handover:?}");
    assert!(String::from_utf8_lossy(&handover.stdout).contains("already running"));

    let started = tracker.wait_for("second started", |a| a.get("info_hash") == second_hash);
    assert_eq!(started.event(), "started");
    assert!(mirage.is_running());
    // The first torrent was not announced twice by a second process.
    assert_eq!(
        tracker.count(|a| a.get("info_hash") == first_hash && a.event() == "started"),
        1
    );

    // Without torrents to hand over, a second launch is an error.
    let refused = run(&home, &[]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("already running"));
    assert!(mirage.terminate().success());
}

#[cfg(unix)]
#[test]
fn the_folder_is_watched_both_ways() {
    let tracker = Tracker::start();
    let home = Home::new("folder");
    // Empty folder: Mirage waits for torrents instead of exiting.
    let mut mirage = home.spawn();
    std::thread::sleep(Duration::from_millis(500));
    assert!(mirage.is_running(), "{}", home.logs());

    // A torrent copied in is loaded and started...
    let (bytes, hash) = torrent(NAME, &tracker.url("/announce"));
    let tmp = write_torrent(&home.dir, "incoming.part", &bytes);
    let file = home.torrents().join("TorrentDeTestPourMirage.torrent");
    std::fs::rename(&tmp, &file).unwrap();
    tracker.wait_for("started", |a| {
        a.get("info_hash") == hash && a.event() == "started"
    });

    // ...and stopped once it leaves the folder (moved to the Trash).
    std::fs::rename(&file, home.dir.join("trashed.torrent")).unwrap();
    tracker.wait_for("stopped", |a| {
        a.get("info_hash") == hash && a.event() == "stopped"
    });
    assert!(mirage.is_running(), "removing a torrent never stops Mirage");
    assert!(mirage.terminate().success());
    // Nothing was loaded any more: no second stopped at exit.
    assert_eq!(tracker.count(|a| a.event() == "stopped"), 1);
}
