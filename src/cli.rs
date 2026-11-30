//! The command line.

use std::ffi::OsString;
use std::path::PathBuf;

pub const USAGE: &str = "\
Usage: mirage [OPTIONS] [FILE.torrent ...]

Announces fake BitTorrent upload for every .torrent in the torrent folder
(~/Downloads/Mirage by default), with a live dashboard. Drop .torrent files
into that folder, or onto the dashboard, at any time.

Arguments:
  FILE.torrent ...    Copy these torrents into the torrent folder first. If
                      Mirage is already running, it picks them up.

Options:
  -c, --config PATH   Use this config file
                      (default: ~/.config/Mirage/config.toml)
      --add           Copy the torrents into the folder, then exit
  -h, --help          Show this help
  -V, --version       Show the version";

#[derive(Debug, PartialEq, Eq)]
pub enum Cli {
    Run(Run),
    Help,
    Version,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Run {
    pub config: Option<PathBuf>,
    pub files: Vec<PathBuf>,
    /// Import the files, then exit without running.
    pub add_only: bool,
}

/// Parse the arguments (without the program name).
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Cli, String> {
    let mut args = args.into_iter();
    let mut run = Run::default();
    let mut options_ended = false;
    while let Some(arg) = args.next() {
        if options_ended {
            run.files.push(arg.into());
            continue;
        }
        match arg.to_str() {
            Some("-h" | "--help") => return Ok(Cli::Help),
            Some("-V" | "--version") => return Ok(Cli::Version),
            Some("-c" | "--config") => {
                let path = args.next().ok_or("`--config` needs a path")?;
                run.config = Some(path.into());
            }
            Some(s) if s.starts_with("--config=") => {
                run.config = Some(PathBuf::from(&s["--config=".len()..]));
            }
            Some("--add") => run.add_only = true,
            Some("--") => options_ended = true,
            Some(s) if s.starts_with('-') && s.len() > 1 => {
                return Err(format!("unknown option `{s}`"));
            }
            _ => run.files.push(arg.into()),
        }
    }
    if run.add_only && run.files.is_empty() {
        return Err(String::from("`--add` needs at least one .torrent file"));
    }
    Ok(Cli::Run(run))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_strs(args: &[&str]) -> Result<Cli, String> {
        parse(args.iter().map(OsString::from))
    }

    #[test]
    fn no_arguments_runs_with_defaults() {
        assert_eq!(parse_strs(&[]), Ok(Cli::Run(Run::default())));
    }

    #[test]
    fn files_and_options_mix() {
        let cli = parse_strs(&[
            "TorrentDeTestPourMirage.torrent",
            "-c",
            "/etc/mirage.toml",
            "--add",
            "--",
            "-weird name.torrent",
        ]);
        assert_eq!(
            cli,
            Ok(Cli::Run(Run {
                config: Some(PathBuf::from("/etc/mirage.toml")),
                files: vec![
                    PathBuf::from("TorrentDeTestPourMirage.torrent"),
                    PathBuf::from("-weird name.torrent"),
                ],
                add_only: true,
            }))
        );
        assert_eq!(
            parse_strs(&["--config=/x.toml"]),
            Ok(Cli::Run(Run {
                config: Some(PathBuf::from("/x.toml")),
                ..Run::default()
            }))
        );
    }

    #[test]
    fn help_version_and_errors() {
        assert_eq!(parse_strs(&["-h"]), Ok(Cli::Help));
        assert_eq!(parse_strs(&["a.torrent", "--version"]), Ok(Cli::Version));
        assert!(parse_strs(&["--config"]).is_err());
        assert!(parse_strs(&["--add"]).is_err());
        assert_eq!(
            parse_strs(&["--frobnicate"]),
            Err(String::from("unknown option `--frobnicate`"))
        );
        // A lone dash is a file name, not an option.
        assert_eq!(
            parse_strs(&["-"]),
            Ok(Cli::Run(Run {
                files: vec![PathBuf::from("-")],
                ..Run::default()
            }))
        );
    }
}
