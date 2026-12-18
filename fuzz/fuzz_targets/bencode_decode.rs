#![no_main]

use annas_torrent_mirror::ingest::bencode::{
    compute_infohash, decode, decode_prefix, parse_torrent_file,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = decode(data);
    let _ = decode_prefix(data);
    let _ = compute_infohash(data);
    let _ = parse_torrent_file(data, "fuzz.torrent", "fuzz", "fuzz", "fuzz");
});
