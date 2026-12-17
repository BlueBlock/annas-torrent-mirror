use std::fmt::Write as _;

use anyhow::{Result, bail};

use crate::models::GeneratedTorrentEntry;

/// Render generated torrent entries as properly XML-escaped `<torrents>` XML.
pub fn to_xml(entries: &[GeneratedTorrentEntry]) -> String {
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<torrents>\n");
    for e in entries {
        out.push_str("  <torrent>\n");
        let _ = writeln!(out, "    <btih>{}</btih>", escape_xml(&e.btih));
        let _ = writeln!(
            out,
            "    <display_name>{}</display_name>",
            escape_xml(&e.display_name)
        );
        let _ = writeln!(out, "    <data_size>{}</data_size>", e.data_size);
        let _ = writeln!(out, "    <seeders>{}</seeders>", e.seeders);
        if let Some(m) = &e.magnet_link {
            let _ = writeln!(out, "    <magnet_link>{}</magnet_link>", escape_xml(m));
        }
        if let Some(u) = &e.torrent_url {
            let _ = writeln!(out, "    <torrent_url>{}</torrent_url>", escape_xml(u));
        }
        out.push_str("  </torrent>\n");
    }
    out.push_str("</torrents>\n");
    out
}

/// Render generated torrent entries as plain text (one link per line, blank line between entries).
pub fn to_txt(entries: &[GeneratedTorrentEntry]) -> String {
    let mut out = String::new();
    for e in entries {
        if let Some(m) = &e.magnet_link {
            out.push_str(m);
            out.push('\n');
        }
        if let Some(u) = &e.torrent_url {
            out.push_str(u);
            out.push('\n');
        }
        out.push('\n');
    }
    out
}

/// Serialize a value to JSON that is safe to embed inside an HTML `<script>` tag.
pub fn safe_json_for_script<T: serde::Serialize>(val: &T) -> String {
    let raw = serde_json::to_string(val).unwrap_or_else(|_| "[]".to_string());
    raw.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

/// Build an uncompressed (STORE, method 0) ZIP archive in memory from `(filename, bytes)` pairs.
/// Pure Rust with zero external crates — ideal for `.torrent` files whose SHA-1 piece hashes are
/// already incompressible.
pub fn build_stored_zip<'a, I>(entries: I) -> Result<Vec<u8>>
where
    I: IntoIterator<Item = (&'a str, &'a [u8])>,
{
    const LOCAL_HEADER_SIG: u32 = 0x0403_4b50;
    const CENTRAL_DIR_SIG: u32 = 0x0201_4b50;
    const EOCD_SIG: u32 = 0x0605_4b50;
    const VERSION_NEEDED: u16 = 20;
    const VERSION_MADE_BY: u16 = 0x0314; // Unix + ZIP 2.0
    const FLAG_UTF8: u16 = 0x0800;
    const METHOD_STORE: u16 = 0;
    const DOS_TIME: u16 = 0;
    const DOS_DATE: u16 = 0x0021; // 1980-01-01
    const EXT_ATTR_REGULAR_FILE: u32 = 0o100_644 << 16;

    struct CentralRecord {
        name: Vec<u8>,
        crc32: u32,
        size: u32,
        local_offset: u32,
    }

    let mut out = Vec::new();
    let mut records = Vec::new();

    for (name, data) in entries {
        if records.len() >= u16::MAX as usize {
            bail!("ZIP archive exceeds standard 65,535-entry limit");
        }
        let name_bytes = name.as_bytes();
        let name_len = u16::try_from(name_bytes.len())
            .map_err(|_| anyhow::anyhow!("ZIP filename too long"))?;
        let data_len =
            u32::try_from(data.len()).map_err(|_| anyhow::anyhow!("ZIP entry exceeds 4 GiB"))?;
        let local_offset = u32::try_from(out.len())
            .map_err(|_| anyhow::anyhow!("ZIP archive exceeds 4 GiB limit"))?;
        let crc = crc32_ieee(data);

        // Local file header (30 bytes + filename + file bytes)
        out.extend_from_slice(&LOCAL_HEADER_SIG.to_le_bytes());
        out.extend_from_slice(&VERSION_NEEDED.to_le_bytes());
        out.extend_from_slice(&FLAG_UTF8.to_le_bytes());
        out.extend_from_slice(&METHOD_STORE.to_le_bytes());
        out.extend_from_slice(&DOS_TIME.to_le_bytes());
        out.extend_from_slice(&DOS_DATE.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&data_len.to_le_bytes());
        out.extend_from_slice(&data_len.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        records.push(CentralRecord {
            name: name_bytes.to_vec(),
            crc32: crc,
            size: data_len,
            local_offset,
        });
    }

    let cd_offset =
        u32::try_from(out.len()).map_err(|_| anyhow::anyhow!("ZIP archive exceeds 4 GiB limit"))?;

    for rec in &records {
        let name_len = rec.name.len() as u16;
        out.extend_from_slice(&CENTRAL_DIR_SIG.to_le_bytes());
        out.extend_from_slice(&VERSION_MADE_BY.to_le_bytes());
        out.extend_from_slice(&VERSION_NEEDED.to_le_bytes());
        out.extend_from_slice(&FLAG_UTF8.to_le_bytes());
        out.extend_from_slice(&METHOD_STORE.to_le_bytes());
        out.extend_from_slice(&DOS_TIME.to_le_bytes());
        out.extend_from_slice(&DOS_DATE.to_le_bytes());
        out.extend_from_slice(&rec.crc32.to_le_bytes());
        out.extend_from_slice(&rec.size.to_le_bytes());
        out.extend_from_slice(&rec.size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(&0u16.to_le_bytes()); // comment len
        out.extend_from_slice(&0u16.to_le_bytes()); // disk number start
        out.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        out.extend_from_slice(&EXT_ATTR_REGULAR_FILE.to_le_bytes());
        out.extend_from_slice(&rec.local_offset.to_le_bytes());
        out.extend_from_slice(&rec.name);
    }

    let cd_size = u32::try_from(out.len() - cd_offset as usize)
        .map_err(|_| anyhow::anyhow!("ZIP central directory exceeds 4 GiB"))?;
    let entry_count = records.len() as u16;

    // End of central directory record (22 bytes)
    out.extend_from_slice(&EOCD_SIG.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
    out.extend_from_slice(&entry_count.to_le_bytes());
    out.extend_from_slice(&entry_count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len

    Ok(out)
}

/// Standard IEEE 802.3 CRC-32 used by ZIP archives.
pub fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn escape_xml(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_escapes_magnet_ampersands() {
        let entries = vec![GeneratedTorrentEntry {
            btih: "1111111111111111111111111111111111111111".into(),
            display_name: "a & b <c>".into(),
            data_size: 42,
            torrent_size: 512,
            seeders: 2,
            magnet_link: Some("magnet:?xt=urn:btih:1111&dn=test".into()),
            torrent_url: None,
        }];
        let xml = to_xml(&entries);
        assert!(xml.contains("<display_name>a &amp; b &lt;c&gt;</display_name>"));
        assert!(xml.contains("<magnet_link>magnet:?xt=urn:btih:1111&amp;dn=test</magnet_link>"));
    }

    #[test]
    fn script_json_neutralizes_closing_script_tag() {
        let s = safe_json_for_script(&"</script><img src=x>");
        assert!(!s.contains("</script>"));
        assert!(s.contains("\\u003c/script\\u003e"));
    }

    #[test]
    fn crc32_matches_standard_check_value() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn stored_zip_contains_valid_headers_and_payloads() {
        let payload_a = b"d4:infod4:name1:aee";
        let payload_b = b"123456789";
        let zip = build_stored_zip([
            ("a.torrent", payload_a.as_slice()),
            ("b.torrent", payload_b.as_slice()),
        ])
        .unwrap();

        assert_eq!(&zip[0..4], b"PK\x03\x04");
        // Verify EOCD signature at tail (22 bytes from end with empty comment).
        let eocd_start = zip.len() - 22;
        assert_eq!(&zip[eocd_start..eocd_start + 4], b"PK\x05\x06");
        let total_entries = u16::from_le_bytes([zip[eocd_start + 10], zip[eocd_start + 11]]);
        assert_eq!(total_entries, 2);
        // Verify both filenames and payloads appear intact.
        assert!(zip.windows(payload_a.len()).any(|w| w == payload_a));
        assert!(zip.windows(payload_b.len()).any(|w| w == payload_b));
        assert!(zip.windows(9).any(|w| w == b"a.torrent"));
        assert!(zip.windows(9).any(|w| w == b"b.torrent"));
    }
}
