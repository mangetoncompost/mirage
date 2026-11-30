//! Mirage: announces fake BitTorrent upload to trackers, with a live dashboard.
//! This file wires the pieces together: command line, startup, shutdown.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::Duration;

use arc_swap::ArcSwap;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::config::Config;
use crate::directory::{Folder, Imported};
use crate::ui::{EventKind, emit};

mod announcer;
mod bencode;
mod cli;
mod clock;
mod config;
mod control;
mod directory;
mod engine;
mod json_output;
mod registry;
mod state;
mod torrent;
mod transmission;
mod ui;
mod utils;

/// When this session started.
static STARTED: OnceLock<std::time::SystemTime> = OnceLock::new();
/// The live config: the Speeds tab edits it, announces read it lock-free.
static CONFIG: LazyLock<ArcSwap<Config>> =
    LazyLock::new(|| ArcSwap::from_pointee(Config::default()));

/// How long the stopped announces may hold the exit.
const STOP_TIMEOUT: Duration = Duration::from_secs(8);

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let run = match cli::parse(std::env::args_os().skip(1)) {
        Ok(cli::Cli::Run(run)) => run,
        Ok(cli::Cli::Help) => {
            println!("{}", cli::USAGE);
            return ExitCode::SUCCESS;
        }
        Ok(cli::Cli::Version) => {
            println!("mirage {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("mirage: {e}\n\n{}", cli::USAGE);
            return ExitCode::from(2);
        }
    };

    // The dashboard on an interactive terminal; plain logs otherwise. In
    // dashboard mode no log subscriber is installed, so nothing written to
    // the terminal can tear the frame; the event feed carries the news.
    let tui = !run.add_only && ui::should_use_tui();
    if !tui {
        init_logs();
    }

    let config_path = run.config.clone().or_else(config::default_path);
    let (config, mut warnings) = match &config_path {
        Some(path) => Config::load(path),
        None => (Config::default(), Vec::new()),
    };
    if let Some(path) = &run.config
        && !path.exists()
    {
        warnings.push(format!("{} not found, using defaults", path.display()));
    }
    for warning in warnings {
        warn!("config: {warning}");
        emit(EventKind::Error, "config", warning);
    }
    CONFIG.store(Arc::new(config.clone()));
    let _ = STARTED.set(std::time::SystemTime::now());

    let all_imported = import_files(&run.files, &config.torrent_dir);
    if run.add_only {
        return if all_imported {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    // One Mirage at a time: two would announce the same torrents under two
    // peer ids and overwrite each other's state.
    let _instance = match state::lock_instance() {
        state::Instance::Acquired(lock) => Some(lock),
        state::Instance::Running if run.files.is_empty() => {
            eprintln!("Mirage is already running.");
            return ExitCode::FAILURE;
        }
        state::Instance::Running => {
            println!("Mirage is already running: it picks up the new torrents within seconds.");
            return ExitCode::SUCCESS;
        }
        state::Instance::Unavailable(e) => {
            warn!("No single-instance lock ({e}): make sure only one Mirage runs");
            None
        }
    };

    let terminal = tui.then(|| {
        ui::install_panic_hook(); // before entering the alternate screen
        ui::draw::TermGuard::enter()
    });

    if let Some(warning) = config::init_client(&config) {
        warn!("{warning}");
        emit(EventKind::Error, "client", warning);
    }

    let mut folder = Folder::new(config.torrent_dir.clone());
    if let Err(e) = std::fs::create_dir_all(folder.dir()) {
        warn!("Cannot create {}: {e}", folder.dir().display());
    }
    folder.scan();
    let loaded = registry::all().len();
    if loaded == 0 {
        let hint = format!(
            "No torrent yet: drop .torrent files into {}",
            folder.dir().display()
        );
        info!("{hint}");
        if !tui {
            eprintln!("{hint}");
        }
    } else {
        info!("{loaded} torrent(s) loaded from {}", folder.dir().display());
    }
    tokio::spawn(directory::watch(folder));

    let pid_file = config.use_pid_file.then(write_pid_file).flatten();

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let _ = control::CMD.set(cmd_tx);
    tokio::spawn(engine::process_commands(cmd_rx));

    // The key thread asks for shutdown through this channel: in raw mode,
    // Ctrl+C is a key, not SIGINT.
    let (quit_tx, quit_rx) = mpsc::unbounded_channel::<()>();
    let (ui_stop_tx, ui_stop_rx) = tokio::sync::watch::channel(false);
    let keys_running = Arc::new(std::sync::atomic::AtomicBool::new(true));
    if tui {
        tokio::spawn(ui::run(ui_stop_rx));
        ui::keys::spawn(keys_running.clone(), quit_tx);
    }

    tokio::select! {
        _ = announcer::scheduler::run() => {}
        _ = shutdown_requested(quit_rx) => {}
    }

    keys_running.store(false, std::sync::atomic::Ordering::Relaxed);
    let _ = ui_stop_tx.send(true);
    drop(terminal); // back to the normal screen before anything is printed
    info!("Exiting: announcing stopped");
    let slots = registry::close();
    announcer::stop_all(&slots, STOP_TIMEOUT).await;
    if let Err(e) = state::save(&slots).await {
        warn!("Cannot save the state file: {e}");
    }
    json_output::write(&slots).await;
    if let Some(path) = pid_file {
        let _ = std::fs::remove_file(path);
    }
    ExitCode::SUCCESS
}

/// Plain logs for non-interactive runs, at the level `RUST_LOG` names
/// (`error`, `warn`, `info`, `debug`, `trace`; `info` by default).
fn init_logs() {
    use tracing::Level;
    let level = match std::env::var("RUST_LOG")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "error" => Level::ERROR,
        "warn" => Level::WARN,
        "debug" => Level::DEBUG,
        "trace" => Level::TRACE,
        _ => Level::INFO,
    };
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_target(false)
        .init();
}

/// Copy the torrents named on the command line into the folder. Returns
/// whether every one made it.
fn import_files(files: &[PathBuf], dir: &Path) -> bool {
    let mut all_ok = true;
    for file in files {
        match directory::import(file, dir) {
            Ok(Imported::Copied { name, .. }) => println!("Added {name}"),
            Ok(Imported::AlreadyThere { name }) => println!("Already there: {name}"),
            Err(e) => {
                all_ok = false;
                eprintln!("Cannot add {}: {e}", file.display());
                emit(
                    EventKind::Error,
                    &file.file_name().unwrap_or_default().to_string_lossy(),
                    e,
                );
            }
        }
    }
    all_ok
}

/// Resolves on Ctrl+C, `q`, SIGTERM (`kill`) or SIGHUP (the terminal window
/// closed), so every way out announces stopped and saves the state.
async fn shutdown_requested(mut quit: mpsc::UnboundedReceiver<()>) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{Signal, SignalKind, signal};
        async fn next(signal: &mut Option<Signal>) {
            match signal {
                Some(s) => {
                    s.recv().await;
                }
                None => std::future::pending().await,
            }
        }
        let mut term = signal(SignalKind::terminate()).ok();
        let mut hup = signal(SignalKind::hangup()).ok();
        tokio::select! {
            Ok(()) = tokio::signal::ctrl_c() => {}
            Some(()) = quit.recv() => {}
            _ = next(&mut term) => {}
            _ = next(&mut hup) => {}
        }
    }
    #[cfg(not(unix))]
    tokio::select! {
        Ok(()) = tokio::signal::ctrl_c() => {}
        Some(()) = quit.recv() => {}
        else => std::future::pending::<()>().await,
    }
}

fn write_pid_file() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        let result = xdg::BaseDirectories::new()
            .place_runtime_file("mirage.pid")
            .and_then(|path| {
                std::fs::write(&path, std::process::id().to_string())?;
                Ok(path)
            });
        match result {
            Ok(path) => Some(path),
            Err(e) => {
                warn!("Cannot write the PID file: {e}");
                None
            }
        }
    }
    #[cfg(not(unix))]
    None
}
