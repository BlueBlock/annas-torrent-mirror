use std::collections::BTreeMap;

use jiff::Timestamp;
use sha1::{Digest, Sha1};
use thiserror::Error;
use url::form_urlencoded;

use crate::models::Torrent;

const MAX_DEPTH: usize = 64;

#[derive(Debug, Error)]
pub enum BencodeError {
    #[error("unexpected end of input")]
    UnexpectedEof,
    #[error("invalid bencode syntax at byte {0}")]
    InvalidSyntax(usize),
    #[error("invalid integer at byte {0}")]
    InvalidInteger(usize),
    #[error("maximum nesting depth exceeded")]
    MaxDepthExceeded,
    #[error("missing required field: {0}")]
    MissingField(&'static str),
}

#[derive(Debug, Clone)]
pub enum BValue<'a> {
    Bytes(&'a [u8]),
    Int(i64),
    List(Vec<BValue<'a>>),
    Dict(BTreeMap<&'a [u8], BValue<'a>>),
}

impl<'a> BValue<'a> {
    pub fn as_dict(&self) -> Option<&BTreeMap<&'a [u8], BValue<'a>>> {
        match self {
            BValue::Dict(d) => Some(d),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[BValue<'a>]> {
        match self {
            BValue::List(l) => Some(l),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            BValue::Int(i) => Some(*i),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<String> {
        match self {
            BValue::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&'a [u8]> {
        match self {
            BValue::Bytes(b) => Some(b),
            _ => None,
        }
    }
}

struct Parser<'a> {
    data: &'a [u8],
    pos: usize,
    info_span: Option<(usize, usize)>,
}

impl<'a> Parser<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            info_span: None,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    fn parse_value(
        &mut self,
        depth: usize,
        capture_top_info: bool,
    ) -> Result<BValue<'a>, BencodeError> {
        if depth > MAX_DEPTH {
            return Err(BencodeError::MaxDepthExceeded);
        }
        let b = self.peek().ok_or(BencodeError::UnexpectedEof)?;
        match b {
            b'i' => self.parse_int(),
            b'l' => self.parse_list(depth),
            b'd' => self.parse_dict(depth, capture_top_info),
            b'0'..=b'9' => self.parse_bytes().map(BValue::Bytes),
            _ => Err(BencodeError::InvalidSyntax(self.pos)),
        }
    }

    fn parse_int(&mut self) -> Result<BValue<'a>, BencodeError> {
        let start = self.pos;
        self.pos += 1; // skip 'i'
        let end = self.data[self.pos..]
            .iter()
            .position(|&c| c == b'e')
            .map(|rel| self.pos + rel)
            .ok_or(BencodeError::UnexpectedEof)?;

        let num_str = std::str::from_utf8(&self.data[self.pos..end])
            .map_err(|_| BencodeError::InvalidInteger(start))?;
        let val = num_str
            .parse::<i64>()
            .map_err(|_| BencodeError::InvalidInteger(start))?;
        self.pos = end + 1;
        Ok(BValue::Int(val))
    }

    fn parse_bytes(&mut self) -> Result<&'a [u8], BencodeError> {
        let start = self.pos;
        let colon = self.data[self.pos..]
            .iter()
            .position(|&c| c == b':')
            .map(|rel| self.pos + rel)
            .ok_or(BencodeError::InvalidSyntax(start))?;

        let len_str = std::str::from_utf8(&self.data[self.pos..colon])
            .map_err(|_| BencodeError::InvalidInteger(start))?;
        let len = len_str
            .parse::<usize>()
            .map_err(|_| BencodeError::InvalidInteger(start))?;

        let content_start = colon + 1;
        let content_end = content_start
            .checked_add(len)
            .ok_or(BencodeError::InvalidInteger(start))?;
        if content_end > self.data.len() {
            return Err(BencodeError::UnexpectedEof);
        }
        self.pos = content_end;
        Ok(&self.data[content_start..content_end])
    }

    fn parse_list(&mut self, depth: usize) -> Result<BValue<'a>, BencodeError> {
        self.pos += 1; // skip 'l'
        let mut items = Vec::new();
        loop {
            match self.peek() {
                Some(b'e') => {
                    self.pos += 1;
                    return Ok(BValue::List(items));
                }
                Some(_) => items.push(self.parse_value(depth + 1, false)?),
                None => return Err(BencodeError::UnexpectedEof),
            }
        }
    }

    fn parse_dict(
        &mut self,
        depth: usize,
        capture_top_info: bool,
    ) -> Result<BValue<'a>, BencodeError> {
        self.pos += 1; // skip 'd'
        let mut map = BTreeMap::new();
        loop {
            match self.peek() {
                Some(b'e') => {
                    self.pos += 1;
                    return Ok(BValue::Dict(map));
                }
                Some(b'0'..=b'9') => {
                    let key = self.parse_bytes()?;
                    let val_start = self.pos;
                    let val = self.parse_value(depth + 1, false)?;
                    let val_end = self.pos;
                    if capture_top_info && key == b"info" {
                        self.info_span = Some((val_start, val_end));
                    }
                    map.insert(key, val);
                }
                Some(_) => return Err(BencodeError::InvalidSyntax(self.pos)),
                None => return Err(BencodeError::UnexpectedEof),
            }
        }
    }
}

/// Parse any bencoded byte slice into a `BValue` (reused by HTTP tracker scrape parser).
pub fn decode(data: &[u8]) -> Result<BValue<'_>, BencodeError> {
    let mut parser = Parser::new(data);
    parser.parse_value(0, false)
}

/// Parse one bencoded value from the beginning of `data` and return `(value, bytes_consumed)`.
/// Used by BEP 9 (`ut_metadata`) where a bencoded dictionary precedes raw piece bytes.
pub fn decode_prefix(data: &[u8]) -> Result<(BValue<'_>, usize), BencodeError> {
    let mut parser = Parser::new(data);
    let val = parser.parse_value(0, false)?;
    Ok((val, parser.pos))
}

fn push_bencode_bytes(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(bytes.len().to_string().as_bytes());
    buf.push(b':');
    buf.extend_from_slice(bytes);
}

/// Wrap raw bencoded `info` dictionary bytes into a canonical BEP 3 `.torrent` file,
/// preserving `info_bytes` verbatim so its SHA-1 infohash (`btih`) stays exact.
pub fn encode_torrent_from_info(
    info_bytes: &[u8],
    trackers: &[String],
) -> Result<Vec<u8>, BencodeError> {
    let (val, consumed) = decode_prefix(info_bytes)?;
    if consumed != info_bytes.len() || val.as_dict().is_none() {
        return Err(BencodeError::MissingField("info"));
    }

    let clean_trackers: Vec<&str> = trackers
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|t| {
            t.starts_with("udp://") || t.starts_with("http://") || t.starts_with("https://")
        })
        .collect();

    // Canonical BEP 3 root dictionary keys in lexicographic order:
    // "announce", "announce-list", "created by", "info"
    let mut out = Vec::with_capacity(info_bytes.len() + 256);
    out.push(b'd');
    if let Some(first) = clean_trackers.first() {
        push_bencode_bytes(&mut out, b"announce");
        push_bencode_bytes(&mut out, first.as_bytes());
    }
    if clean_trackers.len() > 1 {
        push_bencode_bytes(&mut out, b"announce-list");
        out.push(b'l');
        for tr in &clean_trackers {
            out.push(b'l');
            push_bencode_bytes(&mut out, tr.as_bytes());
            out.push(b'e');
        }
        out.push(b'e');
    }
    push_bencode_bytes(&mut out, b"created by");
    push_bencode_bytes(&mut out, b"AnnasTorrentMirror");
    push_bencode_bytes(&mut out, b"info");
    out.extend_from_slice(info_bytes);
    out.push(b'e');
    Ok(out)
}

/// Compute the lowercase 40-char SHA-1 BEP 3 infohash (`btih`) of raw `.torrent` bytes.
pub fn compute_infohash(bytes: &[u8]) -> Result<String, BencodeError> {
    let mut parser = Parser::new(bytes);
    let root = parser.parse_value(0, true)?;
    let root_dict = root.as_dict().ok_or(BencodeError::InvalidSyntax(0))?;
    let (info_start, info_end) = parser.info_span.ok_or(BencodeError::MissingField("info"))?;
    if root_dict
        .get(b"info".as_slice())
        .and_then(BValue::as_dict)
        .is_none()
    {
        return Err(BencodeError::MissingField("info"));
    }

    let mut hasher = Sha1::new();
    hasher.update(&bytes[info_start..info_end]);
    Ok(hex::encode(hasher.finalize()))
}

/// Parse a `.torrent` file and convert it directly into a canonical `Torrent` catalog entry.
pub fn parse_torrent_file(
    bytes: &[u8],
    fallback_display_name: &str,
    top_level_group: &str,
    group_name: &str,
    source: &str,
) -> Result<Torrent, BencodeError> {
    let mut parser = Parser::new(bytes);
    let root = parser.parse_value(0, true)?;
    let root_dict = root.as_dict().ok_or(BencodeError::InvalidSyntax(0))?;

    let (info_start, info_end) = parser.info_span.ok_or(BencodeError::MissingField("info"))?;
    let info_dict = root_dict
        .get(b"info".as_slice())
        .and_then(BValue::as_dict)
        .ok_or(BencodeError::MissingField("info"))?;

    // Compute exact BEP 3 SHA-1 infohash over raw bencoded `info` bytes.
    let mut hasher = Sha1::new();
    hasher.update(&bytes[info_start..info_end]);
    let btih = hex::encode(hasher.finalize());

    let display_name = info_dict
        .get(b"name.utf-8".as_slice())
        .or_else(|| info_dict.get(b"name".as_slice()))
        .and_then(BValue::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| fallback_display_name.to_string());

    let (data_size, num_files) =
        if let Some(files) = info_dict.get(b"files".as_slice()).and_then(BValue::as_list) {
            let mut total_size: i64 = 0;
            let mut count: i64 = 0;
            for f in files {
                if let Some(len) = f
                    .as_dict()
                    .and_then(|d| d.get(b"length".as_slice()))
                    .and_then(BValue::as_int)
                {
                    total_size = total_size.saturating_add(len.max(0));
                    count += 1;
                }
            }
            (total_size, count.max(1))
        } else {
            let len = info_dict
                .get(b"length".as_slice())
                .and_then(BValue::as_int)
                .unwrap_or(0)
                .max(0);
            (len, 1)
        };

    let mut trackers = Vec::new();
    if let Some(announce) = root_dict
        .get(b"announce".as_slice())
        .and_then(BValue::as_str)
    {
        push_unique_tracker(&mut trackers, &announce);
    }
    if let Some(tiers) = root_dict
        .get(b"announce-list".as_slice())
        .and_then(BValue::as_list)
    {
        for tier in tiers {
            if let Some(urls) = tier.as_list() {
                for u in urls {
                    if let Some(s) = u.as_str() {
                        push_unique_tracker(&mut trackers, &s);
                    }
                }
            }
        }
    }

    let added_date = root_dict
        .get(b"creation date".as_slice())
        .and_then(BValue::as_int)
        .and_then(|ts| Timestamp::from_second(ts).ok())
        .map(|dt| dt.strftime("%Y-%m-%d").to_string())
        .unwrap_or_else(|| Timestamp::now().strftime("%Y-%m-%d").to_string());

    let magnet_link = build_magnet_link(&btih, &display_name, &trackers);

    Ok(Torrent {
        url: String::new(),
        top_level_group_name: top_level_group.to_string(),
        group_name: group_name.to_string(),
        display_name,
        added_to_torrents_list_at: added_date,
        is_metadata: false,
        btih,
        magnet_link,
        torrent_size: bytes.len() as i64,
        num_files,
        data_size,
        aa_currently_seeding: false,
        obsolete: false,
        embargo: false,
        seeders: 0,
        prev_seeders: None,
        leechers: 0,
        completed: 0,
        stats_scraped_at: String::new(),
        partially_broken: false,
        source: source.to_string(),
        trackers,
    })
}

fn push_unique_tracker(out: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if (trimmed.starts_with("udp://")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://"))
        && !out.iter().any(|t| t == trimmed)
    {
        out.push(trimmed.to_string());
    }
}

pub fn build_magnet_link(btih: &str, display_name: &str, trackers: &[String]) -> String {
    let mut magnet = format!("magnet:?xt=urn:btih:{btih}");
    if !display_name.is_empty() {
        let encoded: String = form_urlencoded::byte_serialize(display_name.as_bytes()).collect();
        magnet.push_str("&dn=");
        magnet.push_str(&encoded);
    }
    for tr in trackers {
        let encoded: String = form_urlencoded::byte_serialize(tr.as_bytes()).collect();
        magnet.push_str("&tr=");
        magnet.push_str(&encoded);
    }
    magnet
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_file_torrent_and_hashes_info_dict() {
        // Minimal valid single-file torrent:
        // d8:announce39:udp://tracker.opentrackr.org:1337/announce13:creation datei1700000000e4:infod6:lengthi1048576e4:name12:sample.tar.z12:piece lengthi16384e6:pieces20:01234567890123456789ee
        let torrent_bytes = b"d8:announce42:udp://tracker.opentrackr.org:1337/announce13:creation datei1700000000e4:infod6:lengthi1048576e4:name12:sample.tar.z12:piece lengthi16384e6:pieces20:01234567890123456789ee";
        let t = parse_torrent_file(
            torrent_bytes,
            "fallback",
            "local_import",
            "community",
            "local-dir",
        )
        .unwrap();

        assert_eq!(t.btih.len(), 40);
        assert_eq!(t.display_name, "sample.tar.z");
        assert_eq!(t.data_size, 1_048_576);
        assert_eq!(t.num_files, 1);
        assert_eq!(t.added_to_torrents_list_at, "2023-11-14");
        assert_eq!(
            t.trackers,
            vec!["udp://tracker.opentrackr.org:1337/announce"]
        );
        assert!(
            t.magnet_link
                .starts_with(&format!("magnet:?xt=urn:btih:{}", t.btih))
        );
    }

    #[test]
    fn parses_multi_file_torrent() {
        let torrent_bytes = b"d4:infod5:filesld6:lengthi100e4:pathl5:a.txteed6:lengthi250e4:pathl5:b.txteee4:name7:archive12:piece lengthi16384e6:pieces20:01234567890123456789ee";
        let t = parse_torrent_file(torrent_bytes, "fb", "top", "grp", "src").unwrap();
        assert_eq!(t.display_name, "archive");
        assert_eq!(t.data_size, 350);
        assert_eq!(t.num_files, 2);
    }

    #[test]
    fn rejects_excessive_nesting() {
        let deep = vec![b'l'; 100];
        assert!(matches!(decode(&deep), Err(BencodeError::MaxDepthExceeded)));
    }
}
