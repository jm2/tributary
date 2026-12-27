//! Play-time resolution of a custom station URL into the URL playback loads.
//!
//! A URL whose path ends in a playlist extension (`.pls`, `.m3u`, `.m3u8`,
//! `.xspf`, `.asx`) is fetched with the bounded public client: a strict
//! deadline covering headers and body, a [`MAX_PLAYLIST_BODY_BYTES`] body cap,
//! and the shared public redirect policy (a bounded number of hops, never from
//! HTTPS down to HTTP). Any other URL is the stream itself and is returned
//! without a request, exactly like a Radio-Browser station.
//!
//! When the response's `Content-Type` says audio or video, the URL is the
//! stream after all: the response is dropped unread and the original URL is
//! returned. An HLS playlist is likewise its own stream. Otherwise the body is
//! parsed by [`super::playlist::parse_station_playlist`], and the first entry
//! that passes the public stream locator rules is returned.
//!
//! Resolution follows one level of indirection only. An entry that names
//! another `.pls`, `.m3u`, `.xspf` or `.asx` playlist is refused rather than
//! fetched, and an entry on a loopback, private, or link-local address is
//! refused unless the playlist itself came from such an address, so a public
//! playlist cannot point playback at the local network. No URL is ever
//! logged; diagnostics name only the failure category.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use reqwest::header::CONTENT_TYPE;
use tracing::debug;
use url::{Host, Url};

use crate::architecture::backend::BackendResult;
use crate::architecture::error::BackendError;

use super::client::{
    public_http_client, read_bounded, send_bounded, validated_public_stream_url, RadioClientError,
};
use super::playlist::{
    classify_content_type, names_nested_playlist, parse_station_playlist,
    playlist_format_from_path, ContentKind, ParsedPlaylist, MAX_PLAYLIST_BYTES,
};

/// Deadline for the playlist response, headers and body together.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);

/// Largest playlist body read; larger responses are refused.
const MAX_PLAYLIST_BODY_BYTES: u64 = MAX_PLAYLIST_BYTES as u64;

#[derive(Clone, Copy)]
struct ResolvePolicy {
    timeout: Duration,
    max_body_bytes: u64,
}

impl ResolvePolicy {
    const PRODUCTION: Self = Self {
        timeout: RESOLVE_TIMEOUT,
        max_body_bytes: MAX_PLAYLIST_BODY_BYTES,
    };
}

/// Resolve a saved station URL into the stream URL playback should load.
///
/// Must run on the Tokio runtime: it may perform one bounded HTTP request.
pub async fn resolve_station_stream(station_url: Url) -> BackendResult<Url> {
    let client = public_http_client().map_err(backend_error)?;
    resolve_with(&client, station_url, ResolvePolicy::PRODUCTION)
        .await
        .map_err(backend_error)
}

async fn resolve_with(
    client: &reqwest::Client,
    station_url: Url,
    policy: ResolvePolicy,
) -> Result<Url, RadioClientError> {
    let station_url = validated_public_stream_url(station_url.as_str())?;
    let Some(extension_format) = playlist_format_from_path(station_url.path()) else {
        return Ok(station_url);
    };

    let response = send_bounded(client, station_url.clone(), policy.timeout).await?;
    let playlist_is_local = served_from_local_network(&station_url, response.url());
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    let format = match classify_content_type(content_type) {
        ContentKind::Stream => {
            // Dropping the response closes it without reading the stream.
            debug!("Station playlist URL serves media directly");
            return Ok(station_url);
        }
        ContentKind::Playlist(format) => format,
        ContentKind::Unknown => extension_format,
    };
    let body = read_bounded(response, policy.max_body_bytes, policy.timeout).await?;
    match parse_station_playlist(&body, Some(format)) {
        Ok(ParsedPlaylist::Hls) => Ok(station_url),
        Ok(ParsedPlaylist::Entries(entries)) => first_playable_entry(playlist_is_local, &entries)
            .ok_or_else(|| {
                debug!("Station playlist names no playable stream");
                RadioClientError::InvalidResponse
            }),
        Err(error) => {
            debug!(category = ?error, "Station playlist was refused");
            Err(RadioClientError::Parse)
        }
    }
}

/// Whether a playlist counts as the local network's own: both the saved URL
/// and the one it was served from after redirects are local, so a local
/// address that redirects to a public playlist gains no local entries.
fn served_from_local_network(saved: &Url, served: &Url) -> bool {
    is_local_host(saved) && is_local_host(served)
}

/// The first entry that is a public stream locator, names no further
/// playlist, and stays off the local network unless the playlist did not.
fn first_playable_entry(playlist_is_local: bool, entries: &[String]) -> Option<Url> {
    entries.iter().find_map(|entry| {
        let url = validated_public_stream_url(entry).ok()?;
        if names_nested_playlist(url.path()) {
            return None;
        }
        if is_local_host(&url) && !playlist_is_local {
            return None;
        }
        Some(url)
    })
}

/// Whether a URL's host is this machine or the local network, judged from the
/// URL alone (no DNS lookup): loopback, private, link-local, shared, and
/// unspecified addresses, `localhost`, and multicast-DNS `.local` names.
fn is_local_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(address)) => is_local_ipv4(address),
        Some(Host::Ipv6(address)) => is_local_ipv6(address),
        Some(Host::Domain(domain)) => {
            let domain = domain.trim_end_matches('.').to_ascii_lowercase();
            matches!(domain.rsplit('.').next(), Some("localhost" | "local"))
        }
        None => true,
    }
}

fn is_local_ipv4(address: Ipv4Addr) -> bool {
    let [first, second, ..] = address.octets();
    address.is_loopback()
        || address.is_private()
        || address.is_link_local()
        || address.is_unspecified()
        || address.is_broadcast()
        // 100.64.0.0/10, carrier-grade NAT shared address space.
        || (first == 100 && (64..128).contains(&second))
}

fn is_local_ipv6(address: Ipv6Addr) -> bool {
    if let Some(mapped) = address.to_ipv4_mapped() {
        return is_local_ipv4(mapped);
    }
    address.is_loopback()
        || address.is_unspecified()
        || address.is_unique_local()
        || address.is_unicast_link_local()
}

fn backend_error(error: RadioClientError) -> BackendError {
    match error {
        RadioClientError::Timeout => BackendError::Timeout {
            duration_secs: RESOLVE_TIMEOUT.as_secs(),
        },
        RadioClientError::Transport | RadioClientError::HttpStatus => {
            BackendError::ConnectionFailed {
                message: "station playlist request failed".to_string(),
                source: None,
            }
        }
        RadioClientError::BodyLimit
        | RadioClientError::Parse
        | RadioClientError::InvalidResponse => BackendError::ParseError {
            message: "station playlist names no playable stream".to_string(),
            source: None,
        },
        RadioClientError::ClientConstruction => {
            BackendError::Internal(anyhow::anyhow!("radio HTTP client construction failed"))
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{header::LOCATION, HeaderValue, StatusCode};

    use crate::http_test_service::{MockHttpService, MockResponse, MockRoute};

    use super::*;

    fn client() -> reqwest::Client {
        public_http_client().expect("public fixture client")
    }

    fn url(value: &str) -> Url {
        Url::parse(value).expect("fixture URL")
    }

    fn with_type(response: MockResponse, content_type: &'static str) -> MockResponse {
        response.with_header(CONTENT_TYPE, HeaderValue::from_static(content_type))
    }

    #[tokio::test]
    async fn direct_stream_urls_resolve_without_a_request() {
        let service = MockHttpService::start(Vec::new()).await;
        for path in ["/live", "/stream.mp3", "/pls/stream", "/listen?format=pls"] {
            let station = url(&format!("{}{path}", service.base_url()));
            assert_eq!(
                resolve_with(&client(), station.clone(), ResolvePolicy::PRODUCTION).await,
                Ok(station)
            );
        }
        assert!(service.requests().is_empty());
        service.finish().await;
    }

    #[tokio::test]
    async fn pls_and_m3u_playlists_resolve_to_their_first_playable_entry() {
        let service = MockHttpService::start(vec![
            MockRoute::get("/listen.pls").reply(with_type(
                MockResponse::text(
                    "[playlist]\nFile1=file:///etc/passwd\nFile2=https://stream.example/live\n\
                     File3=https://backup.example/live\n",
                ),
                "audio/x-scpls",
            )),
            MockRoute::get("/listen.m3u").reply(MockResponse::text(
                "#EXTM3U\n#EXTINF:-1,Station\nhttp://stream.example/m3u-live\n",
            )),
        ])
        .await;
        let base = service.base_url();
        assert_eq!(
            resolve_with(
                &client(),
                url(&format!("{base}/listen.pls")),
                ResolvePolicy::PRODUCTION
            )
            .await,
            Ok(url("https://stream.example/live"))
        );
        // A generic text type falls back to the extension.
        assert_eq!(
            resolve_with(
                &client(),
                url(&format!("{base}/listen.m3u")),
                ResolvePolicy::PRODUCTION
            )
            .await,
            Ok(url("http://stream.example/m3u-live"))
        );
        service.finish().await;
    }

    #[tokio::test]
    async fn an_audio_content_type_is_the_stream_and_its_body_is_not_read() {
        // The body arrives long after the deadline: reading it would time out.
        let service = MockHttpService::start(vec![MockRoute::get("/live.m3u").reply(with_type(
            MockResponse::text("ID3 not a playlist").with_delay(Duration::from_secs(3)),
            "audio/mpeg",
        ))])
        .await;
        let station = url(&format!("{}/live.m3u", service.base_url()));
        let policy = ResolvePolicy {
            timeout: Duration::from_secs(1),
            ..ResolvePolicy::PRODUCTION
        };
        assert_eq!(
            resolve_with(&client(), station.clone(), policy).await,
            Ok(station)
        );
        service.finish().await;
    }

    #[tokio::test]
    async fn hls_playlists_resolve_to_themselves() {
        let service =
            MockHttpService::start(vec![MockRoute::get("/hls/master.m3u8").reply(with_type(
                MockResponse::text("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=96000\nlow/index.m3u8\n"),
                "application/vnd.apple.mpegurl",
            ))])
            .await;
        let station = url(&format!("{}/hls/master.m3u8", service.base_url()));
        assert_eq!(
            resolve_with(&client(), station.clone(), ResolvePolicy::PRODUCTION).await,
            Ok(station)
        );
        service.finish().await;
    }

    #[tokio::test]
    async fn oversized_and_slow_playlists_are_refused() {
        let service = MockHttpService::start(vec![
            MockRoute::get("/big.pls").reply(with_type(
                MockResponse::text(format!(
                    "[playlist]\nFile1=https://stream.example/live\n;{}\n",
                    "x".repeat(4096)
                )),
                "audio/x-scpls",
            )),
            MockRoute::get("/slow.pls").reply(with_type(
                MockResponse::text("[playlist]\nFile1=https://stream.example/live\n")
                    .with_delay(Duration::from_secs(3)),
                "audio/x-scpls",
            )),
        ])
        .await;
        let base = service.base_url();
        let small = ResolvePolicy {
            max_body_bytes: 1024,
            ..ResolvePolicy::PRODUCTION
        };
        assert_eq!(
            resolve_with(&client(), url(&format!("{base}/big.pls")), small).await,
            Err(RadioClientError::BodyLimit)
        );
        let short = ResolvePolicy {
            timeout: Duration::from_secs(1),
            ..ResolvePolicy::PRODUCTION
        };
        assert_eq!(
            resolve_with(&client(), url(&format!("{base}/slow.pls")), short).await,
            Err(RadioClientError::Timeout)
        );
        service.finish().await;
    }

    #[tokio::test]
    async fn redirects_are_followed_within_the_public_policy() {
        let service = MockHttpService::start(vec![
            MockRoute::get("/old.pls").reply(
                MockResponse::status(StatusCode::TEMPORARY_REDIRECT)
                    .with_header(LOCATION, HeaderValue::from_static("/new.pls")),
            ),
            MockRoute::get("/new.pls").reply(with_type(
                MockResponse::text("[playlist]\nFile1=https://stream.example/redirected\n"),
                "audio/x-scpls",
            )),
            MockRoute::get("/missing.pls").reply(MockResponse::status(StatusCode::NOT_FOUND)),
        ])
        .await;
        let base = service.base_url();
        assert_eq!(
            resolve_with(
                &client(),
                url(&format!("{base}/old.pls")),
                ResolvePolicy::PRODUCTION
            )
            .await,
            Ok(url("https://stream.example/redirected"))
        );
        assert_eq!(
            resolve_with(
                &client(),
                url(&format!("{base}/missing.pls")),
                ResolvePolicy::PRODUCTION
            )
            .await,
            Err(RadioClientError::HttpStatus)
        );
        service.finish().await;
    }

    #[tokio::test]
    async fn nested_playlists_are_refused_not_followed() {
        let service = MockHttpService::start(vec![
            MockRoute::get("/outer.pls").reply(with_type(
                MockResponse::text("[playlist]\nFile1=http://127.0.0.1:9/inner.m3u\n"),
                "audio/x-scpls",
            )),
            MockRoute::get("/fallback.m3u").reply(MockResponse::text(
                "http://127.0.0.1:9/inner.pls\nhttp://127.0.0.1:9/inner.XSPF\n\
                 https://stream.example/live\n",
            )),
            MockRoute::get("/garbage.pls").reply(with_type(
                MockResponse::text("<html>hi</html>"),
                "text/html",
            )),
        ])
        .await;
        let base = service.base_url();
        assert_eq!(
            resolve_with(
                &client(),
                url(&format!("{base}/outer.pls")),
                ResolvePolicy::PRODUCTION
            )
            .await,
            Err(RadioClientError::InvalidResponse)
        );
        assert_eq!(
            resolve_with(
                &client(),
                url(&format!("{base}/fallback.m3u")),
                ResolvePolicy::PRODUCTION
            )
            .await,
            Ok(url("https://stream.example/live"))
        );
        assert_eq!(
            resolve_with(
                &client(),
                url(&format!("{base}/garbage.pls")),
                ResolvePolicy::PRODUCTION
            )
            .await,
            Err(RadioClientError::Parse)
        );
        // Exactly one request per resolution: nothing nested was fetched.
        assert_eq!(service.requests().len(), 3);
        service.finish().await;
    }

    #[tokio::test]
    async fn unsafe_station_urls_are_refused_before_any_request() {
        for station in [
            "file:///etc/passwd.pls",
            "https://user:pass@stream.example/list.pls",
            "https://stream.example/list.pls#top",
        ] {
            assert_eq!(
                resolve_with(&client(), url(station), ResolvePolicy::PRODUCTION).await,
                Err(RadioClientError::InvalidResponse),
                "{station}"
            );
        }
    }

    #[test]
    fn public_playlists_cannot_point_at_the_local_network() {
        let public = false;
        let entries = |values: &[&str]| values.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
        for local in [
            "http://127.0.0.1:8000/live",
            "http://localhost/live",
            "http://router.local/live",
            "http://10.0.0.2/live",
            "http://172.16.5.1/live",
            "http://192.168.1.1/live",
            "http://169.254.0.1/live",
            "http://100.64.0.1/live",
            "http://0.0.0.0/live",
            "http://[::1]/live",
            "http://[fd00::1]/live",
            "http://[fe80::1]/live",
            "http://[::ffff:192.168.0.1]/live",
        ] {
            assert_eq!(
                first_playable_entry(public, &entries(&[local])),
                None,
                "{local}"
            );
        }
        assert_eq!(
            first_playable_entry(
                public,
                &entries(&["http://192.168.1.1/live", "http://203.0.113.9:8000/live"])
            ),
            Some(url("http://203.0.113.9:8000/live"))
        );
        // A playlist served from the local network may name a local stream.
        let local = served_from_local_network(
            &url("http://192.168.1.10/listen.pls"),
            &url("http://192.168.1.10/listen.pls"),
        );
        assert_eq!(
            first_playable_entry(local, &entries(&["http://192.168.1.10:8000/live"])),
            Some(url("http://192.168.1.10:8000/live"))
        );
        // A redirect either way between the local network and the internet
        // makes the playlist public.
        for (saved, served) in [
            (
                "http://192.168.1.10/listen.pls",
                "https://radio.example/listen.pls",
            ),
            (
                "https://radio.example/listen.pls",
                "http://192.168.1.10/listen.pls",
            ),
        ] {
            assert!(
                !served_from_local_network(&url(saved), &url(served)),
                "{saved} -> {served}"
            );
        }
        assert!(!is_local_host(&url("http://100.128.0.1/")));
        assert!(!is_local_host(&url("http://[2001:db8::1]/")));
        assert!(!is_local_host(&url("http://radio.example.com/")));
    }

    #[test]
    fn failures_map_to_detail_free_backend_errors() {
        assert!(matches!(
            backend_error(RadioClientError::Timeout),
            BackendError::Timeout { duration_secs: 10 }
        ));
        for error in [RadioClientError::Transport, RadioClientError::HttpStatus] {
            assert!(matches!(
                backend_error(error),
                BackendError::ConnectionFailed { .. }
            ));
        }
        for error in [
            RadioClientError::BodyLimit,
            RadioClientError::Parse,
            RadioClientError::InvalidResponse,
        ] {
            assert!(matches!(
                backend_error(error),
                BackendError::ParseError { .. }
            ));
        }
        assert!(matches!(
            backend_error(RadioClientError::ClientConstruction),
            BackendError::Internal(_)
        ));
    }
}
