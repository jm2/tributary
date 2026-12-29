//! Custom internet-radio stations: the user's own saved stream URLs.
//!
//! A station is a stable random identity, a display name, and the URL the
//! user entered. The URL may name the stream itself or a station playlist
//! (`.pls`, `.m3u`, `.m3u8`, `.xspf`, `.asx`); playlists are resolved each
//! time the station plays (see [`super::resolve`]), so the stored URL is the
//! one the user typed and keeps working when a station rotates its servers.
//!
//! Every value crosses [`validate_station_name`] and [`validate_station_url`]
//! before it is stored, and again when a saved file is loaded, so a
//! hand-edited `radio_stations.json` cannot introduce a `file://` locator,
//! embedded credentials, or an unbounded name.

use std::sync::{Arc, PoisonError, RwLock};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::architecture::TrackId;

use super::client::validated_public_stream_url;

/// Most saved stations. The list is hand-curated; this only bounds a
/// damaged or hostile file.
pub const MAX_STATIONS: usize = 500;

/// Longest station name, in characters.
pub const MAX_STATION_NAME_CHARS: usize = 120;

/// Prefix that keeps custom station identities apart from Radio-Browser
/// station UUIDs inside the shared radio source.
const TRACK_ID_PREFIX: &str = "custom-station:";

/// Current `radio_stations.json` layout version.
const FILE_VERSION: u32 = 1;

/// One saved station.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CustomStation {
    /// Stable identity; editing a station keeps it.
    pub id: Uuid,
    /// Trimmed display name.
    pub name: String,
    /// Validated `http(s)` stream or station-playlist URL.
    pub url: String,
}

/// Why a name or URL typed into the station dialog was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StationInputError {
    /// Empty, too long, or containing control characters.
    Name,
    /// Not an `http(s)` URL with a host, or one carrying a user name,
    /// password, or fragment, or longer than a stream locator may be.
    Url,
}

impl CustomStation {
    /// A new station with a fresh identity.
    pub fn new(name: &str, url: &str) -> Result<Self, StationInputError> {
        Ok(Self {
            id: Uuid::new_v4(),
            name: validate_station_name(name)?,
            url: validate_station_url(url)?,
        })
    }

    /// This station with a new name and URL, keeping its identity.
    pub fn edited(&self, name: &str, url: &str) -> Result<Self, StationInputError> {
        Ok(Self {
            id: self.id,
            name: validate_station_name(name)?,
            url: validate_station_url(url)?,
        })
    }

    /// The opaque track identity this station has in the radio source.
    pub fn track_id(&self) -> TrackId {
        station_track_id(self.id)
    }

    fn is_valid(&self) -> bool {
        !self.id.is_nil()
            && validate_station_name(&self.name).as_deref() == Ok(self.name.as_str())
            && validate_station_url(&self.url).as_deref() == Ok(self.url.as_str())
    }
}

/// Trim a station name and check its bounds.
pub fn validate_station_name(raw: &str) -> Result<String, StationInputError> {
    let name = raw.trim();
    if name.is_empty()
        || name.chars().count() > MAX_STATION_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return Err(StationInputError::Name);
    }
    Ok(name.to_string())
}

/// Trim a station URL and apply the public stream locator rules: `http` or
/// `https`, a host, no user name, password or fragment, and a bounded length.
/// Returns the URL in its normalized spelling.
pub fn validate_station_url(raw: &str) -> Result<String, StationInputError> {
    let raw = raw.trim();
    if raw.chars().any(char::is_control) {
        // `Url::parse` silently drops tabs and newlines; refuse them instead.
        return Err(StationInputError::Url);
    }
    validated_public_stream_url(raw)
        .map(String::from)
        .map_err(|_| StationInputError::Url)
}

/// The track identity of the station `id`.
pub fn station_track_id(id: Uuid) -> TrackId {
    TrackId::remote(format!("{TRACK_ID_PREFIX}{id}"))
        .expect("a prefixed UUID is a bounded, non-empty track identity")
}

/// The station identity carried by a radio track identity, if it is one.
pub fn station_id_from_track_id(track_id: &str) -> Option<Uuid> {
    track_id
        .strip_prefix(TRACK_ID_PREFIX)
        .and_then(|id| Uuid::parse_str(id).ok())
        .filter(|id| !id.is_nil())
}

#[derive(Serialize, Deserialize)]
struct StationsFile {
    version: u32,
    #[serde(default)]
    stations: Vec<serde_json::Value>,
}

/// Parse `radio_stations.json`.
///
/// A file that is not the expected JSON shape is an error, so the caller can
/// set it aside. Individual entries that fail validation, repeat an earlier
/// identity, or exceed [`MAX_STATIONS`] are dropped; the second value counts
/// them.
pub fn parse_stations_file(raw: &str) -> Result<(Vec<CustomStation>, usize), serde_json::Error> {
    let file: StationsFile = serde_json::from_str(raw)?;
    let mut stations: Vec<CustomStation> = Vec::new();
    let mut dropped = 0;
    for value in file.stations {
        match serde_json::from_value::<CustomStation>(value) {
            Ok(station)
                if station.is_valid()
                    && stations.len() < MAX_STATIONS
                    && !stations.iter().any(|saved| saved.id == station.id) =>
            {
                stations.push(station);
            }
            _ => dropped += 1,
        }
    }
    Ok((stations, dropped))
}

/// Serialize stations for `radio_stations.json`.
pub fn serialize_stations_file(stations: &[CustomStation]) -> Vec<u8> {
    let file = StationsFile {
        version: FILE_VERSION,
        stations: stations
            .iter()
            .map(|station| serde_json::to_value(station).expect("a station serializes"))
            .collect(),
    };
    let mut json = serde_json::to_vec_pretty(&file).expect("the station file serializes");
    json.push(b'\n');
    json
}

/// The current station list, shared between the GTK side that edits it and
/// the radio adapter that publishes it as the "My Stations" view.
#[derive(Default)]
pub struct CustomStationCatalogue {
    stations: RwLock<Arc<[CustomStation]>>,
}

impl CustomStationCatalogue {
    /// Replace the whole list.
    pub fn replace(&self, stations: Vec<CustomStation>) {
        *self
            .stations
            .write()
            .unwrap_or_else(PoisonError::into_inner) = stations.into();
    }

    /// The list as it is now.
    pub fn snapshot(&self) -> Arc<[CustomStation]> {
        Arc::clone(&self.stations.read().unwrap_or_else(PoisonError::into_inner))
    }
}

impl std::fmt::Debug for CustomStationCatalogue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CustomStationCatalogue")
            .field("stations", &self.snapshot().len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_trimmed_bounded_and_never_empty() {
        assert_eq!(
            validate_station_name("  Radio One \n"),
            Ok("Radio One".into())
        );
        assert_eq!(validate_station_name(""), Err(StationInputError::Name));
        assert_eq!(validate_station_name(" \t "), Err(StationInputError::Name));
        assert_eq!(
            validate_station_name(&"é".repeat(MAX_STATION_NAME_CHARS)),
            Ok("é".repeat(MAX_STATION_NAME_CHARS))
        );
        assert_eq!(
            validate_station_name(&"x".repeat(MAX_STATION_NAME_CHARS + 1)),
            Err(StationInputError::Name)
        );
        assert_eq!(
            validate_station_name("Line\nBreak"),
            Err(StationInputError::Name)
        );
    }

    #[test]
    fn urls_follow_the_public_stream_rules() {
        assert_eq!(
            validate_station_url(" HTTPS://Stream.Example/live.pls "),
            Ok("https://stream.example/live.pls".into())
        );
        assert_eq!(
            validate_station_url("http://192.0.2.7:8000/stream?type=mp3"),
            Ok("http://192.0.2.7:8000/stream?type=mp3".into())
        );
        for refused in [
            "",
            "stream.example/live",
            "file:///home/user/radio.pls",
            "ftp://stream.example/live",
            "rtsp://stream.example/live",
            "https://user:secret@stream.example/live",
            "https://user@stream.example/live",
            "https://stream.example/live#fragment",
            "https://stream.ex\tample/live",
            "data:audio/mpeg;base64,AAAA",
            "javascript:alert(1)",
        ] {
            assert_eq!(
                validate_station_url(refused),
                Err(StationInputError::Url),
                "{refused:?}"
            );
        }
        assert_eq!(
            validate_station_url(&format!("https://a.example/{}", "x".repeat(16 * 1024))),
            Err(StationInputError::Url)
        );
    }

    #[test]
    fn the_url_bound_applies_to_the_spelling_that_is_stored() {
        // 6 KB of "é" fits the bound; percent-encoded it is 18 KB.
        let expands = format!("https://s.example/{}", "é".repeat(3000));
        assert!(expands.len() <= 16 * 1024);
        assert_eq!(
            CustomStation::new("Long", &expands).err(),
            Some(StationInputError::Url)
        );

        let fits = format!("https://s.example/{}", "é".repeat(100));
        let station = CustomStation::new("Short", &fits).expect("a short Unicode URL");
        assert!(station.url.contains("%C3%A9"), "{}", station.url);
        let (parsed, dropped) = parse_stations_file(
            std::str::from_utf8(&serialize_stations_file(std::slice::from_ref(&station))).unwrap(),
        )
        .expect("parse");
        assert_eq!((parsed, dropped), (vec![station], 0));
    }

    #[test]
    fn editing_keeps_the_identity() {
        let station = CustomStation::new("One", "https://one.example/").expect("valid");
        assert!(!station.id.is_nil());
        let edited = station
            .edited(" Two ", "https://two.example/live.m3u")
            .expect("valid edit");
        assert_eq!(edited.id, station.id);
        assert_eq!(edited.name, "Two");
        assert_eq!(edited.url, "https://two.example/live.m3u");
        assert_eq!(edited.track_id(), station.track_id());
        assert!(station.edited("", "https://two.example/").is_err());
        assert_ne!(
            CustomStation::new("One", "https://one.example/")
                .unwrap()
                .id,
            station.id
        );
    }

    #[test]
    fn track_identities_round_trip_and_reject_other_shapes() {
        let id = Uuid::new_v4();
        let track_id = station_track_id(id);
        assert_eq!(station_id_from_track_id(track_id.as_str()), Some(id));
        assert_eq!(station_id_from_track_id(&id.to_string()), None);
        assert_eq!(station_id_from_track_id("custom-station:not-a-uuid"), None);
        assert_eq!(
            station_id_from_track_id(&format!("custom-station:{}", Uuid::nil())),
            None
        );
        assert_eq!(station_id_from_track_id(""), None);
    }

    #[test]
    fn saved_files_round_trip() {
        let stations = vec![
            CustomStation::new("One", "https://one.example/").unwrap(),
            CustomStation::new("Two", "http://two.example/live.pls").unwrap(),
        ];
        let bytes = serialize_stations_file(&stations);
        let text = std::str::from_utf8(&bytes).expect("UTF-8 JSON");
        assert!(text.contains("\"version\": 1"));
        assert_eq!(parse_stations_file(text).expect("parses"), (stations, 0));
        assert_eq!(parse_stations_file("{\"version\":1}").unwrap(), (vec![], 0));
    }

    #[test]
    fn loading_drops_invalid_duplicate_and_excess_entries() {
        let id = Uuid::new_v4();
        let raw = serde_json::json!({
            "version": 1,
            "stations": [
                {"id": id, "name": "Good", "url": "https://good.example/"},
                {"id": id, "name": "Same id", "url": "https://dup.example/"},
                {"id": Uuid::nil(), "name": "Nil", "url": "https://nil.example/"},
                {"id": Uuid::new_v4(), "name": "", "url": "https://empty.example/"},
                {"id": Uuid::new_v4(), "name": "  Untrimmed  ", "url": "https://u.example/"},
                {"id": Uuid::new_v4(), "name": "Local file", "url": "file:///etc/passwd"},
                {"id": Uuid::new_v4(), "name": "Creds", "url": "https://u:p@x.example/"},
                {"id": "not-a-uuid", "name": "Bad id", "url": "https://bad.example/"},
                {"name": "No id", "url": "https://noid.example/"},
                42
            ]
        });
        let (stations, dropped) = parse_stations_file(&raw.to_string()).expect("shape parses");
        assert_eq!(stations.len(), 1);
        assert_eq!(stations[0].name, "Good");
        assert_eq!(dropped, 9);

        let many: Vec<_> = (0..MAX_STATIONS + 3)
            .map(|index| {
                serde_json::json!({
                    "id": Uuid::new_v4(),
                    "name": format!("S{index}"),
                    "url": format!("https://s{index}.example/")
                })
            })
            .collect();
        let raw = serde_json::json!({"version": 1, "stations": many});
        let (stations, dropped) = parse_stations_file(&raw.to_string()).unwrap();
        assert_eq!(stations.len(), MAX_STATIONS);
        assert_eq!(dropped, 3);

        for unreadable in [
            "",
            "[]",
            "{\"stations\": []}",
            "not json",
            "{\"version\": \"x\"}",
        ] {
            assert!(parse_stations_file(unreadable).is_err(), "{unreadable:?}");
        }
    }

    #[test]
    fn the_catalogue_publishes_whole_replacements() {
        let catalogue = CustomStationCatalogue::default();
        assert!(catalogue.snapshot().is_empty());
        let station = CustomStation::new("One", "https://one.example/").unwrap();
        catalogue.replace(vec![station.clone()]);
        let before = catalogue.snapshot();
        catalogue.replace(Vec::new());
        assert_eq!(&*before, std::slice::from_ref(&station));
        assert!(catalogue.snapshot().is_empty());
        assert_eq!(
            format!("{catalogue:?}"),
            "CustomStationCatalogue { stations: 0 }"
        );
    }
}
