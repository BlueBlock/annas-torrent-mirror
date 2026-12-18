#![no_main]

use annas_torrent_mirror::metadata::dht::{decode_get_peers_response, parse_compact_nodes};
use annas_torrent_mirror::metadata::peers::{parse_compact_ipv4_peers, parse_http_announce_peers};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = parse_compact_ipv4_peers(data);
    let _ = parse_http_announce_peers(data);
    let _ = parse_compact_nodes(data);
    let _ = decode_get_peers_response(data, None);
    if data.len() >= 2 {
        let _ = decode_get_peers_response(data, Some([data[0], data[1]]));
    }
});
