use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::net::UdpSocket;
use tokio::time::timeout;
use url::Url;

use crate::ingest::bencode::{self, BValue};

const PROTOCOL_ID: u64 = 0x417_2710_1980;
const ACTION_CONNECT: u32 = 0;
const ACTION_ANNOUNCE: u32 = 1;
const UDP_TIMEOUT: Duration = Duration::from_secs(5);
const HTTP_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_HTTP_BODY_BYTES: usize = 512 * 1024;

static TX_SEQ: AtomicU32 = AtomicU32::new(0x2A4F_81C3);

fn next_tx_id() -> u32 {
    TX_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Percent-encode raw bytes (20-byte info_hash / peer_id) for BEP 3 HTTP tracker announce queries.
pub fn percent_encode_raw(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 3);
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{b:02X}"));
        }
    }
    out
}

/// Discover unique swarm peers across UDP and HTTP/HTTPS trackers for a single 20-byte infohash.
pub async fn discover_peers(
    http_client: &reqwest::Client,
    info_hash: [u8; 20],
    trackers: &[String],
    peer_id: [u8; 20],
    max_peers: usize,
) -> Vec<SocketAddr> {
    let mut seen = HashSet::new();
    let mut peers = Vec::new();

    for tracker in trackers.iter().take(6) {
        if peers.len() >= max_peers {
            break;
        }
        let found = if tracker.starts_with("udp://") {
            announce_udp(tracker, info_hash, peer_id, 30)
                .await
                .unwrap_or_default()
        } else if tracker.starts_with("http://") || tracker.starts_with("https://") {
            announce_http(http_client, tracker, info_hash, peer_id, 30)
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        for addr in found {
            if addr.port() == 0 || addr.ip().is_unspecified() {
                continue;
            }
            if seen.insert(addr) {
                peers.push(addr);
                if peers.len() >= max_peers {
                    break;
                }
            }
        }
    }

    peers
}

/// Perform a BEP 15 UDP tracker connect + announce to retrieve compact IPv4 peers.
pub async fn announce_udp(
    tracker_url: &str,
    info_hash: [u8; 20],
    peer_id: [u8; 20],
    num_want: i32,
) -> Result<Vec<SocketAddr>> {
    let parsed = Url::parse(tracker_url).context("parsing UDP tracker URL")?;
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("UDP tracker missing host"))?;
    let port = parsed.port().unwrap_or(80);

    let remote_addr = timeout(UDP_TIMEOUT, tokio::net::lookup_host((host, port)))
        .await
        .context("DNS lookup timeout")??
        .find(SocketAddr::is_ipv4)
        .ok_or_else(|| anyhow::anyhow!("no IPv4 address for UDP tracker {host}:{port}"))?;

    let sock = UdpSocket::bind("0.0.0.0:0")
        .await
        .context("binding UDP socket")?;
    sock.connect(remote_addr)
        .await
        .context("connecting UDP socket")?;

    // 1. BEP 15 Connect
    let tx_connect = next_tx_id();
    let mut connect_req = [0u8; 16];
    connect_req[0..8].copy_from_slice(&PROTOCOL_ID.to_be_bytes());
    connect_req[8..12].copy_from_slice(&ACTION_CONNECT.to_be_bytes());
    connect_req[12..16].copy_from_slice(&tx_connect.to_be_bytes());

    timeout(UDP_TIMEOUT, sock.send(&connect_req))
        .await
        .context("UDP connect send timeout")??;

    let mut connect_resp = [0u8; 64];
    let n = timeout(UDP_TIMEOUT, sock.recv(&mut connect_resp))
        .await
        .context("UDP connect recv timeout")??;
    if n < 16 {
        bail!("short UDP connect response ({n} bytes)");
    }
    let resp_action = u32::from_be_bytes(connect_resp[0..4].try_into().unwrap());
    let resp_tx = u32::from_be_bytes(connect_resp[4..8].try_into().unwrap());
    if resp_action != ACTION_CONNECT || resp_tx != tx_connect {
        bail!("mismatched UDP connect response (action={resp_action})");
    }
    let conn_id = u64::from_be_bytes(connect_resp[8..16].try_into().unwrap());

    // 2. BEP 15 Announce (98 bytes)
    let tx_announce = next_tx_id();
    let key = next_tx_id();
    let mut req = [0u8; 98];
    req[0..8].copy_from_slice(&conn_id.to_be_bytes());
    req[8..12].copy_from_slice(&ACTION_ANNOUNCE.to_be_bytes());
    req[12..16].copy_from_slice(&tx_announce.to_be_bytes());
    req[16..36].copy_from_slice(&info_hash);
    req[36..56].copy_from_slice(&peer_id);
    req[56..64].copy_from_slice(&0u64.to_be_bytes()); // downloaded
    req[64..72].copy_from_slice(&1u64.to_be_bytes()); // left (non-zero so tracker returns seeders)
    req[72..80].copy_from_slice(&0u64.to_be_bytes()); // uploaded
    req[80..84].copy_from_slice(&0u32.to_be_bytes()); // event = none
    req[84..88].copy_from_slice(&0u32.to_be_bytes()); // IP = default
    req[88..92].copy_from_slice(&key.to_be_bytes());
    req[92..96].copy_from_slice(&num_want.to_be_bytes());
    req[96..98].copy_from_slice(&6881u16.to_be_bytes()); // port

    timeout(UDP_TIMEOUT, sock.send(&req))
        .await
        .context("UDP announce send timeout")??;

    let mut buf = vec![0u8; 4096];
    let n = timeout(UDP_TIMEOUT, sock.recv(&mut buf))
        .await
        .context("UDP announce recv timeout")??;
    if n < 20 {
        bail!("short UDP announce response ({n} bytes)");
    }
    let resp_action = u32::from_be_bytes(buf[0..4].try_into().unwrap());
    let resp_tx = u32::from_be_bytes(buf[4..8].try_into().unwrap());
    if resp_action != ACTION_ANNOUNCE || resp_tx != tx_announce {
        bail!("mismatched UDP announce response (action={resp_action})");
    }

    Ok(parse_compact_ipv4_peers(&buf[20..n]))
}

/// Perform a BEP 3 / BEP 23 HTTP/HTTPS tracker announce and parse compact or dictionary peers.
pub async fn announce_http(
    client: &reqwest::Client,
    tracker_url: &str,
    info_hash: [u8; 20],
    peer_id: [u8; 20],
    num_want: u32,
) -> Result<Vec<SocketAddr>> {
    let sep = if tracker_url.contains('?') { '&' } else { '?' };
    let url = format!(
        "{tracker_url}{sep}info_hash={}&peer_id={}&port=6881&uploaded=0&downloaded=0&left=1&compact=1&numwant={num_want}",
        percent_encode_raw(&info_hash),
        percent_encode_raw(&peer_id),
    );

    let resp = timeout(HTTP_TIMEOUT, client.get(&url).send())
        .await
        .context("HTTP announce timeout")??;
    if !resp.status().is_success() {
        bail!("HTTP announce status {}", resp.status());
    }
    let body = timeout(HTTP_TIMEOUT, resp.bytes())
        .await
        .context("HTTP announce body timeout")??;
    if body.len() > MAX_HTTP_BODY_BYTES {
        bail!("HTTP announce response exceeded cap");
    }

    parse_http_announce_peers(&body)
}

pub fn parse_compact_ipv4_peers(bytes: &[u8]) -> Vec<SocketAddr> {
    bytes
        .as_chunks::<6>()
        .0
        .iter()
        .map(|chunk| {
            let ip = Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
            let port = u16::from_be_bytes([chunk[4], chunk[5]]);
            SocketAddr::new(IpAddr::V4(ip), port)
        })
        .collect()
}

pub fn parse_http_announce_peers(body: &[u8]) -> Result<Vec<SocketAddr>> {
    let val = bencode::decode(body).context("decoding HTTP announce bencode")?;
    let dict = val
        .as_dict()
        .ok_or_else(|| anyhow::anyhow!("HTTP announce response is not a bencode dict"))?;

    let Some(peers_val) = dict.get(b"peers".as_slice()) else {
        return Ok(Vec::new());
    };

    match peers_val {
        BValue::Bytes(compact) => Ok(parse_compact_ipv4_peers(compact)),
        BValue::List(items) => {
            let mut out = Vec::new();
            for item in items {
                let Some(pd) = item.as_dict() else {
                    continue;
                };
                let ip_str = pd.get(b"ip".as_slice()).and_then(BValue::as_str);
                let port = pd
                    .get(b"port".as_slice())
                    .and_then(BValue::as_int)
                    .and_then(|p| u16::try_from(p).ok());
                if let (Some(ip_s), Some(port)) = (ip_str, port)
                    && let Ok(ip) = ip_s.parse::<IpAddr>()
                {
                    out.push(SocketAddr::new(ip, port));
                }
            }
            Ok(out)
        }
        _ => Ok(Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_compact_and_dict_http_peers() {
        let compact =
            b"d8:intervali1800e5:peers12:\x7f\x00\x00\x01\x1a\xe1\xc0\xa8\x01\x02\x1f\x90e";
        let peers = parse_http_announce_peers(compact).unwrap();
        assert_eq!(
            peers,
            vec![
                "127.0.0.1:6881".parse::<SocketAddr>().unwrap(),
                "192.168.1.2:8080".parse::<SocketAddr>().unwrap(),
            ]
        );

        let dict_peers = b"d5:peersld2:ip9:127.0.0.14:porti51413eeee";
        let parsed = parse_http_announce_peers(dict_peers).unwrap();
        assert_eq!(
            parsed,
            vec!["127.0.0.1:51413".parse::<SocketAddr>().unwrap()]
        );
    }

    #[tokio::test]
    async fn announces_against_mock_udp_tracker() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();

        tokio::spawn(async move {
            let mut buf = [0u8; 256];
            // 1. Connect
            let (n, peer) = server.recv_from(&mut buf).await.unwrap();
            assert_eq!(n, 16);
            let tx = &buf[12..16];
            let mut resp = [0u8; 16];
            resp[0..4].copy_from_slice(&0u32.to_be_bytes());
            resp[4..8].copy_from_slice(tx);
            resp[8..16].copy_from_slice(&0x1122_3344_5566_7788u64.to_be_bytes());
            server.send_to(&resp, peer).await.unwrap();

            // 2. Announce
            let (n, peer) = server.recv_from(&mut buf).await.unwrap();
            assert_eq!(n, 98);
            let tx = &buf[12..16];
            let mut resp = Vec::new();
            resp.extend_from_slice(&1u32.to_be_bytes());
            resp.extend_from_slice(tx);
            resp.extend_from_slice(&1800u32.to_be_bytes()); // interval
            resp.extend_from_slice(&1u32.to_be_bytes()); // leechers
            resp.extend_from_slice(&5u32.to_be_bytes()); // seeders
            resp.extend_from_slice(&[203, 0, 113, 10, 0x1A, 0xE1]); // 203.0.113.10:6881
            server.send_to(&resp, peer).await.unwrap();
        });

        let url = format!("udp://{addr}/announce");
        let peers = announce_udp(&url, [0xAB; 20], *b"-AM0200-012345678901", 10)
            .await
            .unwrap();
        assert_eq!(
            peers,
            vec!["203.0.113.10:6881".parse::<SocketAddr>().unwrap()]
        );
    }
}
