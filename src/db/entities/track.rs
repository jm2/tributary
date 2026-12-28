//! SeaORM entity for the `tracks` table.

use sea_orm::entity::prelude::*;

/// The `tracks` table model.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "tracks")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: String,

    /// Display text for the file's location: exact when its native path is
    /// valid UTF-8, otherwise lossy, so two files may share it. Used only for
    /// presentation, sorting and search, never to find or open a file (#258).
    pub file_path: String,

    /// The authoritative, lossless key of the file's native path, unique
    /// among tracks (see `crate::local::native_path`).
    ///
    /// `NULL` marks a row kept from an older library whose stored text could
    /// not prove which file it named. Such a row keeps its rating, history
    /// and playlist entries, but has no file: it is never played, written,
    /// exported, matched to a file found by a scan, or removed by one.
    #[sea_orm(unique)]
    pub native_path: Option<Vec<u8>>,

    pub title: String,
    pub artist_name: String,
    pub album_artist_name: Option<String>,
    pub album_title: String,
    pub genre: Option<String>,
    pub composer: Option<String>,
    pub year: Option<i32>,
    pub track_number: Option<i32>,
    pub disc_number: Option<i32>,
    pub duration_secs: Option<i64>,
    pub bitrate_kbps: Option<i32>,
    pub sample_rate_hz: Option<i32>,
    pub format: Option<String>,
    pub play_count: i32,
    pub last_played_at_ms: Option<i64>,
    /// Tributary-owned whole-integer rating in 1..=100; `NULL` is unrated.
    pub rating: Option<i32>,
    pub date_added: String,
    pub date_modified: String,
    pub file_size_bytes: Option<i64>,
}

/// No relations for now (flat schema).
// sea-orm requires a `Relation` type even for an entity with no relations.
#[allow(clippy::empty_enums)]
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}

impl Model {
    /// The exact native path of this track's file, or `None` when the row has
    /// no file it can prove: a quarantined legacy row, or a key this build
    /// cannot read.
    pub fn native_file_path(&self) -> Option<std::path::PathBuf> {
        crate::local::native_path::decode(self.native_path.as_deref()?).ok()
    }
}
