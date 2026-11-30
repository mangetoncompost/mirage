//! Files dropped onto the dashboard. A terminal turns a file dropped on its
//! window into a pasted path, quoted or escaped the way a shell would read it
//! (`/Users/me/My\ File.torrent`, `'/tmp/a b.torrent'`, or a `file://` URL
//! for some terminals). With bracketed paste on, the whole drop arrives as one
//! paste instead of a stream of keys that would fire commands.

use std::path::PathBuf;

/// The `.torrent` paths in pasted text, in order, without duplicates.
pub fn torrent_paths(text: &str) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    for word in shell_words(text) {
        let path = expand(&word);
        if crate::directory::is_torrent_file(&path) && !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

/// Split text into words the way a POSIX shell does for quoting and escaping:
/// whitespace separates, backslash escapes one character, single quotes are
/// literal, double quotes allow `\"` and `\\`.
fn shell_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        match ch {
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            '\\' => {
                in_word = true;
                if let Some(next) = chars.next() {
                    word.push(next);
                }
            }
            '\'' => {
                in_word = true;
                for c in chars.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    word.push(c);
                }
            }
            '"' => {
                in_word = true;
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => match chars.next() {
                            Some(n @ ('"' | '\\' | '$' | '`')) => word.push(n),
                            Some(n) => {
                                word.push('\\');
                                word.push(n);
                            }
                            None => word.push('\\'),
                        },
                        c => word.push(c),
                    }
                }
            }
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    if in_word {
        words.push(word);
    }
    words
}

/// A pasted word as a path: `file://` URLs decoded, `~/` expanded.
fn expand(word: &str) -> PathBuf {
    if let Some(rest) = word.strip_prefix("file://") {
        // file:///path or file://localhost/path
        let path = rest.strip_prefix("localhost").unwrap_or(rest);
        let bytes = crate::utils::percent_decode(&path.replace('+', "%2B"));
        return PathBuf::from(String::from_utf8_lossy(&bytes).into_owned());
    }
    if let Some(rest) = word.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(word)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(text: &str) -> Vec<String> {
        torrent_paths(text)
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn terminal_app_escapes_spaces() {
        assert_eq!(
            paths("/Users/me/Downloads/TorrentDeTestPourMirage\\ \\(1\\).torrent "),
            vec!["/Users/me/Downloads/TorrentDeTestPourMirage (1).torrent"]
        );
    }

    #[test]
    fn several_files_quoted_or_not() {
        assert_eq!(
            paths("'/tmp/a b.torrent' \"/tmp/c \\\"d\\\".torrent\" /tmp/e.TORRENT\n"),
            vec!["/tmp/a b.torrent", "/tmp/c \"d\".torrent", "/tmp/e.TORRENT"]
        );
    }

    #[test]
    fn file_urls_are_decoded() {
        assert_eq!(
            paths("file:///Users/me/TorrentDeTestPourMirage%20v2.torrent"),
            vec!["/Users/me/TorrentDeTestPourMirage v2.torrent"]
        );
        assert_eq!(
            paths("file://localhost/tmp/a+b.torrent"),
            vec!["/tmp/a+b.torrent"]
        );
    }

    #[test]
    fn other_text_is_ignored() {
        assert!(paths("hello world").is_empty());
        assert!(paths("/tmp/notes.txt").is_empty());
        assert!(paths("").is_empty());
        assert_eq!(
            paths("/tmp/x.torrent /tmp/x.torrent"),
            vec!["/tmp/x.torrent"]
        );
    }

    #[test]
    fn home_is_expanded() {
        if let Some(home) = std::env::var_os("HOME") {
            let expected = PathBuf::from(home).join("Downloads/a.torrent");
            assert_eq!(torrent_paths("~/Downloads/a.torrent"), vec![expected]);
        }
    }
}
