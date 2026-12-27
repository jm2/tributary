#![no_main]

use libfuzzer_sys::fuzz_target;
use tributary::radio::playlist::{
    classify_content_type, parse_station_playlist, ParsedPlaylist, PlaylistFormat, MAX_ENTRIES,
    MAX_ENTRY_BYTES,
};

fuzz_target!(|data: &[u8]| {
    // Station playlist bodies arrive as raw bytes from any web server. The
    // parser sees them exactly as the resolver does, with every format hint
    // the resolver can pass, and must only accept within its bounds or refuse.
    for hint in [
        None,
        Some(PlaylistFormat::Pls),
        Some(PlaylistFormat::M3u),
        Some(PlaylistFormat::Xspf),
        Some(PlaylistFormat::Asx),
    ] {
        if let Ok(ParsedPlaylist::Entries(entries)) = parse_station_playlist(data, hint) {
            assert!(!entries.is_empty() && entries.len() <= MAX_ENTRIES);
            for entry in &entries {
                assert!(entry.len() <= MAX_ENTRY_BYTES);
                assert!(!entry.chars().any(char::is_control));
                let scheme = entry.split_once("://").map(|(scheme, _)| scheme);
                assert!(scheme.is_some_and(|scheme| {
                    scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
                }));
            }
        }
    }
    // The Content-Type classifier reads a server-controlled header.
    if let Ok(header) = std::str::from_utf8(data) {
        let _ = classify_content_type(Some(header));
    }
});
