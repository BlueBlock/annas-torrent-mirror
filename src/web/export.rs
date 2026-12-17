use std::fmt::Write as _;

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
}
