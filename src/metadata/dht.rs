use std::collections::{HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tokio::time::timeout;

use crate::ingest::bencode::{self, BValue};

/// Default public BEP 5 DHT bootstrap routers used only when metadata fetching is explicitly
/// enabled and DHT fallback is not disabled (`--no-dht` / `ATM_DHT_ENABLE=false`).
pub const DEFAULT_DHT_BOOTSTRAP_NODES: &[&str] = &[
    "router.bittorrent.com:6881",
    "dht.transmissionbt.com:6881",
    "router.utorrent.com:6881",
];

const PER_QUERY_TIMEOUT: Duration = Duration::from_millis(1500);
const TOTAL_LOOKUP_BUDGET: Duration = Duration::from_secs(10);
const MAX_NODES_QUERIED: usize = 24;
const MAX_RESPONSE_BYTES: usize = 4096;

static DHT_TX_SEQ: AtomicU16 = AtomicU16::new(0x4A1B);

fn next_tx_id() -> [u8; 2] {
    DHT_TX_SEQ.fetch_add(1, Ordering::Relaxed).to_be_bytes()
}

/// Decoded outcome of a single BEP 5 KRPC `get_peers` response packet.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct GetPeersResponse {
    pub peers: Vec<SocketAddr>,
    pub nodes: Vec<([u8; 20], SocketAddr)>,
}

/// Derive a 20-byte DHT node ID deterministically from the caller's BitTorrent peer ID.
pub fn node_id_from_peer_id(peer_id: [u8; 20]) -> [u8; 20] {
    let mut id = peer_id;
    for (i, b) in id.iter_mut().enumerate() {
        *b ^= 0x5Au8.wrapping_add(i as u8);
    }
    id
}

/// XOR distance metric between a DHT node ID and a target 20-byte infohash.
pub fn xor_distance(a: &[u8; 20], b: &[u8; 20]) -> [u8; 20] {
    let mut out = [0u8; 20];
    for i in 0..20 {
        out[i] = a[i] ^ b[i];
    }
    out
}

/// Encode a BEP 5 KRPC `get_peers` query packet.
pub fn encode_get_peers_query(tx_id: [u8; 2], node_id: [u8; 20], info_hash: [u8; 20]) -> Vec<u8> {
    // Canonical sorted dict keys: "a", "q", "t", "y"
    let mut out = Vec::with_capacity(96);
    out.extend_from_slice(b"d1:ad2:id20:");
    out.extend_from_slice(&node_id);
    out.extend_from_slice(b"9:info_hash20:");
    out.extend_from_slice(&info_hash);
    out.extend_from_slice(b"e1:q9:get_peers1:t2:");
    out.extend_from_slice(&tx_id);
    out.extend_from_slice(b"1:y1:qe");
    out
}

/// Parse BEP 5 compact IPv4 node entries (each 26 bytes: 20-byte node ID + 4-byte IP + 2-byte port).
pub fn parse_compact_nodes(bytes: &[u8]) -> Vec<([u8; 20], SocketAddr)> {
    bytes
        .as_chunks::<26>()
        .0
        .iter()
        .filter_map(|chunk| {
            let mut id = [0u8; 20];
            id.copy_from_slice(&chunk[0..20]);
            let ip = Ipv4Addr::new(chunk[20], chunk[21], chunk[22], chunk[23]);
            let port = u16::from_be_bytes([chunk[24], chunk[25]]);
            if port == 0 || ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast() {
                return None;
            }
            Some((id, SocketAddr::new(IpAddr::V4(ip), port)))
        })
        .collect()
}

/// Decode a BEP 5 KRPC `get_peers` response packet, validating the expected transaction ID when provided.
pub fn decode_get_peers_response(
    data: &[u8],
    expected_tx: Option<[u8; 2]>,
) -> Option<GetPeersResponse> {
    let val = bencode::decode(data).ok()?;
    let dict = val.as_dict()?;

    let msg_type = dict.get(b"y".as_slice()).and_then(BValue::as_bytes)?;
    if msg_type != b"r" {
        return None;
    }

    if let Some(want_tx) = expected_tx {
        let got_tx = dict.get(b"t".as_slice()).and_then(BValue::as_bytes)?;
        if got_tx != want_tx {
            return None;
        }
    }

    let r = dict.get(b"r".as_slice()).and_then(BValue::as_dict)?;
    let mut out = GetPeersResponse::default();

    if let Some(values) = r.get(b"values".as_slice()).and_then(BValue::as_list) {
        for item in values {
            if let Some(compact) = item.as_bytes()
                && compact.len() == 6
            {
                let ip = Ipv4Addr::new(compact[0], compact[1], compact[2], compact[3]);
                let port = u16::from_be_bytes([compact[4], compact[5]]);
                if port != 0 && !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast() {
                    out.peers.push(SocketAddr::new(IpAddr::V4(ip), port));
                }
            }
        }
    }

    if let Some(nodes_bytes) = r.get(b"nodes".as_slice()).and_then(BValue::as_bytes) {
        out.nodes = parse_compact_nodes(nodes_bytes);
    }

    Some(out)
}

/// Resolve bootstrap `host:port` specs into IPv4 socket addresses.
async fn resolve_bootstrap_addrs(bootstrap_nodes: &[String]) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in bootstrap_nodes {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(addr) = trimmed.parse::<SocketAddr>() {
            if addr.is_ipv4() && addr.port() != 0 && seen.insert(addr) {
                out.push(addr);
            }
            continue;
        }
        if let Ok(Ok(resolved)) = timeout(PER_QUERY_TIMEOUT, tokio::net::lookup_host(trimmed)).await
        {
            for addr in resolved {
                if addr.is_ipv4() && addr.port() != 0 && seen.insert(addr) {
                    out.push(addr);
                    break;
                }
            }
        }
    }
    out
}

/// Perform a bounded iterative BEP 5 DHT `get_peers` lookup to discover swarm peers
/// when trackers are dead, missing, or return too few peers.
pub async fn find_peers(
    info_hash: [u8; 20],
    peer_id: [u8; 20],
    bootstrap_nodes: &[String],
    max_peers: usize,
) -> Vec<SocketAddr> {
    if max_peers == 0 || bootstrap_nodes.is_empty() {
        return Vec::new();
    }

    let seed_addrs = resolve_bootstrap_addrs(bootstrap_nodes).await;
    if seed_addrs.is_empty() {
        return Vec::new();
    }

    let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await else {
        return Vec::new();
    };

    let node_id = node_id_from_peer_id(peer_id);
    let deadline = Instant::now() + TOTAL_LOOKUP_BUDGET;

    let mut frontier: VecDeque<SocketAddr> = seed_addrs.into_iter().collect();
    let mut queried: HashSet<SocketAddr> = HashSet::new();
    let mut peer_seen: HashSet<SocketAddr> = HashSet::new();
    let mut peers = Vec::new();
    let mut buf = [0u8; MAX_RESPONSE_BYTES];

    while let Some(target) = frontier.pop_front() {
        if peers.len() >= max_peers || queried.len() >= MAX_NODES_QUERIED {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        if !queried.insert(target) {
            continue;
        }

        let tx = next_tx_id();
        let packet = encode_get_peers_query(tx, node_id, info_hash);
        if sock.send_to(&packet, target).await.is_err() {
            continue;
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        let recv_budget = remaining.min(PER_QUERY_TIMEOUT);
        if recv_budget.is_zero() {
            break;
        }

        let Ok(Ok((n, _src))) = timeout(recv_budget, sock.recv_from(&mut buf)).await else {
            continue;
        };

        let Some(resp) = decode_get_peers_response(&buf[..n], Some(tx)) else {
            continue;
        };

        for p in resp.peers {
            if peer_seen.insert(p) {
                peers.push(p);
                if peers.len() >= max_peers {
                    return peers;
                }
            }
        }

        let mut next_nodes = resp.nodes;
        next_nodes.sort_by_key(|(id, _)| xor_distance(id, &info_hash));
        for (_, addr) in next_nodes {
            if !queried.contains(&addr) && !frontier.contains(&addr) && frontier.len() < 64 {
                frontier.push_back(addr);
            }
        }
    }

    peers
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_compact_node(id: [u8; 20], ip: Ipv4Addr, port: u16) -> [u8; 26] {
        let mut out = [0u8; 26];
        out[0..20].copy_from_slice(&id);
        out[20..24].copy_from_slice(&ip.octets());
        out[24..26].copy_from_slice(&port.to_be_bytes());
        out
    }

    #[test]
    fn encodes_and_decodes_get_peers_packets() {
        let tx = [0x12, 0x34];
        let node_id = [0x11; 20];
        let info_hash = [0x22; 20];
        let pkt = encode_get_peers_query(tx, node_id, info_hash);
        let decoded = bencode::decode(&pkt).unwrap();
        let dict = decoded.as_dict().unwrap();
        assert_eq!(
            dict.get(b"q".as_slice()).unwrap().as_bytes().unwrap(),
            b"get_peers"
        );
        assert_eq!(dict.get(b"t".as_slice()).unwrap().as_bytes().unwrap(), &tx);
        assert_eq!(dict.get(b"y".as_slice()).unwrap().as_bytes().unwrap(), b"q");

        let mut raw = Vec::new();
        raw.extend_from_slice(b"d1:rd2:id20:");
        raw.extend_from_slice(&[0x33; 20]);
        raw.extend_from_slice(b"5:nodes26:");
        raw.extend_from_slice(&encode_compact_node(
            [0x44; 20],
            Ipv4Addr::new(127, 0, 0, 1),
            6882,
        ));
        raw.extend_from_slice(b"6:valuesl6:");
        raw.extend_from_slice(&[203, 0, 113, 7, 0x1A, 0xE1]);
        raw.extend_from_slice(b"ee1:t2:");
        raw.extend_from_slice(&tx);
        raw.extend_from_slice(b"1:y1:re");

        let resp = decode_get_peers_response(&raw, Some(tx)).unwrap();
        assert_eq!(
            resp.peers,
            vec!["203.0.113.7:6881".parse::<SocketAddr>().unwrap()]
        );
        assert_eq!(resp.nodes.len(), 1);
        assert_eq!(
            resp.nodes[0].1,
            "127.0.0.1:6882".parse::<SocketAddr>().unwrap()
        );
        assert!(decode_get_peers_response(&raw, Some([0x99, 0x99])).is_none());
    }

    #[test]
    fn skips_invalid_compact_nodes() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&encode_compact_node([1; 20], Ipv4Addr::UNSPECIFIED, 6881));
        buf.extend_from_slice(&encode_compact_node(
            [2; 20],
            Ipv4Addr::new(127, 0, 0, 1),
            0,
        ));
        buf.extend_from_slice(&encode_compact_node(
            [3; 20],
            Ipv4Addr::new(224, 0, 0, 1),
            6881,
        ));
        buf.extend_from_slice(&encode_compact_node(
            [4; 20],
            Ipv4Addr::new(198, 51, 100, 9),
            51413,
        ));

        let nodes = parse_compact_nodes(&buf);
        assert_eq!(nodes.len(), 1);
        assert_eq!(
            nodes[0].1,
            "198.51.100.9:51413".parse::<SocketAddr>().unwrap()
        );
    }

    #[tokio::test]
    async fn follows_iterative_dht_nodes_to_discover_peer() {
        let leaf = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let leaf_addr = leaf.local_addr().unwrap();
        let bootstrap = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let boot_addr = bootstrap.local_addr().unwrap();

        let target_hash = [0xAA; 20];

        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            let (n, caller) = bootstrap.recv_from(&mut buf).await.unwrap();
            let req = bencode::decode(&buf[..n]).unwrap();
            let tx = req
                .as_dict()
                .unwrap()
                .get(b"t".as_slice())
                .unwrap()
                .as_bytes()
                .unwrap();

            let mut resp = Vec::new();
            resp.extend_from_slice(b"d1:rd2:id20:");
            resp.extend_from_slice(&[0x10; 20]);
            resp.extend_from_slice(b"5:nodes26:");
            resp.extend_from_slice(&encode_compact_node(
                target_hash,
                Ipv4Addr::LOCALHOST,
                leaf_addr.port(),
            ));
            resp.extend_from_slice(b"e1:t2:");
            resp.extend_from_slice(tx);
            resp.extend_from_slice(b"1:y1:re");
            bootstrap.send_to(&resp, caller).await.unwrap();
        });

        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            let (n, caller) = leaf.recv_from(&mut buf).await.unwrap();
            let req = bencode::decode(&buf[..n]).unwrap();
            let tx = req
                .as_dict()
                .unwrap()
                .get(b"t".as_slice())
                .unwrap()
                .as_bytes()
                .unwrap();

            let mut resp = Vec::new();
            resp.extend_from_slice(b"d1:rd2:id20:");
            resp.extend_from_slice(&target_hash);
            resp.extend_from_slice(b"6:valuesl6:");
            resp.extend_from_slice(&[198, 51, 100, 42, 0x1A, 0xE9]); // 198.51.100.42:6889
            resp.extend_from_slice(b"ee1:t2:");
            resp.extend_from_slice(tx);
            resp.extend_from_slice(b"1:y1:re");
            leaf.send_to(&resp, caller).await.unwrap();
        });

        let found = find_peers(
            target_hash,
            *b"-AM0300-012345678901",
            &[boot_addr.to_string()],
            8,
        )
        .await;
        assert_eq!(
            found,
            vec!["198.51.100.42:6889".parse::<SocketAddr>().unwrap()]
        );
    }
}
