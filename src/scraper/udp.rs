use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::net::{UdpSocket, lookup_host};
use tokio::time::timeout;
use url::Url;

use crate::models::ScrapeResult;

const PROTOCOL_ID: u64 = 0x417_2710_1980;
const ACTION_CONNECT: u32 = 0;
const ACTION_SCRAPE: u32 = 2;
const ACTION_ERROR: u32 = 3;
const MAX_BATCH: usize = 50;
const IO_TIMEOUT: Duration = Duration::from_secs(6);

static TX_COUNTER: AtomicU32 = AtomicU32::new(0x1337_0001);

fn next_tx_id() -> u32 {
    TX_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// Scrape a list of 40-char hex infohashes against a `udp://host:port[/announce]` tracker (BEP 15).
pub async fn scrape_udp_tracker(
    tracker_url: &str,
    infohashes: &[String],
) -> Result<HashMap<String, ScrapeResult>> {
    if infohashes.is_empty() {
        return Ok(HashMap::new());
    }

    let parsed = Url::parse(tracker_url)
        .with_context(|| format!("parsing UDP tracker URL {tracker_url}"))?;
    if parsed.scheme() != "udp" {
        bail!("not a udp:// tracker URL: {tracker_url}");
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("missing host in UDP tracker URL: {tracker_url}"))?;
    let port = parsed.port().unwrap_or(80);

    let addr = resolve_first_addr(host, port).await?;
    scrape_udp_addr(addr, infohashes).await
}

/// Scrape a resolved UDP tracker socket address directly (also used by unit tests).
pub async fn scrape_udp_addr(
    addr: SocketAddr,
    infohashes: &[String],
) -> Result<HashMap<String, ScrapeResult>> {
    let bind_addr = if addr.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let socket = UdpSocket::bind(bind_addr).await?;
    socket.connect(addr).await?;

    let connection_id = udp_connect(&socket).await?;
    let mut results = HashMap::with_capacity(infohashes.len());

    for chunk in infohashes.chunks(MAX_BATCH) {
        let mut decoded_hashes: Vec<(&String, [u8; 20])> = Vec::with_capacity(chunk.len());
        for h in chunk {
            let mut raw = [0u8; 20];
            if hex::decode_to_slice(h, &mut raw).is_ok() {
                decoded_hashes.push((h, raw));
            }
        }
        if decoded_hashes.is_empty() {
            continue;
        }

        let tx_id = next_tx_id();
        let mut req = Vec::with_capacity(16 + decoded_hashes.len() * 20);
        req.extend_from_slice(&connection_id.to_be_bytes());
        req.extend_from_slice(&ACTION_SCRAPE.to_be_bytes());
        req.extend_from_slice(&tx_id.to_be_bytes());
        for (_, raw) in &decoded_hashes {
            req.extend_from_slice(raw);
        }

        timeout(IO_TIMEOUT, socket.send(&req))
            .await
            .context("UDP scrape send timed out")??;

        let mut buf = vec![0u8; 8 + decoded_hashes.len() * 12 + 64];
        let n = timeout(IO_TIMEOUT, socket.recv(&mut buf))
            .await
            .context("UDP scrape recv timed out")??;

        if n < 8 {
            bail!("short UDP scrape response ({n} bytes)");
        }
        let resp_action = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let resp_tx = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
        if resp_tx != tx_id {
            bail!("UDP scrape transaction ID mismatch");
        }
        if resp_action == ACTION_ERROR {
            let msg = String::from_utf8_lossy(&buf[8..n]);
            bail!("UDP tracker error: {msg}");
        }
        if resp_action != ACTION_SCRAPE {
            bail!("unexpected UDP scrape action: {resp_action}");
        }

        let payload = &buf[8..n];
        for (idx, (btih, _)) in decoded_hashes.iter().enumerate() {
            let offset = idx * 12;
            if offset + 12 > payload.len() {
                break;
            }
            // BEP 15 order: seeders (i32), completed (i32), leechers (i32).
            let seeders = i32::from_be_bytes([
                payload[offset],
                payload[offset + 1],
                payload[offset + 2],
                payload[offset + 3],
            ])
            .max(0) as i64;
            let completed = i32::from_be_bytes([
                payload[offset + 4],
                payload[offset + 5],
                payload[offset + 6],
                payload[offset + 7],
            ])
            .max(0) as i64;
            let leechers = i32::from_be_bytes([
                payload[offset + 8],
                payload[offset + 9],
                payload[offset + 10],
                payload[offset + 11],
            ])
            .max(0) as i64;

            results.insert(
                (*btih).clone(),
                ScrapeResult {
                    seeders,
                    leechers,
                    completed,
                },
            );
        }
    }

    Ok(results)
}

async fn udp_connect(socket: &UdpSocket) -> Result<u64> {
    let tx_id = next_tx_id();
    let mut req = [0u8; 16];
    req[0..8].copy_from_slice(&PROTOCOL_ID.to_be_bytes());
    req[8..12].copy_from_slice(&ACTION_CONNECT.to_be_bytes());
    req[12..16].copy_from_slice(&tx_id.to_be_bytes());

    timeout(IO_TIMEOUT, socket.send(&req))
        .await
        .context("UDP connect send timed out")??;

    let mut resp = [0u8; 32];
    let n = timeout(IO_TIMEOUT, socket.recv(&mut resp))
        .await
        .context("UDP connect recv timed out")??;
    if n < 16 {
        bail!("short UDP connect response ({n} bytes)");
    }
    let action = u32::from_be_bytes([resp[0], resp[1], resp[2], resp[3]]);
    let resp_tx = u32::from_be_bytes([resp[4], resp[5], resp[6], resp[7]]);
    if action != ACTION_CONNECT || resp_tx != tx_id {
        bail!("invalid UDP connect response (action={action})");
    }
    Ok(u64::from_be_bytes([
        resp[8], resp[9], resp[10], resp[11], resp[12], resp[13], resp[14], resp[15],
    ]))
}

async fn resolve_first_addr(host: &str, port: u16) -> Result<SocketAddr> {
    let mut addrs = timeout(IO_TIMEOUT, lookup_host((host, port)))
        .await
        .context("DNS lookup timed out")??;
    addrs
        .next()
        .ok_or_else(|| anyhow::anyhow!("no DNS addresses found for {host}:{port}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scrapes_mock_bep15_udp_tracker() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();

        let handle = tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            // 1. Handle connect
            let (n, peer) = server.recv_from(&mut buf).await.unwrap();
            assert_eq!(n, 16);
            let tx_id = &buf[12..16];
            let mut conn_resp = [0u8; 16];
            conn_resp[0..4].copy_from_slice(&0u32.to_be_bytes());
            conn_resp[4..8].copy_from_slice(tx_id);
            conn_resp[8..16].copy_from_slice(&0xDEAD_BEEF_CAFE_BABEu64.to_be_bytes());
            server.send_to(&conn_resp, peer).await.unwrap();

            // 2. Handle scrape for 2 infohashes
            let (n, peer) = server.recv_from(&mut buf).await.unwrap();
            assert_eq!(n, 16 + 40);
            let tx_id = &buf[12..16];
            let mut scrape_resp = Vec::new();
            scrape_resp.extend_from_slice(&2u32.to_be_bytes());
            scrape_resp.extend_from_slice(tx_id);
            // Hash 1: seeders=12, completed=45, leechers=3
            scrape_resp.extend_from_slice(&12i32.to_be_bytes());
            scrape_resp.extend_from_slice(&45i32.to_be_bytes());
            scrape_resp.extend_from_slice(&3i32.to_be_bytes());
            // Hash 2: seeders=1, completed=2, leechers=0
            scrape_resp.extend_from_slice(&1i32.to_be_bytes());
            scrape_resp.extend_from_slice(&2i32.to_be_bytes());
            scrape_resp.extend_from_slice(&0i32.to_be_bytes());
            server.send_to(&scrape_resp, peer).await.unwrap();
        });

        let hashes = vec![
            "1111111111111111111111111111111111111111".to_string(),
            "2222222222222222222222222222222222222222".to_string(),
        ];
        let results = scrape_udp_addr(addr, &hashes).await.unwrap();
        handle.await.unwrap();

        assert_eq!(
            results[&hashes[0]],
            ScrapeResult {
                seeders: 12,
                leechers: 3,
                completed: 45
            }
        );
        assert_eq!(
            results[&hashes[1]],
            ScrapeResult {
                seeders: 1,
                leechers: 0,
                completed: 2
            }
        );
    }
}
