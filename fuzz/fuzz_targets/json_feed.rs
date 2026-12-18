#![no_main]

use annas_torrent_mirror::ingest::json_feed::parse_json_feed;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = parse_json_feed(data, "fuzz");
});
