# Custom radio stations

Last reviewed: 2026-12-27. Issue: [#435](https://github.com/jm2/tributary/issues/435).

**My Stations** keeps internet radio stations that the user adds by address. Each station is a name
and a URL. The URL can be the stream itself or a station playlist: `.pls`, `.m3u`, `.m3u8`,
`.xspf` or `.asx`. This note covers the storage, network and privacy rules, because a station
playlist is a file that any web server can send.

## Where stations live

- The file is `<data dir>/tributary/radio_stations.json`:
  `{"version": 1, "stations": [{"id", "name", "url"}]}`. It is written atomically and is readable
  only by the user. Nothing is added to the database.
- `id` is a random UUID. Editing a station keeps its `id`, so a queued or playing station is still
  the same station after a rename or a new URL.
- A name is trimmed, can't be empty, can have at most 120 characters and can't contain control
  characters.
- A URL must be `http` or `https` with a host. It can't contain a user name, a password or a
  `#fragment`, and it can be at most 16 KiB. These are the same rules as for Radio-Browser stream
  locators. The normalized form is stored.
- When the file is loaded, every entry is checked again. Entries that fail a check are dropped
  and counted in the log, but never logged themselves. This covers a bad name or URL, a nil or
  repeated `id`, and anything over the 500-station cap. A file that isn't valid JSON of this shape
  is moved aside, and a notice says so, like the other settings files.

## Where stations appear

- **My Stations** is a fourth view of the built-in radio source, after Stations Near Me. The radio
  adapter publishes it from the in-memory list, which the source registry owns. Opening the view
  makes no network request.
- Rows carry only the station name and an opaque track identity, `custom-station:<uuid>`. The URL
  stays inside the registry and never becomes a GTK row value, as with Radio-Browser rows.
- **Adding a station:** use the `+` beside My Stations, or right-click the row and choose
  Add Station.
- **Editing and removing:** right-click a station in the track list. Edit Station works on one
  selected station. Remove from My Stations works on one or more, and asks for confirmation first.
- **Removing a queued station:** if the current queue contains a removed station, playback stops
  and the queue is cleared. This is what happens to a queue from a removed server. The view is then
  published again, so a stream request already resolved for the removed station fails its
  currency check.

## Resolving at play time

The stored URL is the one the user entered. Each time the station plays, the registry resolves it
on the Tokio runtime. Only playback resolves it. The album pane, downloads, and loading the view
use the stored URL without a request, and none of them can play a radio stream.

1. **A URL whose path doesn't end in a playlist extension** is the stream. It is used as-is, with
   no request, exactly like a Radio-Browser station.
2. **A URL whose path ends in a playlist extension** gets one GET through the shared public HTTP
   client:
   - The request carries no credentials and no `Referer`.
   - Redirects are limited to 10. HTTPS is never downgraded to HTTP.
   - One 10-second deadline covers the headers and the body together.
   - The body is read through the bounded reader and refused once it passes 64 KiB, so an
     unbounded body is never buffered.
   - A non-success status fails the resolution.
3. **The response's `Content-Type` decides what happens next:**
   - `audio/*`, `video/*` or `application/ogg`: the URL is the stream after all. The response is
     dropped unread and the original URL plays.
   - A known playlist type (for example `audio/x-scpls`, `audio/x-mpegurl`,
     `application/vnd.apple.mpegurl`, `application/xspf+xml` or `video/x-ms-asx`) sets the format.
   - A missing, generic or ambiguous type (`text/plain`, `application/octet-stream`,
     `video/x-ms-asf`) falls back to the extension.
4. **Parsing:** the parser is a pure function over the bytes (`src/radio/playlist.rs`).
   - **Encoding:** NUL bytes and UTF-16 or UTF-32 byte-order marks are refused. A UTF-8 BOM is
     skipped, and text that isn't UTF-8 is read as Latin-1.
   - **Line-based playlists** may have at most 4,096 non-blank lines of at most 16 KiB + 256 bytes
     each.
   - **Content beats the hint:** a `[playlist]` header is PLS, and a body that starts with `<` is
     XML. Otherwise the body is M3U, or PLS without a header when the server or extension said
     PLS.
   - **PLS:** entries are ordered by `FileN` number. The first value of a repeated key wins, and
     other sections are ignored.
   - **M3U:** a playlist with any `#EXT-X-` tag is HTTP Live Streaming. The original URL is
     returned, and GStreamer plays it as a stream.
   - **XSPF and ASX:** the XML reader refuses any DTD, so no entity can expand (no "billion
     laughs" and no external entities). Only the predefined XML entities and character references
     resolve, and nesting is limited to 32 levels. A mismatched, unclosed or second root element
     is malformed. XSPF uses `<track><location>`. ASX uses `<entry><ref href>`, and its names
     match case-insensitively.
   - **Entries:** only absolute `http(s)` entries of at most 16 KiB with no control characters
     are kept. Relative references, `file://` and every other scheme are dropped. At most 16
     entries are returned.
5. **The first entry that passes all of these checks plays:**
   - It passes the public stream locator check.
   - It doesn't name another `.pls`, `.m3u`, `.xspf` or `.asx` playlist. Indirection stops at one
     level: a nested playlist is skipped, never fetched.
   - It isn't on this machine or the local network unless the playlist was too, meaning both the
     saved address and the address it was served from after redirects are local. "Local" covers
     loopback, private, link-local, carrier-grade NAT, unspecified and broadcast addresses,
     `localhost`, and `.local`. Without this rule, a public playlist, or a local address that
     redirects to one, could point playback at a device on the user's LAN.

If no entry qualifies, or the body is refused, playback stops with the usual "could not play"
handling, and the station stays saved.

## Privacy and logging

- A station URL is contacted only when the user plays the station. It goes to the host the user
  entered, or to hosts that host names through its playlist or redirects. That is the same
  exposure as playing the stream.
- Radio-Browser and the geolocation service aren't involved.
- No station URL, playlist entry or response body is logged. Diagnostics name only a failure
  category, such as a timeout, an oversized body or a refused playlist.

## Limits and choices

- **Extensionless playlist links** (for example `https://example.com/listen?format=pls`) are
  treated as streams. Probing every station URL would mean an extra request, and buffering a
  stream's first bytes, on every play. If GStreamer can't play such a link, the user can save
  the stream URL from the playlist instead.
- **The local-network check reads only the URL.** It isn't a network boundary: the user can
  always add a LAN station directly. It doesn't resolve DNS, and it checks only the playlist's
  entry, so a public playlist can still reach a local address through:
  - a public name whose DNS answer is a private address, or which changes its answer after the
    check (DNS rebinding);
  - a redirect served by the chosen stream when playback opens it;
  - the variant and segment URLs of an HLS stream.

  The address a stream finally connects to is chosen by whichever output opens it: GStreamer here,
  or the MPD daemon or Chromecast receiver, which open the URL themselves on their own network.
  Enforcing the rule there would mean relaying every stream through Tributary. A lookup before
  accepting the entry would still miss redirects, rebinding and HLS, so the check stays literal
  and this limit is stated instead.
- **ASX:** only `<entry><ref href>` is read. `<entryref>` (nested ASX) and `<repeat>` are ignored.
- **No new dependencies.** The XML formats reuse quick-xml, which is already used for XSPF import.

## Tests

- **Parser:** unit tests and property tests for random bytes, playlist-shaped text and PLS
  round-trips. A fuzz target, `fuzz/fuzz_targets/fuzz_radio_playlist.rs`, runs in the weekly fuzz
  workflow with seeds in `fuzz/seeds/fuzz_radio_playlist/`.
- **Resolver:** mock-server tests cover an oversized body, a slow body that times out, a redirect,
  an HTTP error, an audio `Content-Type` whose slow body is never read, HLS, and nested and
  unusable playlists.
- **Registry:** a test checks that only playback resolves, and that removing a station revokes a
  resolved request.
- **Storage and UI:** file round-trip, set-aside and validation tests, and GTK tests for the
  Add/Edit dialog and the removal confirmation.
