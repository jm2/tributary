//! Hardened parser for internet-radio station playlists.
//!
//! A station's "Listen" link is often a small playlist file (`.pls`, `.m3u`,
//! `.m3u8`, `.xspf` or `.asx`) that names the real stream instead of being
//! the stream. [`parse_station_playlist`] turns the bytes of such a file into
//! candidate stream locators.
//!
//! The parser is a pure function over bytes: it performs no I/O, never
//! panics, and bounds every dimension of its work. The input is capped at
//! [`MAX_PLAYLIST_BYTES`], every line at [`MAX_LINE_BYTES`], the number of
//! non-blank lines at [`MAX_LINES`], XML nesting at [`MAX_XML_DEPTH`], and the
//! entries it returns at [`MAX_ENTRIES`]. Input containing a NUL byte is
//! binary (usually an audio stream served under a playlist name) and is
//! refused, as are UTF-16 and UTF-32 files. Text that is not UTF-8 is read as
//! Latin-1, which every byte sequence is; a UTF-8 byte-order mark is skipped.
//! XML playlists may not carry a DTD, so no entity can expand.
//!
//! Only absolute `http://` and `https://` entries are returned. Relative
//! references, `file://`, and every other scheme are dropped here, and the
//! caller still validates each survivor as a public stream locator before
//! using it. An HTTP Live Streaming playlist (one with `#EXT-X-` tags) is a
//! stream in its own right, which GStreamer plays directly, so it is reported
//! as [`ParsedPlaylist::Hls`] instead of being flattened into entries.

use std::borrow::Cow;
use std::collections::BTreeMap;

use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;

/// Largest playlist body accepted. A station playlist is a few hundred bytes;
/// anything near this size is not one.
pub const MAX_PLAYLIST_BYTES: usize = 64 * 1024;

/// Largest single entry accepted, matching the public stream locator bound.
pub const MAX_ENTRY_BYTES: usize = 16 * 1024;

/// Longest line accepted: one maximal entry plus room for a `FileN=` key and
/// surrounding whitespace.
pub const MAX_LINE_BYTES: usize = MAX_ENTRY_BYTES + 256;

/// Most non-blank lines accepted in a line-based playlist.
pub const MAX_LINES: usize = 4096;

/// Most entries returned. Playback uses the first one that validates, so a
/// few spares cover a playlist whose first entries are unusable.
pub const MAX_ENTRIES: usize = 16;

/// Deepest XML element nesting accepted.
pub const MAX_XML_DEPTH: usize = 32;

/// The playlist dialects the parser understands.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlaylistFormat {
    /// Shoutcast/Winamp `[playlist]` files (`.pls`).
    Pls,
    /// Plain or extended M3U (`.m3u`, `.m3u8`).
    M3u,
    /// XML Shareable Playlist Format (`.xspf`).
    Xspf,
    /// Windows Media metafile (`.asx`).
    Asx,
}

/// What a station playlist resolved to.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ParsedPlaylist {
    /// An HTTP Live Streaming playlist: its own URL is the stream.
    Hls,
    /// Absolute `http(s)` entries in playlist order; never empty and never
    /// longer than [`MAX_ENTRIES`].
    Entries(Vec<String>),
}

/// Why a playlist body was refused. The value never carries any of the input.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PlaylistError {
    #[error("playlist is larger than its size limit")]
    TooLarge,
    #[error("playlist contains binary data")]
    Binary,
    #[error("playlist uses an unsupported text encoding")]
    UnsupportedEncoding,
    #[error("playlist has too many lines")]
    TooManyLines,
    #[error("playlist has an over-long line")]
    LineTooLong,
    #[error("playlist XML is malformed or not allowed")]
    Malformed,
    #[error("playlist names no usable stream")]
    NoEntries,
}

/// The playlist format named by a URL's final path segment, if any.
///
/// Only the path is consulted; a query such as `?format=pls` is not.
pub fn playlist_format_from_path(path: &str) -> Option<PlaylistFormat> {
    let file_name = path.rsplit('/').next().unwrap_or_default();
    let (_, extension) = file_name.rsplit_once('.')?;
    match extension.to_ascii_lowercase().as_str() {
        "pls" => Some(PlaylistFormat::Pls),
        "m3u" | "m3u8" => Some(PlaylistFormat::M3u),
        "xspf" => Some(PlaylistFormat::Xspf),
        "asx" => Some(PlaylistFormat::Asx),
        _ => None,
    }
}

/// Whether a URL path names a playlist that playback would have to resolve
/// again. `.m3u8` is excluded: it is normally an HLS stream, which GStreamer
/// plays itself.
pub fn names_nested_playlist(path: &str) -> bool {
    let file_name = path.rsplit('/').next().unwrap_or_default();
    file_name.rsplit_once('.').is_some_and(|(_, extension)| {
        matches!(
            extension.to_ascii_lowercase().as_str(),
            "pls" | "m3u" | "xspf" | "asx"
        )
    })
}

/// How a response's `Content-Type` says its body should be treated.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContentKind {
    /// Audio or video media: the URL is the stream and the body is not read.
    Stream,
    /// A playlist in the given dialect.
    Playlist(PlaylistFormat),
    /// Missing, generic, or ambiguous; the URL's extension decides.
    Unknown,
}

/// Classify a `Content-Type` header value.
pub fn classify_content_type(content_type: Option<&str>) -> ContentKind {
    let Some(value) = content_type else {
        return ContentKind::Unknown;
    };
    let essence = value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match essence.as_str() {
        "audio/x-scpls" | "audio/scpls" | "application/pls+xml" | "application/pls" => {
            ContentKind::Playlist(PlaylistFormat::Pls)
        }
        "audio/x-mpegurl"
        | "audio/mpegurl"
        | "application/x-mpegurl"
        | "application/mpegurl"
        | "application/vnd.apple.mpegurl"
        | "audio/m3u"
        | "audio/x-m3u" => ContentKind::Playlist(PlaylistFormat::M3u),
        "application/xspf+xml" => ContentKind::Playlist(PlaylistFormat::Xspf),
        "video/x-ms-asx" | "audio/x-ms-asx" | "application/x-ms-asx" => {
            ContentKind::Playlist(PlaylistFormat::Asx)
        }
        // `video/x-ms-asf` names both ASF media and ASX metafiles.
        "video/x-ms-asf" => ContentKind::Unknown,
        "application/ogg" => ContentKind::Stream,
        media if media.starts_with("audio/") || media.starts_with("video/") => ContentKind::Stream,
        _ => ContentKind::Unknown,
    }
}

/// Parse a station playlist body into stream candidates.
///
/// `hint` is the format named by the response's `Content-Type` or the URL's
/// extension. Content sniffing wins over it: a `[playlist]` header is always
/// PLS, and a body starting with `<` is always XML. The hint matters only for
/// a PLS body without its `[playlist]` header, which is accepted solely when
/// the server or URL said PLS.
pub fn parse_station_playlist(
    bytes: &[u8],
    hint: Option<PlaylistFormat>,
) -> Result<ParsedPlaylist, PlaylistError> {
    let text = decode(bytes)?;
    let body = text.trim_start();
    if first_line(body).eq_ignore_ascii_case("[playlist]") {
        return parse_pls(body);
    }
    if body.starts_with('<') {
        return parse_xml(body);
    }
    if hint == Some(PlaylistFormat::Pls) {
        return parse_pls(body);
    }
    parse_m3u(body)
}

/// Check size and binary content, then decode UTF-8 or Latin-1.
fn decode(bytes: &[u8]) -> Result<Cow<'_, str>, PlaylistError> {
    if bytes.len() > MAX_PLAYLIST_BYTES {
        return Err(PlaylistError::TooLarge);
    }
    // UTF-32 LE starts with the UTF-16 LE mark, so test the longer marks first.
    if bytes.starts_with(&[0xFF, 0xFE, 0x00, 0x00])
        || bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF])
        || bytes.starts_with(&[0xFF, 0xFE])
        || bytes.starts_with(&[0xFE, 0xFF])
    {
        return Err(PlaylistError::UnsupportedEncoding);
    }
    if bytes.contains(&0) {
        return Err(PlaylistError::Binary);
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    Ok(match std::str::from_utf8(bytes) {
        Ok(text) => Cow::Borrowed(text),
        // ISO-8859-1 maps every byte to the code point of the same value.
        Err(_) => Cow::Owned(bytes.iter().copied().map(char::from).collect()),
    })
}

fn first_line(text: &str) -> &str {
    text.split(['\n', '\r']).next().unwrap_or_default().trim()
}

/// The non-blank, trimmed lines of `text`, enforcing the line bounds.
///
/// LF, CRLF, and bare CR all end a line.
fn bounded_lines(text: &str) -> impl Iterator<Item = Result<&str, PlaylistError>> {
    let mut seen = 0_usize;
    let mut failed = false;
    text.split(['\n', '\r']).filter_map(move |line| {
        if failed {
            return None;
        }
        if line.len() > MAX_LINE_BYTES {
            failed = true;
            return Some(Err(PlaylistError::LineTooLong));
        }
        let line = line.trim();
        if line.is_empty() {
            return None;
        }
        seen += 1;
        if seen > MAX_LINES {
            failed = true;
            return Some(Err(PlaylistError::TooManyLines));
        }
        Some(Ok(line))
    })
}

/// Whether `value` is an absolute `http(s)` locator worth validating.
fn is_entry_candidate(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_ENTRY_BYTES
        && !value.chars().any(char::is_control)
        && (starts_with_ignore_ascii_case(value, "http://")
            || starts_with_ignore_ascii_case(value, "https://"))
}

fn starts_with_ignore_ascii_case(value: &str, prefix: &str) -> bool {
    value
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// Parse `[playlist]` key/value lines. Entries are ordered by their `FileN`
/// number, not by where they appear; the first value of a repeated key wins.
fn parse_pls(text: &str) -> Result<ParsedPlaylist, PlaylistError> {
    let mut entries = BTreeMap::<u32, &str>::new();
    let mut in_playlist = true;
    for line in bounded_lines(text) {
        let line = line?;
        if line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            in_playlist = line.eq_ignore_ascii_case("[playlist]");
            continue;
        }
        if !in_playlist {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let Some(index) = pls_file_index(key.trim()) else {
            continue;
        };
        let value = value.trim();
        if !is_entry_candidate(value) || entries.contains_key(&index) {
            continue;
        }
        if entries.len() == MAX_ENTRIES {
            // Keep the lowest-numbered entries regardless of file order.
            match entries.last_key_value() {
                Some((&highest, _)) if index < highest => {
                    entries.pop_last();
                }
                _ => continue,
            }
        }
        entries.insert(index, value);
    }
    finish(entries.into_values().map(str::to_string).collect())
}

/// The number `N` of a `FileN` key: one to nine ASCII digits, not zero.
fn pls_file_index(key: &str) -> Option<u32> {
    let digits = key
        .get(..4)
        .filter(|prefix| prefix.eq_ignore_ascii_case("file"))
        .and_then(|_| key.get(4..))?;
    if digits.is_empty() || digits.len() > 9 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u32>().ok().filter(|index| *index > 0)
}

/// Parse plain or extended M3U. Comment lines are skipped; any `#EXT-X-`
/// tag marks an HLS playlist.
fn parse_m3u(text: &str) -> Result<ParsedPlaylist, PlaylistError> {
    let mut entries = Vec::new();
    for line in bounded_lines(text) {
        let line = line?;
        if line.starts_with('#') {
            if starts_with_ignore_ascii_case(line, "#EXT-X-") {
                return Ok(ParsedPlaylist::Hls);
            }
            continue;
        }
        if entries.len() < MAX_ENTRIES && is_entry_candidate(line) {
            entries.push(line.to_string());
        }
    }
    finish(entries)
}

fn finish(entries: Vec<String>) -> Result<ParsedPlaylist, PlaylistError> {
    if entries.is_empty() {
        Err(PlaylistError::NoEntries)
    } else {
        Ok(ParsedPlaylist::Entries(entries))
    }
}

/// The XML playlist dialect fixed by the document's root element.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum XmlDialect {
    Xspf,
    Asx,
}

/// Collects XSPF `<track><location>` text and ASX `<entry><ref href>`.
struct XmlEntries {
    dialect: Option<XmlDialect>,
    /// Lowercased local names of the open elements, outermost first.
    open: Vec<String>,
    /// Text of the `<location>` being read; `None` outside one or once it
    /// grew past the entry bound.
    location: Option<String>,
    entries: Vec<String>,
}

impl XmlEntries {
    fn push_entry(&mut self, value: &str) {
        let value = value.trim();
        if self.entries.len() < MAX_ENTRIES && is_entry_candidate(value) {
            self.entries.push(value.to_string());
        }
    }

    fn parent_is(&self, name: &str) -> bool {
        self.open.last().is_some_and(|parent| parent == name)
    }

    /// Handle an element start. Returns the element's lowercased name.
    fn start(&mut self, element: &BytesStart<'_>) -> Result<String, PlaylistError> {
        if self.open.len() >= MAX_XML_DEPTH {
            return Err(PlaylistError::Malformed);
        }
        let name = element.local_name().as_ref().to_ascii_lowercase();
        if self.open.is_empty() {
            if self.dialect.is_some() {
                // A second document root.
                return Err(PlaylistError::Malformed);
            }
            self.dialect = Some(match name.as_str() {
                "playlist" => XmlDialect::Xspf,
                "asx" => XmlDialect::Asx,
                _ => return Err(PlaylistError::NoEntries),
            });
        }
        // Every attribute must parse, so a malformed tag fails closed.
        let mut href = None;
        for attribute in element.attributes().with_checks(true) {
            let attribute = attribute.map_err(|_| PlaylistError::Malformed)?;
            let value = attribute
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .map_err(|_| PlaylistError::Malformed)?;
            if attribute
                .key
                .local_name()
                .as_ref()
                .eq_ignore_ascii_case("href")
            {
                href.get_or_insert_with(|| value.into_owned());
            }
        }
        match self.dialect {
            Some(XmlDialect::Asx) if name == "ref" && self.parent_is("entry") => {
                if let Some(href) = href {
                    self.push_entry(&href);
                }
            }
            Some(XmlDialect::Xspf) if name == "location" && self.parent_is("track") => {
                self.location = Some(String::new());
            }
            _ => {}
        }
        Ok(name)
    }

    fn end(&mut self, name: &str) -> Result<(), PlaylistError> {
        // Names compare case-insensitively: ASX tags are case-insensitive.
        let open = self.open.pop().ok_or(PlaylistError::Malformed)?;
        if open != name {
            return Err(PlaylistError::Malformed);
        }
        if open == "location" {
            if let Some(location) = self.location.take() {
                self.push_entry(&location);
            }
        }
        Ok(())
    }

    fn text(&mut self, text: &str) {
        if let Some(location) = self.location.as_mut() {
            if location.len() + text.len() > MAX_ENTRY_BYTES {
                self.location = None;
            } else {
                location.push_str(text);
            }
        }
    }
}

/// Parse an XSPF or ASX document. DTDs are refused outright, entity
/// references resolve only to the predefined XML entities and character
/// references, and element nesting is bounded.
fn parse_xml(text: &str) -> Result<ParsedPlaylist, PlaylistError> {
    let mut reader = Reader::from_str(text);
    // End names are matched below, case-insensitively for ASX.
    reader.config_mut().check_end_names = false;
    let mut state = XmlEntries {
        dialect: None,
        open: Vec::new(),
        location: None,
        entries: Vec::new(),
    };
    loop {
        match reader.read_event().map_err(|_| PlaylistError::Malformed)? {
            Event::DocType(_) => return Err(PlaylistError::Malformed),
            Event::Start(element) => {
                let name = state.start(&element)?;
                state.open.push(name);
            }
            Event::Empty(element) => {
                let name = state.start(&element)?;
                if name == "location" {
                    state.location = None;
                }
            }
            Event::End(element) => {
                let name = element.local_name().as_ref().to_ascii_lowercase();
                state.end(&name)?;
            }
            Event::Text(text) => state.text(&text.xml10_content()),
            Event::CData(text) => state.text(&text.xml10_content()),
            Event::GeneralRef(reference) => {
                let resolved = match reference
                    .resolve_char_ref()
                    .map_err(|_| PlaylistError::Malformed)?
                {
                    Some(character) => character.to_string(),
                    None => quick_xml::escape::resolve_xml_entity(&reference.xml10_content())
                        .ok_or(PlaylistError::Malformed)?
                        .to_string(),
                };
                state.text(&resolved);
            }
            Event::Eof => break,
            Event::Decl(_) | Event::PI(_) | Event::Comment(_) => {}
        }
    }
    if state.dialect.is_none() {
        return Err(PlaylistError::NoEntries);
    }
    if !state.open.is_empty() {
        return Err(PlaylistError::Malformed);
    }
    finish(state.entries)
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use proptest::prelude::*;

    use super::*;

    fn entries(bytes: &[u8], hint: Option<PlaylistFormat>) -> Vec<String> {
        match parse_station_playlist(bytes, hint) {
            Ok(ParsedPlaylist::Entries(entries)) => entries,
            other => panic!("expected entries, got {other:?}"),
        }
    }

    #[test]
    fn pls_entries_follow_their_numbers_and_skip_everything_else() {
        let body = b"[playlist]\r\nNumberOfEntries=3\r\nFile2=http://two.example/live\r\n\
            Title2=Two\r\nFile1=https://one.example/live?mount=a&b=c\r\nLength1=-1\r\n\
            File10=http://ten.example/\r\nVersion=2\r\n";
        assert_eq!(
            entries(body, None),
            [
                "https://one.example/live?mount=a&b=c",
                "http://two.example/live",
                "http://ten.example/"
            ]
        );
    }

    #[test]
    fn pls_header_and_keys_are_case_insensitive_and_whitespace_tolerant() {
        let body = b"  \n[PlayList]\n  file1 =  http://a.example/  \nFILE2=http://b.example/\n";
        assert_eq!(
            entries(body, None),
            ["http://a.example/", "http://b.example/"]
        );
    }

    #[test]
    fn pls_file_key_edge_cases_are_refused_one_by_one() {
        let body = b"[playlist]\nFile0=http://zero.example/\nFile=http://none.example/\n\
            File+3=http://plus.example/\nFile-4=http://minus.example/\nFilex=http://x.example/\n\
            File1234567890=http://long.example/\nFile5=\nFile6=   \nFile7=relative/stream.mp3\n\
            File8=file:///etc/passwd\nFile9=mms://legacy.example/\nFile11 http://noeq.example/\n\
            File12=http://ok.example/\n";
        assert_eq!(entries(body, None), ["http://ok.example/"]);
    }

    #[test]
    fn duplicate_pls_keys_keep_the_first_value() {
        let body = b"[playlist]\nFile1=http://first.example/\nFile1=http://second.example/\n\
            File01=http://leading-zero.example/\n";
        assert_eq!(entries(body, None), ["http://first.example/"]);
    }

    #[test]
    fn pls_keeps_only_its_playlist_section_and_comments_are_ignored() {
        let body = b"[playlist]\n; File1=http://comment.example/\nFile1=http://a.example/\n\
            [other]\nFile2=http://other.example/\n[playlist]\nFile3=http://b.example/\n";
        assert_eq!(
            entries(body, None),
            ["http://a.example/", "http://b.example/"]
        );
    }

    #[test]
    fn a_missing_playlist_header_is_pls_only_when_the_server_said_so() {
        let body = b"File1=http://a.example/\nTitle1=A\n";
        assert_eq!(
            entries(body, Some(PlaylistFormat::Pls)),
            ["http://a.example/"]
        );
        // Without the hint the lines are read as M3U, where none is a URL.
        assert_eq!(
            parse_station_playlist(body, None),
            Err(PlaylistError::NoEntries)
        );
        assert_eq!(
            parse_station_playlist(body, Some(PlaylistFormat::M3u)),
            Err(PlaylistError::NoEntries)
        );
    }

    #[test]
    fn pls_keeps_the_lowest_numbered_entries_when_over_the_cap() {
        let mut body = String::from("[playlist]\n");
        for index in (1..=40).rev() {
            writeln!(body, "File{index}=http://s{index}.example/").unwrap();
        }
        let parsed = entries(body.as_bytes(), None);
        assert_eq!(parsed.len(), MAX_ENTRIES);
        assert_eq!(parsed[0], "http://s1.example/");
        assert_eq!(
            parsed[MAX_ENTRIES - 1],
            format!("http://s{MAX_ENTRIES}.example/")
        );
    }

    #[test]
    fn extended_m3u_returns_absolute_entries_in_order() {
        let body = b"#EXTM3U\r\n#EXTINF:-1,Station One\r\nhttp://one.example/live\r\n\
            # a comment\r\n\r\n#EXTINF:-1,Two\r\nHTTPS://two.example/live.aac\r\n";
        assert_eq!(
            entries(body, None),
            ["http://one.example/live", "HTTPS://two.example/live.aac"]
        );
    }

    #[test]
    fn plain_m3u_drops_relative_local_and_foreign_scheme_entries() {
        let body = b"stream.mp3\n../up/stream.mp3\n/absolute/path.mp3\nC:\\music\\a.mp3\n\
            file:///home/user/a.mp3\nrtsp://a.example/\njavascript:alert(1)\n\
            data:audio/mpeg;base64,AAAA\nhttpx://a.example/\nhttp:/one-slash.example\n\
            http://good.example/\n";
        assert_eq!(entries(body, None), ["http://good.example/"]);
    }

    #[test]
    fn bare_cr_and_lf_and_crlf_all_end_lines() {
        let body = b"http://a.example/\rhttp://b.example/\nhttp://c.example/\r\nhttp://d.example/";
        assert_eq!(
            entries(body, None),
            [
                "http://a.example/",
                "http://b.example/",
                "http://c.example/",
                "http://d.example/"
            ]
        );
    }

    #[test]
    fn hls_playlists_are_streams_not_station_lists() {
        for body in [
            &b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-STREAM-INF:BANDWIDTH=128000\nlow/index.m3u8\n"[..],
            b"#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:10,\nsegment1.aac\n",
            b"#extm3u\n#ext-x-media-sequence:1\nhttp://a.example/seg.ts\n",
        ] {
            assert_eq!(
                parse_station_playlist(body, Some(PlaylistFormat::M3u)),
                Ok(ParsedPlaylist::Hls)
            );
        }
    }

    #[test]
    fn utf8_bom_is_skipped_and_latin1_is_decoded() {
        let mut body = vec![0xEF, 0xBB, 0xBF];
        body.extend_from_slice(b"[playlist]\nFile1=http://bom.example/\n");
        assert_eq!(entries(&body, None), ["http://bom.example/"]);

        // "Caf\xe9" is Latin-1, not UTF-8. The title is skipped and the URL,
        // which carries a Latin-1 byte in its path, still decodes.
        let body = b"#EXTM3U\n#EXTINF:-1,Caf\xe9 Radio\nhttp://latin.example/caf\xe9\n";
        assert_eq!(entries(body, None), ["http://latin.example/caf\u{e9}"]);
    }

    #[test]
    fn utf16_and_utf32_byte_order_marks_are_refused() {
        for bom in [
            &[0xFF, 0xFE][..],
            &[0xFE, 0xFF],
            &[0xFF, 0xFE, 0x00, 0x00],
            &[0x00, 0x00, 0xFE, 0xFF],
        ] {
            let mut body = bom.to_vec();
            body.extend_from_slice(b"h\0t\0t\0p\0");
            assert_eq!(
                parse_station_playlist(&body, None),
                Err(PlaylistError::UnsupportedEncoding)
            );
        }
    }

    #[test]
    fn nul_bytes_mark_binary_media() {
        assert_eq!(
            parse_station_playlist(b"ID3\x04\x00\x00\x00\x00\x00\x00http://a.example/", None),
            Err(PlaylistError::Binary)
        );
    }

    #[test]
    fn control_characters_make_an_entry_unusable() {
        let body = b"http://a.example/\x07bell\nhttp://b.ex\tample/\nhttp://c.example/\x7f\n\
            http://ok.example/\n";
        assert_eq!(entries(body, None), ["http://ok.example/"]);
    }

    #[test]
    fn huge_input_lines_and_line_counts_are_bounded() {
        let huge = vec![b'a'; MAX_PLAYLIST_BYTES + 1];
        assert_eq!(
            parse_station_playlist(&huge, None),
            Err(PlaylistError::TooLarge)
        );

        let mut long_line = b"http://a.example/".to_vec();
        long_line.extend(std::iter::repeat_n(b'x', MAX_LINE_BYTES));
        assert_eq!(
            parse_station_playlist(&long_line, None),
            Err(PlaylistError::LineTooLong)
        );

        let many = "#\n".repeat(MAX_LINES + 1);
        assert_eq!(
            parse_station_playlist(many.as_bytes(), None),
            Err(PlaylistError::TooManyLines)
        );
        // Blank lines do not count towards the line bound.
        let blank = format!("{}http://a.example/\n", "\n".repeat(MAX_LINES * 2));
        assert_eq!(entries(blank.as_bytes(), None), ["http://a.example/"]);

        // An entry longer than a public stream locator is dropped.
        let over = format!("http://a.example/{}\n", "x".repeat(MAX_ENTRY_BYTES));
        assert_eq!(
            parse_station_playlist(over.as_bytes(), None),
            Err(PlaylistError::NoEntries)
        );
    }

    #[test]
    fn m3u_entries_are_capped() {
        let mut body = String::new();
        for index in 0..100 {
            writeln!(body, "http://s{index}.example/").unwrap();
        }
        let parsed = entries(body.as_bytes(), None);
        assert_eq!(parsed.len(), MAX_ENTRIES);
        assert_eq!(parsed[0], "http://s0.example/");
    }

    #[test]
    fn garbage_and_empty_input_name_no_stream() {
        for body in [
            &b""[..],
            b"   \n\r\n",
            b"\xff\xfe\xfd not a playlist at all",
            b"[playlist]\nNumberOfEntries=0\n",
            b"<html><body>Listen live!</body></html>",
            b"{\"url\": \"http://a.example/\"}",
        ] {
            assert!(
                parse_station_playlist(body, None).is_err(),
                "{body:?} must not resolve"
            );
        }
    }

    #[test]
    fn xspf_locations_inside_tracks_are_entries() {
        let body = br#"<?xml version="1.0" encoding="UTF-8"?>
            <playlist version="1" xmlns="http://xspf.org/ns/0/">
              <title>Not a <location>http://title.example/</location></title>
              <trackList>
                <track><title>One</title><location> http://one.example/live?a=1&amp;b=2 </location></track>
                <track><location><![CDATA[https://two.example/live]]></location></track>
                <track><location>file:///etc/passwd</location></track>
                <track><location>relative.mp3</location></track>
                <track><location>http&#x3A;//three.example/</location></track>
              </trackList>
            </playlist>"#;
        assert_eq!(
            entries(body, None),
            [
                "http://one.example/live?a=1&b=2",
                "https://two.example/live",
                "http://three.example/"
            ]
        );
    }

    #[test]
    fn xml_with_a_dtd_unknown_entities_or_bad_structure_is_refused() {
        let billion_laughs = br#"<?xml version="1.0"?>
            <!DOCTYPE lolz [<!ENTITY lol "lol"><!ENTITY lol2 "&lol;&lol;&lol;">]>
            <playlist><trackList><track><location>&lol2;</location></track></trackList></playlist>"#;
        let external = br#"<?xml version="1.0"?>
            <!DOCTYPE playlist SYSTEM "file:///etc/passwd">
            <playlist><trackList><track><location>http://a.example/</location></track></trackList></playlist>"#;
        let unknown_entity = b"<playlist><trackList><track><location>http://a.example/&nbsp;</location></track></trackList></playlist>";
        let mismatched = b"<playlist><trackList><track><location>http://a.example/</track></location></trackList></playlist>";
        let unclosed =
            b"<playlist><trackList><track><location>http://a.example/</location></track>";
        let two_roots = b"<playlist/><playlist><trackList><track><location>http://a.example/</location></track></trackList></playlist>";
        let bad_attribute =
            b"<asx version=3><entry><ref href=\"http://a.example/\"/></entry></asx>";
        for body in [
            &billion_laughs[..],
            external,
            unknown_entity,
            mismatched,
            unclosed,
            two_roots,
            bad_attribute,
        ] {
            assert_eq!(
                parse_station_playlist(body, None),
                Err(PlaylistError::Malformed),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
        assert_eq!(
            parse_station_playlist(b"<rss><item>http://a.example/</item></rss>", None),
            Err(PlaylistError::NoEntries)
        );
    }

    #[test]
    fn xml_nesting_is_bounded() {
        let deep = format!(
            "<playlist>{}{}</playlist>",
            "<a>".repeat(MAX_XML_DEPTH),
            "</a>".repeat(MAX_XML_DEPTH)
        );
        assert_eq!(
            parse_station_playlist(deep.as_bytes(), None),
            Err(PlaylistError::Malformed)
        );
    }

    #[test]
    fn asx_refs_inside_entries_are_case_insensitive() {
        let body = br#"<ASX version="3.0">
              <Title>Station</Title>
              <ref href="http://outside-entry.example/"/>
              <Entry><Ref HREF="http://one.example/live?a=1&amp;b=2" /></Entry>
              <ENTRY><REF href="mms://legacy.example/"/><ref href="https://two.example/"></ref></entry>
              <EntryRef href="http://nested.example/list.asx"/>
            </asx>"#;
        assert_eq!(
            entries(body, Some(PlaylistFormat::Asx)),
            ["http://one.example/live?a=1&b=2", "https://two.example/"]
        );
    }

    #[test]
    fn urls_name_their_playlist_format_by_extension_only() {
        for (path, format) in [
            ("/listen.pls", Some(PlaylistFormat::Pls)),
            ("/a/b/LIVE.M3U", Some(PlaylistFormat::M3u)),
            ("/hls/master.m3u8", Some(PlaylistFormat::M3u)),
            ("/list.xspf", Some(PlaylistFormat::Xspf)),
            ("/list.asx", Some(PlaylistFormat::Asx)),
            ("/stream.mp3", None),
            ("/stream", None),
            ("/", None),
            ("", None),
            ("/pls/stream", None),
            ("/.pls/", None),
        ] {
            assert_eq!(playlist_format_from_path(path), format, "{path}");
        }
        assert!(names_nested_playlist("/again.pls"));
        assert!(names_nested_playlist("/again.M3U"));
        assert!(names_nested_playlist("/again.xspf"));
        assert!(names_nested_playlist("/again.asx"));
        assert!(!names_nested_playlist("/hls/index.m3u8"));
        assert!(!names_nested_playlist("/stream.mp3"));
    }

    #[test]
    fn content_types_classify_streams_playlists_and_unknowns() {
        for (value, kind) in [
            (Some("audio/mpeg"), ContentKind::Stream),
            (Some("audio/aacp; charset=x"), ContentKind::Stream),
            (Some("application/ogg"), ContentKind::Stream),
            (Some("video/mp2t"), ContentKind::Stream),
            (
                Some("audio/x-scpls"),
                ContentKind::Playlist(PlaylistFormat::Pls),
            ),
            (
                Some("Audio/X-MPEGURL; charset=UTF-8"),
                ContentKind::Playlist(PlaylistFormat::M3u),
            ),
            (
                Some("application/vnd.apple.mpegurl"),
                ContentKind::Playlist(PlaylistFormat::M3u),
            ),
            (
                Some("application/xspf+xml"),
                ContentKind::Playlist(PlaylistFormat::Xspf),
            ),
            (
                Some("video/x-ms-asx"),
                ContentKind::Playlist(PlaylistFormat::Asx),
            ),
            (Some("video/x-ms-asf"), ContentKind::Unknown),
            (Some("text/plain"), ContentKind::Unknown),
            (Some("application/octet-stream"), ContentKind::Unknown),
            (Some(""), ContentKind::Unknown),
            (None, ContentKind::Unknown),
        ] {
            assert_eq!(classify_content_type(value), kind, "{value:?}");
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        /// No input panics, and every entry returned is an absolute,
        /// control-free http(s) locator within the bounds.
        #[test]
        fn arbitrary_bytes_never_panic_and_entries_stay_in_bounds(
            bytes in proptest::collection::vec(any::<u8>(), 0..2048),
            hint in prop::option::of(prop_oneof![
                Just(PlaylistFormat::Pls),
                Just(PlaylistFormat::M3u),
                Just(PlaylistFormat::Xspf),
                Just(PlaylistFormat::Asx),
            ]),
        ) {
            if let Ok(ParsedPlaylist::Entries(entries)) = parse_station_playlist(&bytes, hint) {
                prop_assert!(!entries.is_empty() && entries.len() <= MAX_ENTRIES);
                for entry in entries {
                    prop_assert!(is_entry_candidate(&entry));
                }
            }
        }

        /// Playlist-shaped text built from arbitrary lines never panics.
        #[test]
        fn playlist_shaped_text_never_panics(
            header in prop_oneof![
                Just(""), Just("[playlist]\n"), Just("#EXTM3U\n"), Just("<playlist>"), Just("<asx>"),
            ],
            lines in proptest::collection::vec("[ -~]{0,40}", 0..40),
        ) {
            let body = format!("{header}{}", lines.join("\n"));
            let _ = parse_station_playlist(body.as_bytes(), None);
            let _ = parse_station_playlist(body.as_bytes(), Some(PlaylistFormat::Pls));
        }

        /// A well-formed PLS round-trips its valid entries in index order.
        #[test]
        fn generated_pls_round_trips(hosts in proptest::collection::vec("[a-z]{1,12}", 1..10)) {
            let mut body = String::from("[playlist]\n");
            for (index, host) in hosts.iter().enumerate() {
                writeln!(body, "File{}=http://{host}.example/", index + 1).unwrap();
            }
            let expected: Vec<String> = hosts
                .iter()
                .map(|host| format!("http://{host}.example/"))
                .collect();
            prop_assert_eq!(
                parse_station_playlist(body.as_bytes(), None),
                Ok(ParsedPlaylist::Entries(expected))
            );
        }
    }
}
