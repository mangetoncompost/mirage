//! The Settings tab: the emulated client, the network, the config file.

use super::Painter;
use super::text::dwidth;
use crate::ui::snapshot::Frame;

// ---- [4] settings : emulated client, network, config file --------------------
pub(super) fn draw(p: &mut Painter, f: &Frame) {
    let c = p.c;
    let inner = p.inner;

    let cfg = crate::CONFIG.load();
    p.rule(Some("emulated client"));
    match &f.client {
        Some(cl) => {
            p.kv("client", &cl.name, &c.ok());
            p.kv("peer_id", &cl.peer_id, &c.dim());
            p.kv("user-agent", &cl.user_agent, &c.dim());
            p.kv("key", &format!("{:08X}", cl.key), &c.dim());
            // The announce exactly as sent, torrent-specific values as `…`,
            // wrapped between parameters.
            let get = format!("GET /announce{}", cl.sample_query);
            for text in wrap_query(&get, inner.saturating_sub(4).max(10)) {
                p.line(&format!("{d} {text}{r}", d = c.dim(), r = c.reset()));
            }
        }
        None => p.line(&format!("{} waiting for client…{}", c.dim(), c.reset())),
    }
    p.rule(Some("network"));
    p.kv("port", &cfg.port.to_string(), &c.warn());
    p.kv("torrents", &home_relative(&cfg.torrent_dir), &c.header());
    let stats = cfg
        .output_stats
        .as_deref()
        .map_or_else(|| String::from("off"), home_relative);
    p.kv("stats file", &stats, &c.dim());
    p.rule(Some("config file"));
    let path = crate::config::path()
        .map(std::path::Path::to_path_buf)
        .or_else(crate::config::default_path)
        .map_or_else(|| String::from("(none)"), |p| home_relative(&p));
    p.kv("path", &path, &c.dim());
    p.line(&format!(
        "{cy} k {r}{d}new client key   {r}{cy}s {r}{d}save config{r}",
        cy = c.header(),
        d = c.dim(),
        r = c.reset()
    ));
}

/// Split a URL query into lines of at most `width` cells, breaking after a
/// `&` when one is in reach, mid-parameter only when a parameter is longer
/// than a line.
pub(super) fn wrap_query(query: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for part in query.split_inclusive('&') {
        if !current.is_empty() && dwidth(&current) + dwidth(part) > width {
            lines.push(std::mem::take(&mut current));
        }
        current.push_str(part);
        while dwidth(&current) > width {
            let head: String = current.chars().take(width).collect();
            current = current.chars().skip(width).collect();
            lines.push(head);
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// A path with the home directory shown as `~`.
pub(super) fn home_relative(path: &std::path::Path) -> String {
    let text = path.display().to_string();
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && text.starts_with(&home) => {
            format!("~{}", &text[home.len()..])
        }
        _ => text,
    }
}
