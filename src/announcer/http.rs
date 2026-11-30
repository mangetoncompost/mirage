//! HTTP(S) tracker announces (BEP 3).

use std::sync::LazyLock;
use std::time::Duration;

use fake_torrent_client::Client;
use tracing::error;

use super::{AnnounceError, Event, Outcome, Reply, Request, clamp_interval};
use crate::bencode::{BencodeDecoder, BencodeValue};
use crate::torrent::WireCapture;

/// One client for every announce, so connections are reused. The User-Agent
/// and the other headers come from the emulated client on each request, so a
/// client re-init (`k`) applies at once.
static HTTP: LazyLock<Option<reqwest::Client>> = LazyLock::new(|| match reqwest::Client::builder()
    .connect_timeout(Duration::from_secs(10))
    .timeout(Duration::from_secs(30))
    .build()
{
    Ok(client) => Some(client),
    Err(e) => {
        error!("Cannot build the HTTP client: {e}");
        None
    }
});

/// A tracker answer is a few hundred bytes. A bigger body is a broken or
/// hostile server, and is not read into memory.
const MAX_BODY_BYTES: usize = 256 * 1024;
/// Response bytes kept for the wire view.
const WIRE_BODY_CHARS: usize = 1024;

pub async fn announce(url: &str, request: &Request, client: &Client) -> Outcome {
    let built = build_url(url, request, client);
    let mut wire = WireCapture {
        proto: "HTTP",
        req: built.clone(),
        status: String::new(),
        resp: String::new(),
    };
    let result = exchange(&built, client, &mut wire).await;
    if let Err(e) = &result
        && wire.status.is_empty()
    {
        wire.status = format!("error: {e}");
    }
    Outcome { result, wire }
}

async fn exchange(
    url: &str,
    client: &Client,
    wire: &mut WireCapture,
) -> Result<Reply, AnnounceError> {
    let http = HTTP
        .as_ref()
        .ok_or_else(|| AnnounceError::Unreachable(String::from("no HTTP client")))?;
    let (_, headers) = client.get_query();
    let mut builder = http.get(url);
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    let mut response = builder.send().await.map_err(transport_error)?;
    let status = response.status();
    wire.status = format!("HTTP {}", status.as_u16());

    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(AnnounceError::BadResponse(String::from("too large")));
        }
        body.extend_from_slice(&chunk);
    }
    wire.resp = body
        .iter()
        .take(WIRE_BODY_CHARS)
        .map(|&b| {
            if b.is_ascii_graphic() || b == b' ' {
                b as char
            } else {
                '.'
            }
        })
        .collect();

    parse_reply(&body).map_err(|e| match e {
        // An error page from the web server, not the tracker: the status says more.
        AnnounceError::BadResponse(_) if !status.is_success() => {
            AnnounceError::BadResponse(format!("HTTP {}", status.as_u16()))
        }
        e => e,
    })
}

/// A transport error, without its URL: private trackers carry the user's
/// passkey in it, and this text reaches the logs and the event feed.
fn transport_error(e: reqwest::Error) -> AnnounceError {
    if e.is_timeout() {
        return AnnounceError::Timeout;
    }
    let e = e.without_url();
    let mut message = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    AnnounceError::Unreachable(message)
}

/// Decode a tracker response. A `failure reason` is a refusal; a `warning
/// message` rides along with an otherwise normal answer.
pub fn parse_reply(body: &[u8]) -> Result<Reply, AnnounceError> {
    let dict = match BencodeDecoder::new(body).decode() {
        Ok(BencodeValue::Dictionary(dict)) => dict,
        Ok(_) => return Err(AnnounceError::BadResponse(String::from("not a dictionary"))),
        Err(_) => return Err(AnnounceError::BadResponse(String::from("not bencode"))),
    };
    let text = |key: &[u8]| match dict.get(key) {
        Some(BencodeValue::ByteString(b)) => Some(String::from_utf8_lossy(b).into_owned()),
        _ => None,
    };
    if let Some(reason) = text(b"failure reason") {
        return Err(AnnounceError::Refused(reason));
    }
    let integer = |key: &[u8]| match dict.get(key) {
        Some(BencodeValue::Integer(n)) => Some(*n),
        _ => None,
    };

    // Many (esp. private) trackers diverge from the textbook integers: they
    // omit `incomplete` and only ship a `peers` list or blob, send counts as
    // strings, or put IPv6 peers in `peers6`. Leechers are the larger of the
    // declared count and the visible peers.
    let incomplete = count(dict.get(b"incomplete".as_ref()));
    let peers = count_peers(dict.get(b"peers".as_ref()), 6)
        .saturating_add(count_peers(dict.get(b"peers6".as_ref()), 18));
    let leechers = match incomplete {
        Some(n) => Some(n.max(peers)),
        None if peers > 0 => Some(peers),
        None => None,
    };
    Ok(Reply {
        interval: integer(b"interval").map(clamp_interval),
        min_interval: integer(b"min interval").map(clamp_interval),
        seeders: count(dict.get(b"complete".as_ref())),
        leechers,
        warning: text(b"warning message"),
    })
}

/// A peer count sent as an integer (the textbook form) or as a string of
/// digits (some non-conformant trackers).
fn count(v: Option<&BencodeValue>) -> Option<u64> {
    match v {
        Some(BencodeValue::Integer(n)) => Some((*n).max(0) as u64),
        Some(BencodeValue::ByteString(b)) => std::str::from_utf8(b)
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .map(|n| n.max(0) as u64),
        _ => None,
    }
}

/// Peers in a compact blob (`record_len` bytes each: 6 for IPv4, 18 for
/// IPv6) or a list of dictionaries.
fn count_peers(v: Option<&BencodeValue>, record_len: usize) -> u64 {
    match v {
        Some(BencodeValue::ByteString(b)) if b.len() % record_len == 0 => {
            (b.len() / record_len) as u64
        }
        Some(BencodeValue::List(list)) => list.len() as u64,
        _ => 0,
    }
}

/// The announce URL: the tracker URL plus the emulated client's query
/// template, filled in. The key is the client's, as 8 uppercase hex digits.
pub fn build_url(url: &str, request: &Request, client: &Client) -> String {
    let mut query = client.query.clone();
    // `event` must carry a value or be absent: an empty `event=` is rejected
    // by many trackers. Same for the IPv6 address, which Mirage never sends.
    for (token, value) in [("event", request.event.map(Event::as_str)), ("ipv6", None)] {
        let placeholder = format!("{token}={{{token}}}");
        match value {
            Some(v) => query = query.replace(&placeholder, &format!("{token}={v}")),
            None => {
                query = query
                    .replace(&format!("&{placeholder}"), "")
                    .replace(&format!("{placeholder}&"), "")
                    .replace(&placeholder, "");
            }
        }
    }
    let query = query
        .replace("{infohash}", &request.info_hash_urlencoded)
        .replace("{peerid}", &client.peer_id)
        .replace("{port}", &request.port.to_string())
        .replace("{uploaded}", &request.uploaded.to_string())
        .replace("{downloaded}", &request.downloaded.to_string())
        .replace("{left}", &request.left.to_string())
        .replace("{numwant}", &request.numwant.to_string())
        .replace("{key}", &format!("{:08X}", client.key));
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}{query}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(event: Option<Event>) -> Request {
        Request {
            info_hash: [0; 20],
            info_hash_urlencoded: String::from("%12%34"),
            downloaded: 10,
            left: 20,
            uploaded: 30,
            event,
            port: 6881,
            numwant: 80,
        }
    }

    fn client(query: &str) -> Client {
        let mut c = Client::default();
        c.query = query.to_string();
        c.peer_id = String::from("-TR4110-abcdefghijkl");
        c.key = 0x5D8B_A306;
        c
    }

    #[test]
    fn build_url_fills_the_template() {
        let c = client(crate::transmission::TR_QUERY);
        let url = build_url(
            "https://t.example/announce",
            &request(Some(Event::Started)),
            &c,
        );
        assert_eq!(
            url,
            "https://t.example/announce?info_hash=%12%34&peer_id=-TR4110-abcdefghijkl&port=6881\
             &uploaded=30&downloaded=10&left=20&numwant=80&key=5D8BA306&compact=1\
             &supportcrypto=1&event=started"
        );
        // A passkey already in the query string is kept, joined with `&`.
        let url = build_url("https://t.example/announce?passkey=x", &request(None), &c);
        assert!(url.starts_with("https://t.example/announce?passkey=x&info_hash="));
    }

    #[test]
    fn periodic_announces_omit_event_and_ipv6() {
        for query in [
            "uploaded={uploaded}&key={key}&event={event}&numwant={numwant}&compact=1",
            "event={event}&uploaded={uploaded}&ipv6={ipv6}&numwant={numwant}",
            "uploaded={uploaded}&numwant={numwant}&ipv6={ipv6}&event={event}",
        ] {
            let url = build_url("http://t.example/a", &request(None), &client(query));
            assert!(!url.contains("event") && !url.contains("ipv6"), "{url}");
            assert!(
                !url.contains("&&") && !url.contains("?&") && !url.ends_with('&'),
                "{url}"
            );
            assert!(url.contains("numwant=80"), "{url}");
        }
        let url = build_url(
            "http://t.example/a",
            &request(Some(Event::Stopped)),
            &client("event={event}&ipv6={ipv6}"),
        );
        assert!(url.ends_with("?event=stopped"), "{url}");
    }

    fn counts(body: &[u8]) -> (Option<u64>, Option<u64>) {
        let reply = parse_reply(body).expect("parses");
        (reply.seeders, reply.leechers)
    }

    #[test]
    fn leecher_parsing_is_robust_across_tracker_shapes() {
        // Textbook: complete + incomplete integers.
        assert_eq!(
            counts(b"d8:completei247e10:incompletei3e8:intervali1800ee"),
            (Some(247), Some(3))
        );
        // No incomplete, a compact blob of 3 IPv4 peers.
        let mut body = b"d8:intervali1800e5:peers18:".to_vec();
        body.extend_from_slice(&[0u8; 18]);
        body.push(b'e');
        assert_eq!(counts(&body), (None, Some(3)));
        // Peers as a list of dictionaries.
        let list = b"d8:completei247e5:peersld2:ip8:10.0.0.14:porti1eed2:ip8:10.0.0.24:porti2eeee";
        assert_eq!(counts(list), (Some(247), Some(2)));
        // Counts as strings.
        assert_eq!(
            counts(b"d8:complete3:24710:incomplete1:3e"),
            (Some(247), Some(3))
        );
        // IPv6 peers.
        let mut v6 = b"d8:completei247e5:peers0:6:peers618:".to_vec();
        v6.extend_from_slice(&[0u8; 18]);
        v6.push(b'e');
        assert_eq!(counts(&v6), (Some(247), Some(1)));
        // Declared incomplete wins when larger than the visible peers.
        let mut mix = b"d10:incompletei50e5:peers6:".to_vec();
        mix.extend_from_slice(&[0u8; 6]);
        mix.push(b'e');
        assert_eq!(counts(&mix), (None, Some(50)));
        // Nothing about peers at all: unknown, not zero.
        assert_eq!(counts(b"d8:intervali1800ee"), (None, None));
    }

    #[test]
    fn reply_fields_and_errors() {
        let reply =
            parse_reply(b"d8:intervali10e12:min intervali-5e15:warning message4:slowe").unwrap();
        assert_eq!(reply.interval, Some(super::super::MIN_INTERVAL));
        assert_eq!(reply.min_interval, Some(super::super::DEFAULT_INTERVAL));
        assert_eq!(reply.warning.as_deref(), Some("slow"));

        assert_eq!(
            parse_reply(b"d14:failure reason17:Torrent not founde"),
            Err(AnnounceError::Refused(String::from("Torrent not found")))
        );
        assert!(matches!(
            parse_reply(b"<html>"),
            Err(AnnounceError::BadResponse(_))
        ));
        assert!(matches!(
            parse_reply(b"li1ee"),
            Err(AnnounceError::BadResponse(_))
        ));
    }
}
