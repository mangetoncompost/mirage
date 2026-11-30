//! The Speeds tab: the upload and download bands, edited live.

use super::Painter;
use crate::ui::snapshot::Frame;
use crate::utils::{format_bytes, format_bytes_u64};

pub(super) fn draw(p: &mut Painter, f: &Frame, sel: usize) {
    let c = p.c;
    let cfg = crate::CONFIG.load();
    // One editable setting; the selected one says how to edit it.
    let setting = |p: &mut Painter, idx: usize, label: &str, val: &str| {
        let on = idx == sel;
        let lc = if on { c.header() } else { c.dim() };
        let mut txt = format!(
            "{lc} {label:<14} {r}{d}[ {r}{warn}{val:<13}{r}{d}]{r}",
            r = c.reset(),
            d = c.dim(),
            warn = c.warn(),
        );
        if on {
            txt.push_str(&format!(
                "{cy}  +/- edit{r}",
                cy = c.header(),
                r = c.reset()
            ));
        }
        p.line(&txt);
    };
    p.rule(Some("upload band"));
    setting(
        p,
        0,
        "min upload",
        &format!("{}/s", format_bytes(cfg.min_upload_rate)),
    );
    setting(
        p,
        1,
        "max upload",
        &format!("{}/s", format_bytes(cfg.max_upload_rate)),
    );
    setting(
        p,
        2,
        "multiplier",
        &format!("x{:.2}", crate::torrent::speed_multiplier()),
    );
    p.rule(Some("download phase"));
    setting(
        p,
        3,
        "min download",
        &format!("{}/s", format_bytes(cfg.min_download_rate)),
    );
    setting(
        p,
        4,
        "max download",
        &format!("{}/s", format_bytes(cfg.max_download_rate)),
    );
    setting(p, 5, "numwant", &cfg.numwant.unwrap_or(80).to_string());
    p.rule(Some("total upload (live)"));
    let total_up: u64 = f.rows.iter().map(|t| t.uploaded).sum();
    let total_speed: u32 = f.rows.iter().map(|t| t.up_speed).sum();
    p.line(&format!(
        "{d}  up {r}{warn}{spd}/s{r}{d}   Σ {r}{ok}{tot}{r}",
        d = c.dim(),
        r = c.reset(),
        warn = c.warn(),
        spd = format_bytes(total_speed),
        ok = c.ok(),
        tot = format_bytes_u64(total_up),
    ));
}
