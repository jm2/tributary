use std::path::Path;

use sea_orm_migration::sea_orm::{
    ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement, Value,
};

use super::*;
use crate::db::migration::Migrator;

const LOCAL_SOURCE_ID: &str = "dbae1f16-7921-5209-939e-ce3177ec7b57";
/// Migrations before this one.
const PREVIOUS_MIGRATIONS: u32 = 20;

/// Every column the rebuild must carry over, as comparable text.
type TrackRow = (
    String,
    String,
    String,
    i64,
    Option<i64>,
    Option<i64>,
    String,
    String,
    Option<i64>,
);

async fn legacy_database() -> DatabaseConnection {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("open in-memory database");
    Migrator::up(&db, Some(PREVIOUS_MIGRATIONS))
        .await
        .expect("apply the migrations before native track paths");
    db
}

/// Insert a row as migrations 1–20 stored it. An absolute `file_path` is
/// written Unix-style and stored as this platform's form of it.
async fn insert_track(db: &DatabaseConnection, id: &str, file_path: &str, rating: Option<i64>) {
    let file_path = if file_path.starts_with('/') {
        native_path::fixture_path(file_path)
    } else {
        file_path.to_owned()
    };
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO tracks (
             id, file_path, title, artist_name, album_title, play_count,
             last_played_at_ms, rating, date_added, date_modified, file_size_bytes
         ) VALUES (?, ?, ?, 'Artist', 'Album', 7, 1721234567890, ?,
                   '2026-01-01T00:00:00Z', '2026-02-01T00:00:00Z', 4096)",
        [
            id.into(),
            file_path.into(),
            format!("Title {id}").into(),
            rating.into(),
        ],
    ))
    .await
    .expect("insert legacy track");
}

async fn insert_playlist_entry(db: &DatabaseConnection, entry: &str, position: i32, track: &str) {
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT OR IGNORE INTO playlists (id, name, created_at, updated_at)
         VALUES ('playlist', 'Playlist', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        [],
    ))
    .await
    .expect("insert playlist");
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO playlist_entries (
             id, playlist_id, position, source_id, track_id, local_track_id,
             match_title, match_artist, match_album
         ) VALUES (?, 'playlist', ?, ?, ?, ?, 'Title', 'Artist', 'Album')",
        [
            entry.into(),
            position.into(),
            LOCAL_SOURCE_ID.into(),
            track.into(),
            track.into(),
        ],
    ))
    .await
    .expect("insert playlist entry");
}

async fn track_rows(db: &DatabaseConnection) -> Vec<TrackRow> {
    db.query_all_raw(Statement::from_string(
        DbBackend::Sqlite,
        "SELECT id, file_path, title, play_count, last_played_at_ms, rating,
                date_added, date_modified, file_size_bytes
         FROM tracks ORDER BY id",
    ))
    .await
    .expect("read tracks")
    .into_iter()
    .map(|row| {
        (
            row.try_get("", "id").unwrap(),
            row.try_get("", "file_path").unwrap(),
            row.try_get("", "title").unwrap(),
            row.try_get("", "play_count").unwrap(),
            row.try_get("", "last_played_at_ms").unwrap(),
            row.try_get("", "rating").unwrap(),
            row.try_get("", "date_added").unwrap(),
            row.try_get("", "date_modified").unwrap(),
            row.try_get("", "file_size_bytes").unwrap(),
        )
    })
    .collect()
}

async fn bindings(db: &DatabaseConnection) -> Vec<(String, Option<String>)> {
    db.query_all_raw(Statement::from_string(
        DbBackend::Sqlite,
        "SELECT id, local_track_id FROM playlist_entries ORDER BY id",
    ))
    .await
    .expect("read playlist bindings")
    .into_iter()
    .map(|row| {
        (
            row.try_get("", "id").unwrap(),
            row.try_get("", "local_track_id").unwrap(),
        )
    })
    .collect()
}

async fn native_key(db: &DatabaseConnection, id: &str) -> Option<Vec<u8>> {
    db.query_one_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "SELECT native_path FROM tracks WHERE id = ?",
        [id.into()],
    ))
    .await
    .expect("read native path")
    .expect("track exists")
    .try_get("", "native_path")
    .unwrap()
}

async fn schema(db: &DatabaseConnection) -> TracksSchema {
    let mut connection = acquire(db).await.expect("acquire connection");
    current_schema(&mut connection).await.expect("read schema")
}

async fn foreign_keys_on(db: &DatabaseConnection) -> bool {
    let mut connection = acquire(db).await.expect("acquire connection");
    foreign_keys_enabled(&mut connection)
        .await
        .expect("read foreign key setting")
}

async fn column_shapes(db: &DatabaseConnection) -> Vec<(String, String, i64, Option<String>)> {
    db.query_all_raw(Statement::from_string(
        DbBackend::Sqlite,
        "SELECT name, type, \"notnull\", dflt_value FROM pragma_table_info('tracks')
         WHERE name <> 'native_path' ORDER BY name",
    ))
    .await
    .expect("read column shapes")
    .into_iter()
    .map(|row| {
        (
            row.try_get("", "name").unwrap(),
            row.try_get::<String>("", "type").unwrap().to_lowercase(),
            row.try_get("", "notnull").unwrap(),
            row.try_get("", "dflt_value").unwrap(),
        )
    })
    .collect()
}

async fn insert_native_track(
    db: &DatabaseConnection,
    id: &str,
    file_path: &str,
    key: Value,
) -> Result<(), DbErr> {
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO tracks (id, file_path, native_path, title, artist_name, album_title,
                             play_count, date_added, date_modified)
         VALUES (?, ?, ?, 'T', 'A', 'B', 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        [id.into(), file_path.into(), key],
    ))
    .await
    .map(|_| ())
}

/// The key of a Unix-style fixture path, in this platform's form.
fn key(path: &str) -> Vec<u8> {
    native_path::encode(Path::new(&native_path::fixture_path(path))).expect("encodable")
}

#[tokio::test]
async fn upgrade_keeps_every_row_and_binding_and_quarantines_only_ambiguous_text() {
    let db = legacy_database().await;
    insert_track(&db, "exact", "/music/Album/01 Song.flac", Some(80)).await;
    insert_track(&db, "nfc", "/music/caf\u{e9}.flac", None).await;
    insert_track(&db, "nfd", "/music/cafe\u{301}.flac", Some(20)).await;
    insert_track(&db, "ambiguous", "/music/a\u{FFFD}.flac", Some(100)).await;
    insert_track(&db, "relative", "music/relative.flac", None).await;
    insert_playlist_entry(&db, "entry-exact", 0, "exact").await;
    insert_playlist_entry(&db, "entry-ambiguous", 1, "ambiguous").await;
    insert_playlist_entry(&db, "entry-nfd", 2, "nfd").await;
    insert_playlist_entry(&db, "entry-ambiguous-again", 3, "ambiguous").await;
    let rows_before = track_rows(&db).await;
    let bindings_before = bindings(&db).await;
    let shapes_before = column_shapes(&db).await;

    Migrator::up(&db, Some(1)).await.expect("migrate");

    assert_eq!(schema(&db).await, TracksSchema::Native);
    assert_eq!(track_rows(&db).await, rows_before);
    assert_eq!(bindings(&db).await, bindings_before);
    assert_eq!(column_shapes(&db).await, shapes_before);
    assert_eq!(
        native_key(&db, "exact").await,
        Some(key("/music/Album/01 Song.flac"))
    );
    assert_eq!(
        native_key(&db, "nfc").await,
        Some(key("/music/caf\u{e9}.flac"))
    );
    assert_eq!(
        native_key(&db, "nfd").await,
        Some(key("/music/cafe\u{301}.flac"))
    );
    assert_ne!(native_key(&db, "nfc").await, native_key(&db, "nfd").await);
    assert_eq!(native_key(&db, "ambiguous").await, None);
    // Text that is not an absolute path proves no file either.
    assert_eq!(native_key(&db, "relative").await, None);
    assert!(foreign_keys_on(&db).await);
    revalidate(&db).await.expect("canonical native schema");
}

#[tokio::test]
async fn native_keys_are_unique_blobs_while_display_text_may_repeat() {
    let db = legacy_database().await;
    Migrator::up(&db, Some(1)).await.expect("migrate");
    let display = "/music/a\u{FFFD}.flac";

    insert_native_track(&db, "ff", display, b"\x01/music/a\xff.flac".to_vec().into())
        .await
        .expect("an invalid-byte name");
    insert_native_track(&db, "fe", display, b"\x01/music/a\xfe.flac".to_vec().into())
        .await
        .expect("a second name with the same display text");
    insert_native_track(&db, "literal", display, key(display).into())
        .await
        .expect("a name that really contains U+FFFD");
    insert_native_track(&db, "quarantined", display, Value::Bytes(None))
        .await
        .expect("quarantined rows never compete for a key");

    assert!(
        insert_native_track(
            &db,
            "again",
            "/other",
            b"\x01/music/a\xff.flac".to_vec().into()
        )
        .await
        .is_err(),
        "two rows can never claim one native path"
    );
    assert!(
        insert_native_track(&db, "text", "/text", "\u{1}/text".into())
            .await
            .is_err(),
        "a text key would bypass the unique index"
    );
    assert!(
        insert_native_track(&db, "short", "/short", vec![1_u8].into())
            .await
            .is_err(),
        "a key holds at least its tag and one byte"
    );
}

#[tokio::test]
async fn non_canonical_duplicate_spellings_keep_only_the_canonical_row() {
    let db = legacy_database().await;
    insert_track(&db, "canonical", "/music/a.flac", Some(60)).await;
    insert_track(&db, "doubled", "/music//a.flac", Some(40)).await;
    insert_track(&db, "trailing", "/music/b.flac/", None).await;
    insert_track(&db, "dotted", "/music/./b.flac", None).await;

    Migrator::up(&db, Some(1)).await.expect("migrate");

    assert_eq!(
        native_key(&db, "canonical").await,
        Some(key("/music/a.flac"))
    );
    assert_eq!(native_key(&db, "doubled").await, None);
    // Neither spelling of b.flac is canonical, so neither is trusted.
    assert_eq!(native_key(&db, "trailing").await, None);
    assert_eq!(native_key(&db, "dotted").await, None);
}

#[tokio::test]
async fn backfill_pages_through_a_large_library() {
    let db = legacy_database().await;
    let rows = 3 * BACKFILL_PAGE + 7;
    for index in 0..rows {
        insert_track(
            &db,
            &format!("track-{index:05}"),
            &format!("/music/{index:05}.flac"),
            None,
        )
        .await;
    }
    Migrator::up(&db, Some(1)).await.expect("migrate");

    let keyed = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT COUNT(*) AS count FROM tracks WHERE native_path IS NOT NULL",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get::<i64>("", "count")
        .unwrap();
    assert_eq!(keyed, rows);
    assert_eq!(
        native_key(&db, "track-01542").await,
        Some(key("/music/01542.flac"))
    );
}

#[tokio::test]
async fn rerunning_the_applied_migration_changes_nothing() {
    let db = legacy_database().await;
    insert_track(&db, "exact", "/music/a.flac", Some(80)).await;
    insert_playlist_entry(&db, "entry", 0, "exact").await;
    Migrator::up(&db, Some(1)).await.expect("migrate");
    let rows = track_rows(&db).await;

    Migration
        .up(&SchemaManager::new(&db))
        .await
        .expect("rerun is a validated no-op");
    assert_eq!(track_rows(&db).await, rows);
    assert_eq!(native_key(&db, "exact").await, Some(key("/music/a.flac")));
}

#[tokio::test]
async fn startup_revalidation_refuses_a_missing_unique_key() {
    let db = legacy_database().await;
    assert!(revalidate(&db).await.is_err(), "a legacy table has no key");
    Migrator::up(&db, Some(1)).await.expect("migrate");
    db.execute_unprepared(&format!("DROP INDEX {NATIVE_PATH_INDEX}"))
        .await
        .unwrap();
    assert!(revalidate(&db).await.is_err());
    db.execute_unprepared(&format!(
        "CREATE INDEX {NATIVE_PATH_INDEX} ON tracks (native_path)"
    ))
    .await
    .unwrap();
    assert!(revalidate(&db).await.is_err(), "the index must be unique");
}

#[tokio::test]
async fn suspension_that_does_not_take_effect_aborts_before_any_write() {
    let db = legacy_database().await;
    insert_track(&db, "exact", "/music/a.flac", Some(80)).await;
    insert_playlist_entry(&db, "entry", 0, "exact").await;
    let rows = track_rows(&db).await;
    {
        let mut connection = acquire(&db).await.unwrap();
        // Inside a transaction SQLite ignores `PRAGMA foreign_keys`, so the
        // read-back still says on and the rebuild must not start.
        execute(&mut connection, "BEGIN").await.unwrap();
        let error = migrate_on(&mut connection, TracksSchema::Native)
            .await
            .expect_err("enforcement that cannot be suspended aborts");
        assert!(error.to_string().contains("could not be suspended"));
        execute(&mut connection, "ROLLBACK").await.unwrap();
    }
    assert_eq!(schema(&db).await, TracksSchema::Legacy);
    assert_eq!(track_rows(&db).await, rows);
    assert_eq!(
        bindings(&db).await,
        vec![("entry".to_string(), Some("exact".to_string()))]
    );
}

#[tokio::test]
async fn a_failure_after_the_old_table_is_dropped_restores_it_and_every_binding() {
    let db = legacy_database().await;
    insert_track(&db, "exact", "/music/a.flac", Some(80)).await;
    insert_track(&db, "ambiguous", "/music/a\u{FFFD}.flac", Some(100)).await;
    insert_playlist_entry(&db, "entry-exact", 0, "exact").await;
    insert_playlist_entry(&db, "entry-ambiguous", 1, "ambiguous").await;
    let rows = track_rows(&db).await;
    let pairs = bindings(&db).await;
    // An unrelated index already holding the new index's name makes the
    // final `CREATE UNIQUE INDEX` fail after `DROP TABLE tracks` ran.
    db.execute_unprepared(&format!(
        "CREATE INDEX {NATIVE_PATH_INDEX} ON playlist_entries (match_title)"
    ))
    .await
    .unwrap();

    Migrator::up(&db, Some(1))
        .await
        .expect_err("the injected failure stops the migration");

    assert_eq!(schema(&db).await, TracksSchema::Legacy);
    assert_eq!(track_rows(&db).await, rows);
    assert_eq!(bindings(&db).await, pairs);
    assert!(foreign_keys_on(&db).await);
    let leftover = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            format!("SELECT COUNT(*) AS count FROM sqlite_master WHERE name = '{REBUILD_TABLE}'"),
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get::<i64>("", "count")
        .unwrap();
    assert_eq!(leftover, 0);

    // Once the obstacle is gone the same database migrates normally.
    db.execute_unprepared(&format!("DROP INDEX {NATIVE_PATH_INDEX}"))
        .await
        .unwrap();
    Migrator::up(&db, Some(1)).await.expect("retry");
    assert_eq!(bindings(&db).await, pairs);
}

#[tokio::test]
async fn a_failure_before_the_copy_leaves_the_database_untouched() {
    let db = legacy_database().await;
    insert_track(&db, "exact", "/music/a.flac", Some(80)).await;
    insert_playlist_entry(&db, "entry", 0, "exact").await;
    db.execute_unprepared(&format!("CREATE TABLE {REBUILD_TABLE} (unrelated INTEGER)"))
        .await
        .unwrap();
    let rows = track_rows(&db).await;

    Migrator::up(&db, Some(1)).await.expect_err("name conflict");

    assert_eq!(schema(&db).await, TracksSchema::Legacy);
    assert_eq!(track_rows(&db).await, rows);
    assert!(foreign_keys_on(&db).await);
}

#[tokio::test]
async fn downgrade_restores_unique_display_paths_and_keeps_every_binding() {
    let db = legacy_database().await;
    insert_track(&db, "first", "/music/a.flac", Some(80)).await;
    insert_track(&db, "second", "/music/caf\u{e9}.flac", Some(20)).await;
    insert_playlist_entry(&db, "entry-first", 0, "first").await;
    insert_playlist_entry(&db, "entry-second", 1, "second").await;
    let shapes = column_shapes(&db).await;
    let table_sql_before = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT sql FROM sqlite_master WHERE name = 'tracks'",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get::<String>("", "sql")
        .unwrap();
    Migrator::up(&db, Some(1)).await.expect("migrate");
    let rows = track_rows(&db).await;
    let pairs = bindings(&db).await;

    Migration
        .down(&SchemaManager::new(&db))
        .await
        .expect("a lossless library downgrades");

    assert_eq!(schema(&db).await, TracksSchema::Legacy);
    assert_eq!(track_rows(&db).await, rows);
    assert_eq!(bindings(&db).await, pairs);
    assert_eq!(column_shapes(&db).await, shapes);
    assert!(foreign_keys_on(&db).await);
    assert!(table_sql_before.to_lowercase().contains("unique"));
    let duplicate = db
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "INSERT INTO tracks (id, file_path, title, artist_name, album_title, play_count,
                                 date_added, date_modified)
             VALUES ('dup', ?, '', '', '', 0, '', '')",
            [native_path::fixture_path("/music/a.flac").into()],
        ))
        .await;
    assert!(duplicate.is_err(), "the display path is unique again");

    // The ledger still lists this migration, so run its upgrade directly.
    Migration
        .up(&SchemaManager::new(&db))
        .await
        .expect("upgrade again");
    assert_eq!(native_key(&db, "first").await, Some(key("/music/a.flac")));
    assert_eq!(track_rows(&db).await, rows);
    assert_eq!(bindings(&db).await, pairs);
}

#[tokio::test]
async fn downgrade_refuses_rows_the_old_schema_cannot_hold_exactly() {
    let db = legacy_database().await;
    insert_track(&db, "ambiguous", "/music/a\u{FFFD}.flac", Some(100)).await;
    Migrator::up(&db, Some(1)).await.expect("migrate");
    let error = Migration
        .down(&SchemaManager::new(&db))
        .await
        .expect_err("a quarantined row cannot go back");
    assert!(error
        .to_string()
        .contains("could not be identified exactly"));
    assert_eq!(schema(&db).await, TracksSchema::Native);
    assert!(foreign_keys_on(&db).await);

    db.execute_unprepared("DELETE FROM tracks").await.unwrap();
    insert_native_track(
        &db,
        "invalid-bytes",
        "/music/a\u{FFFD}.flac",
        b"\x01/music/a\xff.flac".to_vec().into(),
    )
    .await
    .unwrap();
    let error = Migration
        .down(&SchemaManager::new(&db))
        .await
        .expect_err("a name the old schema stores lossily cannot go back");
    assert!(error.to_string().contains("cannot store exactly"));
    assert_eq!(schema(&db).await, TracksSchema::Native);
    assert_eq!(
        native_key(&db, "invalid-bytes").await,
        Some(b"\x01/music/a\xff.flac".to_vec())
    );
}

#[test]
fn the_rebuild_never_relies_on_legacy_alter_table() {
    // `legacy_alter_table` does not stop `ON DELETE` actions, so it is never a
    // substitute for suspending foreign keys.
    let source = include_str!("../m20261227_000021_native_track_paths.rs");
    assert!(!source.contains(concat!("legacy_", "alter_table")));
}
