use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::ingest::bencode::{self, BValue};
use crate::models::ScrapeResult;

const MAX_HTTP_BATCH: usize = 40;

/// Convert a tracker `/announce` URL into its BEP 48 `/scrape` URL.
pub fn announce_to_scrape_url(announce_url: &str) -> Option<String> {
    let idx = announce_url.rfind('/')?;
    let tail = &announce_url[idx + 1..];
    if !tail.starts_with("announce") {
        return None;
    }
    Some(format!(
        "{}/scrape{}",
        &announce_url[..idx],
        &tail["announce".len()..]
    ))
}

/// Percent-encode a raw 20-byte infohash for HTTP tracker query strings.
fn encode_binary_infohash(raw: &[u8; 20]) -> String {
    let mut s = String::with_capacity(60);
    for &b in raw {
        s.push_str(&format!("%{b:02x}"));
    }
    s
}

/// Scrape infohashes against an HTTP/HTTPS tracker using BEP 48.
pub async fn scrape_http_tracker(
    client: &reqwest::Client,
    announce_url: &str,
    infohashes: &[String],
) -> Result<HashMap<String, ScrapeResult>> {
    let Some(base_scrape_url) = announce_to_scrape_url(announce_url) else {
        bail!("HTTP tracker does not support BEP 48 scrape URL convention: {announce_url}");
    };

    let mut results = HashMap::new();
    for chunk in infohashes.chunks(MAX_HTTP_BATCH) {
        let mut params = Vec::with_capacity(chunk.len());
        for h in chunk {
            let mut raw = [0u8; 20];
            if hex::decode_to_slice(h, &mut raw).is_ok() {
                params.push(format!("info_hash={}", encode_binary_infohash(&raw)));
            }
        }
        if params.is_empty() {
            continue;
        }

        let sep = if base_scrape_url.contains('?') {
            '&'
        } else {
            '?'
        };
        let url = format!("{base_scrape_url}{sep}{}", params.join("&"));

        let resp = client
            .get(&url)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .with_context(|| format!("HTTP scrape GET {base_scrape_url}"))?;

        if !resp.status().is_success() {
            bail!("HTTP tracker returned {}", resp.status());
        }
        let body = resp.bytes().await?;
        let parsed = parse_http_scrape_body(&body)?;
        results.extend(parsed);
    }

    Ok(results)
}

pub fn parse_http_scrape_body(body: &[u8]) -> Result<HashMap<String, ScrapeResult>> {
    let root = bencode::decode(body).context("decoding HTTP tracker bencode response")?;
    let dict = root
        .as_dict()
        .ok_or_else(|| anyhow::anyhow!("HTTP tracker response is not a bencoded dict"))?;

    let Some(files) = dict.get(b"files".as_slice()).and_then(BValue::as_dict) else {
        return Ok(HashMap::new());
    };

    let mut out = HashMap::with_capacity(files.len());
    for (raw_hash, val) in files {
        if raw_hash.len() != 20 {
            continue;
        }
        let Some(entry) = val.as_dict() else {
            continue;
        };
        let seeders = entry
            .get(b"complete".as_slice())
            .and_then(BValue::as_int)
            .unwrap_or(0)
            .max(0);
        let leechers = entry
            .get(b"incomplete".as_slice())
            .and_then(BValue::as_int)
            .unwrap_or(0)
            .max(0);
        let completed = entry
            .get(b"downloaded".as_slice())
            .and_then(BValue::as_int)
            .unwrap_or(0)
            .max(0);

        out.insert(
            hex::encode(raw_hash),
            ScrapeResult {
                seeders,
                leechers,
                completed,
            },
        );
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_announce_to_scrape_url() {
        assert_eq!(
            announce_to_scrape_url("https://tracker.example.org/announce"),
            Some("https://tracker.example.org/scrape".to_string())
        );
        assert_eq!(
            announce_to_scrape_url("https://tracker.example.org/announce?passkey=abc"),
            Some("https://tracker.example.org/scrape?passkey=abc".to_string())
        );
        assert_eq!(
            announce_to_scrape_url("https://tracker.example.org/custom"),
            None
        );
    }

    #[test]
    fn parses_bencoded_http_scrape_response() {
        let mut payload = Vec::new();
        payload.extend_from_slice(b"d5:filesd20:");
        payload.extend_from_slice(&[0xab; 20]);
        payload.extend_from_slice(b"d8:completei9e10:downloadedi30e10:incompletei2eeee");

        let parsed = parse_http_scrape_body(&payload).unwrap();
        let key = "ab".repeat(20);
        assert_eq!(
            parsed[&key],
            ScrapeResult {
                seeders: 9,
                leechers: 2,
                completed: 30
            }
        );
    }
}
