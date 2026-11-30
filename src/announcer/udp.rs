//! UDP tracker announces (BEP 15).
// https://www.bittorrent.org/beps/bep_0015.html

use std::net::SocketAddr;
use std::time::Duration;

use fake_torrent_client::Client;
use tokio::net::UdpSocket;
use url::Url;

use super::{AnnounceError, Event, Outcome, Reply, Request, clamp_interval};
use crate::torrent::WireCapture;
use crate::utils::{format_bytes_u64, percent_decode};

const PROTOCOL_ID: u64 = 0x0417_2710_1980;
const ACTION_CONNECT: u32 = 0;
const ACTION_ANNOUNCE: u32 = 1;
const ACTION_ERROR: u32 = 3;
/// UDP loses packets: each step is sent, then sent again with a longer wait
/// (BEP 15 retransmits). Worst case for a dead tracker: 2 x 15 s.
const WAITS: [Duration; 2] = [Duration::from_secs(5), Duration::from_secs(10)];

pub async fn announce(url: &str, request: &Request, client: &Client) -> Outcome {
    let req = format!(
        "{url}  up:{} dl:{} left:{} event:{}",
        format_bytes_u64(request.uploaded),
        format_bytes_u64(request.downloaded),
        format_bytes_u64(request.left),
        request.event.map_or("none", Event::as_str),
    );
    match exchange(url, request, client).await {
        Ok((reply, peers)) => {
            let resp = format!(
                "interval:{} seeders:{} leechers:{} peers:{peers}",
                reply.interval.unwrap_or_default(),
                reply.seeders.unwrap_or_default(),
                reply.leechers.unwrap_or_default(),
            );
            Outcome {
                result: Ok(reply),
                wire: WireCapture {
                    proto: "UDP",
                    req,
                    status: String::from("OK"),
                    resp,
                },
            }
        }
        Err(e) => Outcome {
            wire: WireCapture {
                proto: "UDP",
                req,
                status: format!("error: {e}"),
                resp: String::new(),
            },
            result: Err(e),
        },
    }
}

/// Connect, then announce. Returns the reply and the number of peers listed.
async fn exchange(
    url: &str,
    request: &Request,
    client: &Client,
) -> Result<(Reply, usize), AnnounceError> {
    let addr = resolve(url).await?;
    let local = if addr.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(local).await.map_err(unreachable)?;
    // A connected socket only receives the tracker's datagrams.
    socket.connect(addr).await.map_err(unreachable)?;

    let tx = fastrand::u32(..);
    let response = transact(&socket, &connect_packet(tx), tx, 16).await?;
    if be_u32(&response[0..4]) != ACTION_CONNECT {
        return Err(AnnounceError::BadResponse(String::from(
            "not a connect response",
        )));
    }
    let connection_id = be_u64(&response[8..16]);

    let tx = fastrand::u32(..);
    let packet = announce_packet(connection_id, tx, request, client);
    let response = transact(&socket, &packet, tx, 20).await?;
    parse_announce(&response, if addr.is_ipv4() { 6 } else { 18 })
}

fn unreachable(e: std::io::Error) -> AnnounceError {
    AnnounceError::Unreachable(e.to_string())
}

/// Resolve the tracker, preferring IPv4 like most clients.
async fn resolve(url: &str) -> Result<SocketAddr, AnnounceError> {
    let invalid = || AnnounceError::Unreachable(String::from("invalid tracker URL"));
    let parsed = Url::parse(url).map_err(|_| invalid())?;
    let host = parsed.host_str().ok_or_else(invalid)?;
    let port = parsed.port().unwrap_or(80);
    let cannot_resolve =
        |why: String| AnnounceError::Unreachable(format!("cannot resolve {host}{why}"));
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.trim_matches(['[', ']']), port))
        .await
        .map_err(|e| cannot_resolve(format!(": {e}")))?
        .collect();
    addrs
        .iter()
        .find(|a| a.is_ipv4())
        .or_else(|| addrs.first())
        .copied()
        .ok_or_else(|| cannot_resolve(String::new()))
}

/// Send `packet` and wait for the answer carrying transaction id `tx`,
/// retransmitting once. Datagrams with another id are stale or forged, and
/// skipped. An error action from the tracker ends the exchange.
async fn transact(
    socket: &UdpSocket,
    packet: &[u8],
    tx: u32,
    min_len: usize,
) -> Result<Vec<u8>, AnnounceError> {
    let mut buf = [0u8; 2048];
    for wait in WAITS {
        socket.send(packet).await.map_err(unreachable)?;
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let n = match tokio::time::timeout_at(deadline, socket.recv(&mut buf)).await {
                Err(_) => break, // no answer in time: send again
                // ICMP "port unreachable" surfaces here: fail fast.
                Ok(Err(e)) => return Err(unreachable(e)),
                Ok(Ok(n)) => n,
            };
            if n < 8 || be_u32(&buf[4..8]) != tx {
                continue;
            }
            if be_u32(&buf[0..4]) == ACTION_ERROR {
                let reason = String::from_utf8_lossy(&buf[8..n]);
                return Err(AnnounceError::Refused(
                    reason.trim_end_matches('\0').to_string(),
                ));
            }
            if n < min_len {
                return Err(AnnounceError::BadResponse(String::from("too short")));
            }
            return Ok(buf[..n].to_vec());
        }
    }
    Err(AnnounceError::Timeout)
}

fn connect_packet(tx: u32) -> [u8; 16] {
    let mut p = [0u8; 16];
    p[0..8].copy_from_slice(&PROTOCOL_ID.to_be_bytes());
    p[8..12].copy_from_slice(&ACTION_CONNECT.to_be_bytes());
    p[12..16].copy_from_slice(&tx.to_be_bytes());
    p
}

fn announce_packet(connection_id: u64, tx: u32, request: &Request, client: &Client) -> [u8; 98] {
    // Client profiles keep the peer_id URL-encoded for HTTP; UDP sends the raw
    // 20 bytes.
    let mut peer_id = [0u8; 20];
    let raw = percent_decode(&client.peer_id);
    let n = raw.len().min(20);
    peer_id[..n].copy_from_slice(&raw[..n]);
    let event: u32 = match request.event {
        None => 0,
        Some(Event::Completed) => 1,
        Some(Event::Started) => 2,
        Some(Event::Stopped) => 3,
    };

    let mut p = [0u8; 98];
    p[0..8].copy_from_slice(&connection_id.to_be_bytes());
    p[8..12].copy_from_slice(&ACTION_ANNOUNCE.to_be_bytes());
    p[12..16].copy_from_slice(&tx.to_be_bytes());
    p[16..36].copy_from_slice(&request.info_hash);
    p[36..56].copy_from_slice(&peer_id);
    p[56..64].copy_from_slice(&request.downloaded.to_be_bytes());
    p[64..72].copy_from_slice(&request.left.to_be_bytes());
    p[72..80].copy_from_slice(&request.uploaded.to_be_bytes());
    p[80..84].copy_from_slice(&event.to_be_bytes());
    // 84..88: IP address, 0 = the sender's.
    p[88..92].copy_from_slice(&client.key.to_be_bytes());
    p[92..96].copy_from_slice(&i32::from(request.numwant).to_be_bytes());
    p[96..98].copy_from_slice(&request.port.to_be_bytes());
    p
}

/// Read an announce response. Only the counts matter; the peer list (6-byte
/// records over IPv4, 18 over IPv6) is counted, never parsed, so a list cut
/// short by the buffer is harmless.
fn parse_announce(response: &[u8], peer_len: usize) -> Result<(Reply, usize), AnnounceError> {
    if be_u32(&response[0..4]) != ACTION_ANNOUNCE {
        return Err(AnnounceError::BadResponse(String::from(
            "not an announce response",
        )));
    }
    let reply = Reply {
        interval: Some(clamp_interval(i64::from(be_u32(&response[8..12])))),
        min_interval: None,
        leechers: Some(u64::from(be_u32(&response[12..16]))),
        seeders: Some(u64::from(be_u32(&response[16..20]))),
        warning: None,
    };
    Ok((reply, (response.len() - 20) / peer_len))
}

fn be_u32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn be_u64(b: &[u8]) -> u64 {
    u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Request {
        Request {
            info_hash: [7u8; 20],
            info_hash_urlencoded: String::new(),
            downloaded: 1024,
            left: 2048,
            uploaded: 512,
            event: Some(Event::Started),
            port: 6881,
            numwant: 80,
        }
    }

    #[test]
    fn announce_packet_layout() {
        let mut client = Client::default();
        client.peer_id = String::from("-qB4420-%21a+bcdefghijk");
        client.key = 0xDEAD_BEEF;
        let p = announce_packet(0x0102_0304_0506_0708, 42, &request(), &client);
        assert_eq!(be_u64(&p[0..8]), 0x0102_0304_0506_0708);
        assert_eq!(be_u32(&p[8..12]), ACTION_ANNOUNCE);
        assert_eq!(be_u32(&p[12..16]), 42);
        assert_eq!(&p[16..36], &[7u8; 20]);
        // The URL-encoded peer_id goes out as raw bytes.
        assert_eq!(&p[36..56], b"-qB4420-!a bcdefghij");
        assert_eq!(be_u64(&p[56..64]), 1024);
        assert_eq!(be_u64(&p[64..72]), 2048);
        assert_eq!(be_u64(&p[72..80]), 512);
        assert_eq!(be_u32(&p[80..84]), 2); // started
        assert_eq!(be_u32(&p[88..92]), 0xDEAD_BEEF);
        assert_eq!(be_u32(&p[92..96]), 80);
        assert_eq!(u16::from_be_bytes([p[96], p[97]]), 6881);
    }

    #[test]
    fn connect_packet_layout() {
        let p = connect_packet(9);
        assert_eq!(be_u64(&p[0..8]), PROTOCOL_ID);
        assert_eq!(be_u32(&p[8..12]), ACTION_CONNECT);
        assert_eq!(be_u32(&p[12..16]), 9);
    }

    #[test]
    fn announce_response_counts_peers_by_family() {
        let mut r = Vec::new();
        r.extend_from_slice(&ACTION_ANNOUNCE.to_be_bytes());
        r.extend_from_slice(&5u32.to_be_bytes());
        r.extend_from_slice(&1800u32.to_be_bytes());
        r.extend_from_slice(&3u32.to_be_bytes()); // leechers
        r.extend_from_slice(&9u32.to_be_bytes()); // seeders
        r.extend_from_slice(&[0u8; 36]);
        let (reply, peers) = parse_announce(&r, 6).unwrap();
        assert_eq!(reply.interval, Some(1800));
        assert_eq!((reply.seeders, reply.leechers), (Some(9), Some(3)));
        assert_eq!(peers, 6);
        assert_eq!(parse_announce(&r, 18).unwrap().1, 2);
        // A 0 interval is clamped, never used as is.
        r[8..12].copy_from_slice(&0u32.to_be_bytes());
        assert_eq!(
            parse_announce(&r, 6).unwrap().0.interval,
            Some(super::super::DEFAULT_INTERVAL)
        );
    }

    #[tokio::test]
    async fn exchange_with_a_local_tracker() {
        // A minimal BEP 15 tracker on loopback: answers connect, drops the
        // first announce (UDP loss), then answers the retransmission, after a
        // stray datagram with a wrong transaction id.
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let mut announces = 0;
            loop {
                let (n, from) = server.recv_from(&mut buf).await.unwrap();
                let tx = &buf[12..16];
                if n == 16 {
                    let mut r = ACTION_CONNECT.to_be_bytes().to_vec();
                    r.extend_from_slice(tx);
                    r.extend_from_slice(&77u64.to_be_bytes());
                    server.send_to(&r, from).await.unwrap();
                } else {
                    announces += 1;
                    if announces == 1 {
                        continue;
                    }
                    let mut stray = ACTION_ANNOUNCE.to_be_bytes().to_vec();
                    stray.extend_from_slice(&[0xFF; 16]);
                    server.send_to(&stray, from).await.unwrap();
                    assert_eq!(be_u64(&buf[0..8]), 77, "connection id echoed");
                    let mut r = ACTION_ANNOUNCE.to_be_bytes().to_vec();
                    r.extend_from_slice(tx);
                    for v in [900u32, 4, 12] {
                        r.extend_from_slice(&v.to_be_bytes());
                    }
                    server.send_to(&r, from).await.unwrap();
                }
            }
        });
        let mut client = Client::default();
        client.peer_id = String::from("-TR4110-abcdefghijkl");
        let url = format!("udp://{addr}/announce");
        let outcome = announce(&url, &request(), &client).await;
        let reply = outcome.result.expect("announce answered");
        assert_eq!(reply.interval, Some(900));
        assert_eq!((reply.seeders, reply.leechers), (Some(12), Some(4)));
        assert_eq!(outcome.wire.status, "OK");
    }

    #[tokio::test]
    async fn a_refusal_is_reported_as_such() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            loop {
                let (n, from) = server.recv_from(&mut buf).await.unwrap();
                let tx = buf[12..16].to_vec();
                let reply = if n == 16 {
                    let mut r = ACTION_CONNECT.to_be_bytes().to_vec();
                    r.extend_from_slice(&tx);
                    r.extend_from_slice(&1u64.to_be_bytes());
                    r
                } else {
                    let mut r = ACTION_ERROR.to_be_bytes().to_vec();
                    r.extend_from_slice(&tx);
                    r.extend_from_slice(b"unregistered torrent\0");
                    r
                };
                server.send_to(&reply, from).await.unwrap();
            }
        });
        let outcome = announce(
            &format!("udp://{addr}/announce"),
            &request(),
            &Client::default(),
        )
        .await;
        assert_eq!(
            outcome.result,
            Err(AnnounceError::Refused(String::from("unregistered torrent")))
        );
        assert!(outcome.wire.status.starts_with("error: refused"));
    }

    #[tokio::test]
    async fn a_closed_port_fails_fast() {
        // Nothing listens there: the ICMP refusal ends the exchange at once
        // (Linux and macOS), well before the 15 s of timeouts.
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        drop(socket);
        let started = std::time::Instant::now();
        let outcome = announce(
            &format!("udp://{addr}/announce"),
            &request(),
            &Client::default(),
        )
        .await;
        assert!(outcome.result.is_err());
        assert!(
            started.elapsed() < Duration::from_secs(14),
            "{:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn resolve_parses_host_and_port() {
        let addr = resolve("udp://127.0.0.1:6969/announce").await.unwrap();
        assert_eq!(addr.port(), 6969);
        assert_eq!(resolve("udp://[::1]/announce").await.unwrap().port(), 80);
        assert!(resolve("not a url").await.is_err());
    }
}
