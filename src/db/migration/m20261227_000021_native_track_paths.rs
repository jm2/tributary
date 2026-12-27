//! Migration: give every local track a lossless native-path key (#258).
//!
//! `tracks.file_path` used to be both the file's identity (`UNIQUE`) and its
//! display text, stored through a lossy conversion that turned every byte of
//! a name that was not valid UTF-8 into U+FFFD. Distinct files could collapse
//! to one row, and a stored path could name a different file.
//!
//! After this migration:
//!
//! - `tracks.native_path` (BLOB, unique) is the authoritative key, encoded by
//!   `crate::local::native_path`. It is the only thing used to find or open a
//!   track's file.
//! - `tracks.file_path` stays as display text and is no longer unique, so two
//!   files whose names render alike can both be in the library.
//!
//! Existing rows are backfilled from their stored text only where that text
//! proves the exact path: text without U+FFFD came from a name that was valid
//! UTF-8, so it is exact. Every other row is **quarantined**: it keeps its ID,
//! rating, play count, history and playlist entries, with `native_path`
//! `NULL`, so nothing treats it as a file, the scanner never deletes it or
//! reuses it for a file it finds, and playback refuses it. No filesystem
//! evidence (size, time, a lone similar name) is ever used to guess.
//!
//! SQLite cannot drop a `UNIQUE` column constraint in place, so `tracks` is
//! rebuilt. `playlist_entries.local_track_id` references `tracks(id)` with
//! `ON DELETE SET NULL`: dropping the old table with foreign keys enforced
//! would detach every playlist entry from its track. The rebuild therefore
//! runs on one dedicated connection with `PRAGMA foreign_keys = OFF` set
//! (and read back) before `BEGIN`, compares every playlist binding and every
//! copied row before `COMMIT`, and restores enforcement afterwards. A
//! connection whose restore cannot be verified is closed rather than returned
//! to the pool.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::sqlx::{
    self, pool::PoolConnection, AssertSqlSafe, Sqlite, SqliteConnection,
};
use sea_orm_migration::sea_orm::{DatabaseConnection, DatabaseExecutor};

use crate::local::native_path;

/// Temporary name of the table being built; never left behind.
const REBUILD_TABLE: &str = "tributary_tracks_native_path_rebuild";
/// Temporary snapshot of the playlist bindings, on the migration connection.
const BINDING_SNAPSHOT: &str = "temp.tributary_track_binding_snapshot";
const NATIVE_PATH_INDEX: &str = "idx_tracks_native_path";
const NATIVE_PATH_CHECK: &str = "ck_tracks_native_path";
/// Rows read per backfill page.
const BACKFILL_PAGE: i64 = 512;

/// Every `tracks` column the two schemas share, in table order.
const SHARED_COLUMNS: [&str; 21] = [
    "id",
    "file_path",
    "title",
    "artist_name",
    "album_title",
    "genre",
    "year",
    "track_number",
    "disc_number",
    "duration_secs",
    "bitrate_kbps",
    "sample_rate_hz",
    "format",
    "play_count",
    "date_added",
    "date_modified",
    "file_size_bytes",
    "album_artist_name",
    "composer",
    "last_played_at_ms",
    "rating",
];

/// The other indexes on `tracks`, recreated after the rebuild.
const SECONDARY_INDEXES: [(&str, &str); 3] = [
    ("idx_tracks_artist", "artist_name"),
    ("idx_tracks_album", "album_title"),
    ("idx_tracks_genre", "genre"),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TracksSchema {
    /// `file_path` unique, no native key: migrations 1–20.
    Legacy,
    /// `native_path` unique, `file_path` display text: this migration.
    Native,
}

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        migrate(manager, TracksSchema::Native).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        migrate(manager, TracksSchema::Legacy).await
    }
}

/// Check the native-key schema on every start, even when the ledger says
/// there is nothing to do: without its unique index, two rows could claim
/// one file.
pub(super) async fn revalidate(db: &DatabaseConnection) -> Result<(), DbErr> {
    let mut connection = acquire(db).await?;
    match current_schema(&mut connection).await? {
        TracksSchema::Native => validate_native_schema(&mut connection).await,
        TracksSchema::Legacy => Err(DbErr::Migration(
            "tracks has no native path key".to_string(),
        )),
    }
}

async fn migrate(manager: &SchemaManager<'_>, target: TracksSchema) -> Result<(), DbErr> {
    let DatabaseExecutor::Connection(db) = manager.get_connection() else {
        // Foreign keys can only be switched off outside a transaction.
        return Err(DbErr::Migration(
            "the native track path migration needs its own connection, not a transaction"
                .to_string(),
        ));
    };
    let mut connection = GuardedConnection::new(acquire(db).await?);
    let result = migrate_on(connection.get(), target).await;
    let restored = restore_foreign_keys(connection.get()).await;
    if restored.is_ok() {
        connection.release();
    }
    result.and(restored)
}

async fn acquire(db: &DatabaseConnection) -> Result<PoolConnection<Sqlite>, DbErr> {
    db.get_sqlite_connection_pool()
        .acquire()
        .await
        .map_err(sql_error)
}

/// A pool connection that is closed, not returned, unless foreign-key
/// enforcement was verifiably restored on it. This covers error and panic
/// paths alike: a connection with enforcement off never rejoins the pool.
struct GuardedConnection {
    connection: Option<PoolConnection<Sqlite>>,
    restored: bool,
}

impl GuardedConnection {
    const fn new(connection: PoolConnection<Sqlite>) -> Self {
        Self {
            connection: Some(connection),
            restored: false,
        }
    }

    fn get(&mut self) -> &mut SqliteConnection {
        self.connection
            .as_mut()
            .expect("the guarded connection is held until drop")
    }

    const fn release(&mut self) {
        self.restored = true;
    }
}

impl Drop for GuardedConnection {
    fn drop(&mut self) {
        if !self.restored {
            if let Some(connection) = self.connection.as_mut() {
                connection.close_on_drop();
            }
        }
    }
}

/// The whole migration on one connection: switch enforcement off and prove
/// it, then rebuild inside one transaction. The caller restores enforcement.
async fn migrate_on(connection: &mut SqliteConnection, target: TracksSchema) -> Result<(), DbErr> {
    let current = current_schema(connection).await?;
    if current == target {
        // Already applied (a lost ledger row, or a down that never ran up).
        return match target {
            TracksSchema::Native => validate_native_schema(connection).await,
            TracksSchema::Legacy => Ok(()),
        };
    }
    disable_foreign_keys(connection).await?;
    execute(connection, "BEGIN IMMEDIATE").await?;
    let result = rebuild(connection, target).await;
    let finished = match result {
        Ok(()) => execute(connection, "COMMIT").await,
        Err(error) => match execute(connection, "ROLLBACK").await {
            Ok(()) => Err(error),
            Err(rollback) => Err(DbErr::Migration(format!(
                "{error}; additionally failed to roll back the native track path migration: \
                 {rollback}"
            ))),
        },
    };
    // The snapshot lives in the connection's temp schema, outside the
    // rolled-back transaction's reach only if it was created; drop it either
    // way so a reused connection starts clean.
    let cleanup = execute(
        connection,
        &format!("DROP TABLE IF EXISTS {BINDING_SNAPSHOT}"),
    )
    .await;
    finished.and(cleanup)
}

/// Set `PRAGMA foreign_keys = OFF` and read it back. SQLite silently ignores
/// the pragma inside a transaction; a rebuild that went ahead anyway would
/// null every playlist binding, so anything but `0` aborts before any write.
async fn disable_foreign_keys(connection: &mut SqliteConnection) -> Result<(), DbErr> {
    execute(connection, "PRAGMA foreign_keys = OFF").await?;
    if foreign_keys_enabled(connection).await? {
        return Err(DbErr::Migration(
            "foreign key enforcement could not be suspended for the native track path rebuild"
                .to_string(),
        ));
    }
    Ok(())
}

/// Turn enforcement back on (every Tributary connection runs with it on) and
/// prove it, then check that no reference is dangling.
async fn restore_foreign_keys(connection: &mut SqliteConnection) -> Result<(), DbErr> {
    execute(connection, "PRAGMA foreign_keys = ON").await?;
    if !foreign_keys_enabled(connection).await? {
        return Err(DbErr::Migration(
            "foreign key enforcement could not be restored after the native track path rebuild"
                .to_string(),
        ));
    }
    require_no_foreign_key_violations(connection).await
}

async fn foreign_keys_enabled(connection: &mut SqliteConnection) -> Result<bool, DbErr> {
    let value: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
        .fetch_one(&mut *connection)
        .await
        .map_err(sql_error)?;
    Ok(value != 0)
}

async fn require_no_foreign_key_violations(connection: &mut SqliteConnection) -> Result<(), DbErr> {
    let violations = sqlx::query("PRAGMA foreign_key_check")
        .fetch_all(&mut *connection)
        .await
        .map_err(sql_error)?;
    if violations.is_empty() {
        Ok(())
    } else {
        Err(DbErr::Migration(format!(
            "{} foreign key violation(s) after the native track path rebuild",
            violations.len()
        )))
    }
}

/// Copy `tracks` into a table of the target shape, prove nothing was lost,
/// and swap it in. Runs inside the caller's transaction.
async fn rebuild(connection: &mut SqliteConnection, target: TracksSchema) -> Result<(), DbErr> {
    if target == TracksSchema::Legacy {
        require_lossless_downgrade(connection).await?;
    }
    snapshot_bindings(connection).await?;
    execute(connection, &table_sql(REBUILD_TABLE, target)).await?;
    let columns = SHARED_COLUMNS.join(", ");
    execute(
        connection,
        &format!("INSERT INTO {REBUILD_TABLE} ({columns}) SELECT {columns} FROM tracks"),
    )
    .await?;
    if target == TracksSchema::Native {
        backfill_native_paths(connection).await?;
    }
    require_identical_copy(connection).await?;

    execute(connection, "DROP TABLE tracks").await?;
    execute(
        connection,
        &format!("ALTER TABLE {REBUILD_TABLE} RENAME TO tracks"),
    )
    .await?;
    for (name, column) in SECONDARY_INDEXES {
        execute(
            connection,
            &format!("CREATE INDEX {name} ON tracks ({column})"),
        )
        .await?;
    }
    if target == TracksSchema::Native {
        execute(
            connection,
            &format!("CREATE UNIQUE INDEX {NATIVE_PATH_INDEX} ON tracks (native_path)"),
        )
        .await?;
        validate_native_schema(connection).await?;
    }
    require_bindings_unchanged(connection).await?;
    require_no_foreign_key_violations(connection).await
}

/// The canonical `tracks` definition. Column types and constraints match the
/// table migrations 1–20 built, so a later migration's check of an existing
/// column (the rating `CHECK`, for one) still holds.
fn table_sql(name: &str, schema: TracksSchema) -> String {
    let (file_path, native_path, native_check) = match schema {
        TracksSchema::Legacy => ("file_path varchar NOT NULL UNIQUE,", "", ""),
        TracksSchema::Native => (
            "file_path varchar NOT NULL,",
            "native_path blob NULL,",
            // A text value would compare unequal to the same bytes as a blob
            // and slip past the unique index, so only blobs are accepted.
            ",
            CONSTRAINT ck_tracks_native_path CHECK (
                native_path IS NULL
                OR (typeof(native_path) = 'blob' AND length(native_path) BETWEEN 2 AND 65537)
            )",
        ),
    };
    debug_assert!(schema == TracksSchema::Legacy || native_check.contains(NATIVE_PATH_CHECK));
    format!(
        "CREATE TABLE {name} (
            id varchar NOT NULL PRIMARY KEY,
            {file_path}
            {native_path}
            title varchar NOT NULL DEFAULT '',
            artist_name varchar NOT NULL DEFAULT '',
            album_title varchar NOT NULL DEFAULT '',
            genre varchar NULL,
            year integer NULL,
            track_number integer NULL,
            disc_number integer NULL,
            duration_secs integer NULL,
            bitrate_kbps integer NULL,
            sample_rate_hz integer NULL,
            format varchar NULL,
            play_count integer NOT NULL DEFAULT 0,
            date_added varchar NOT NULL,
            date_modified varchar NOT NULL,
            file_size_bytes integer NULL,
            album_artist_name varchar NULL,
            composer varchar NULL,
            last_played_at_ms bigint NULL,
            rating INTEGER NULL CHECK (rating IS NULL OR (typeof(rating) = 'integer' AND rating BETWEEN 1 AND 100)){native_check}
        )"
    )
}

/// Give each copied row its native key where its stored text proves it.
///
/// Rows are read in pages so a large library never sits in memory. Text with
/// U+FFFD proves nothing (§ module docs), so those rows keep `NULL`: they are
/// quarantined, never guessed.
async fn backfill_native_paths(connection: &mut SqliteConnection) -> Result<(), DbErr> {
    let mut after = String::new();
    loop {
        let page: Vec<(String, String)> = sqlx::query_as(trusted(format!(
            "SELECT id, file_path FROM {REBUILD_TABLE} WHERE id > ? ORDER BY id LIMIT ?"
        )))
        .bind(&after)
        .bind(BACKFILL_PAGE)
        .fetch_all(&mut *connection)
        .await
        .map_err(sql_error)?;
        let Some((last, _)) = page.last() else {
            break;
        };
        after = last.clone();
        for (id, file_path) in &page {
            if let Some(key) = native_path::encode_exact_display_text(file_path) {
                sqlx::query(trusted(format!(
                    "UPDATE {REBUILD_TABLE} SET native_path = ? WHERE id = ?"
                )))
                .bind(key)
                .bind(id)
                .execute(&mut *connection)
                .await
                .map_err(sql_error)?;
            }
        }
    }
    resolve_duplicate_keys(connection).await
}

/// Two old rows can name one file only through a non-canonical spelling
/// (`/music//a.flac` beside `/music/a.flac`). The row whose text is the
/// canonical path keeps the key; any other is quarantined rather than merged.
/// The old `file_path` was unique, so at most one row can be canonical.
async fn resolve_duplicate_keys(connection: &mut SqliteConnection) -> Result<(), DbErr> {
    let duplicates: Vec<Vec<u8>> = sqlx::query_scalar(trusted(format!(
        "SELECT native_path FROM {REBUILD_TABLE}
         WHERE native_path IS NOT NULL
         GROUP BY native_path HAVING COUNT(*) > 1"
    )))
    .fetch_all(&mut *connection)
    .await
    .map_err(sql_error)?;
    for key in duplicates {
        let canonical = native_path::decode(&key)
            .map(|path| native_path::display_text(&path))
            .map_err(|error| {
                DbErr::Migration(format!("a backfilled native path key is invalid: {error}"))
            })?;
        sqlx::query(trusted(format!(
            "UPDATE {REBUILD_TABLE} SET native_path = NULL
             WHERE native_path = ? AND file_path IS NOT ?"
        )))
        .bind(&key)
        .bind(&canonical)
        .execute(&mut *connection)
        .await
        .map_err(sql_error)?;
    }
    Ok(())
}

/// A downgrade is allowed only when the old schema can represent every row
/// exactly: no quarantined row (the old scanner would delete or reuse it),
/// and every key equal to its display text (the old code treats that text as
/// the file).
async fn require_lossless_downgrade(connection: &mut SqliteConnection) -> Result<(), DbErr> {
    let quarantined: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM tracks WHERE native_path IS NULL")
            .fetch_one(&mut *connection)
            .await
            .map_err(sql_error)?;
    if quarantined != 0 {
        return Err(DbErr::Migration(format!(
            "cannot downgrade {quarantined} track(s) whose file could not be identified exactly"
        )));
    }
    let mut after = String::new();
    loop {
        let page: Vec<(String, String, Vec<u8>)> = sqlx::query_as(
            "SELECT id, file_path, native_path FROM tracks WHERE id > ? ORDER BY id LIMIT ?",
        )
        .bind(&after)
        .bind(BACKFILL_PAGE)
        .fetch_all(&mut *connection)
        .await
        .map_err(sql_error)?;
        let Some((last, _, _)) = page.last() else {
            return Ok(());
        };
        after = last.clone();
        if page.iter().any(|(_, file_path, key)| {
            native_path::encode_exact_display_text(file_path).as_ref() != Some(key)
        }) {
            return Err(DbErr::Migration(
                "cannot downgrade a track whose file name the old schema cannot store exactly"
                    .to_string(),
            ));
        }
    }
}

/// Every shared column of every row must arrive unchanged.
async fn require_identical_copy(connection: &mut SqliteConnection) -> Result<(), DbErr> {
    let same = SHARED_COLUMNS
        .iter()
        .map(|column| format!("copy.{column} IS original.{column}"))
        .collect::<Vec<_>>()
        .join(" AND ");
    let original: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tracks")
        .fetch_one(&mut *connection)
        .await
        .map_err(sql_error)?;
    let copied: i64 = sqlx::query_scalar(trusted(format!("SELECT COUNT(*) FROM {REBUILD_TABLE}")))
        .fetch_one(&mut *connection)
        .await
        .map_err(sql_error)?;
    let identical: i64 = sqlx::query_scalar(trusted(format!(
        "SELECT COUNT(*) FROM tracks AS original
         JOIN {REBUILD_TABLE} AS copy ON copy.id = original.id AND {same}"
    )))
    .fetch_one(&mut *connection)
    .await
    .map_err(sql_error)?;
    if original == copied && copied == identical {
        Ok(())
    } else {
        Err(DbErr::Migration(format!(
            "the rebuilt tracks table differs from the original: \
             {original} row(s), {copied} copied, {identical} identical"
        )))
    }
}

/// Record every `(entry id, track id)` playlist binding before the old table
/// is dropped.
async fn snapshot_bindings(connection: &mut SqliteConnection) -> Result<(), DbErr> {
    execute(
        connection,
        &format!("DROP TABLE IF EXISTS {BINDING_SNAPSHOT}"),
    )
    .await?;
    execute(
        connection,
        &format!(
            "CREATE TABLE {BINDING_SNAPSHOT} AS
             SELECT id, local_track_id FROM playlist_entries WHERE local_track_id IS NOT NULL"
        ),
    )
    .await
}

/// The exact binding pairs must survive: none nulled, none moved to another
/// track, none swapped. Counting rows or bound track IDs cannot see a swap,
/// and `PRAGMA foreign_key_check` cannot see a nulled binding, so the pairs
/// themselves are compared.
async fn require_bindings_unchanged(connection: &mut SqliteConnection) -> Result<(), DbErr> {
    let before: i64 =
        sqlx::query_scalar(trusted(format!("SELECT COUNT(*) FROM {BINDING_SNAPSHOT}")))
            .fetch_one(&mut *connection)
            .await
            .map_err(sql_error)?;
    let after: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM playlist_entries WHERE local_track_id IS NOT NULL",
    )
    .fetch_one(&mut *connection)
    .await
    .map_err(sql_error)?;
    let kept: i64 = sqlx::query_scalar(trusted(format!(
        "SELECT COUNT(*) FROM {BINDING_SNAPSHOT} AS snapshot
         JOIN playlist_entries AS entry
           ON entry.id = snapshot.id AND entry.local_track_id = snapshot.local_track_id"
    )))
    .fetch_one(&mut *connection)
    .await
    .map_err(sql_error)?;
    if before == after && after == kept {
        Ok(())
    } else {
        Err(DbErr::Migration(format!(
            "playlist entries lost their tracks during the native track path rebuild: \
             {before} bound before, {after} after, {kept} unchanged"
        )))
    }
}

async fn current_schema(connection: &mut SqliteConnection) -> Result<TracksSchema, DbErr> {
    let columns = column_names(connection).await?;
    let shared: Vec<&str> = columns
        .iter()
        .map(String::as_str)
        .filter(|column| *column != "native_path")
        .collect();
    let mut expected = SHARED_COLUMNS.to_vec();
    let mut actual = shared.clone();
    expected.sort_unstable();
    actual.sort_unstable();
    if actual != expected {
        return Err(DbErr::Migration(format!(
            "tracks has unexpected columns for the native track path migration: {columns:?}"
        )));
    }
    if columns.len() == shared.len() {
        Ok(TracksSchema::Legacy)
    } else {
        Ok(TracksSchema::Native)
    }
}

async fn column_names(connection: &mut SqliteConnection) -> Result<Vec<String>, DbErr> {
    sqlx::query_scalar("SELECT name FROM pragma_table_info('tracks') ORDER BY cid")
        .fetch_all(&mut *connection)
        .await
        .map_err(sql_error)
}

/// The native schema's invariants: a nullable blob key with its type check,
/// a unique index on exactly that column, and no uniqueness left on the
/// display text.
async fn validate_native_schema(connection: &mut SqliteConnection) -> Result<(), DbErr> {
    let native: Option<(String, i64)> = sqlx::query_as(
        "SELECT type, \"notnull\" FROM pragma_table_info('tracks') WHERE name = 'native_path'",
    )
    .fetch_optional(&mut *connection)
    .await
    .map_err(sql_error)?;
    if !native.is_some_and(|(kind, not_null)| kind.eq_ignore_ascii_case("blob") && not_null == 0) {
        return Err(DbErr::Migration(
            "tracks.native_path must be a nullable blob".to_string(),
        ));
    }
    let table_sql: String = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'tracks'",
    )
    .fetch_one(&mut *connection)
    .await
    .map_err(sql_error)?;
    if !table_sql.contains(NATIVE_PATH_CHECK) {
        return Err(DbErr::Migration(
            "tracks.native_path lacks its blob type check".to_string(),
        ));
    }
    let unique_indexes: Vec<(String, String)> = sqlx::query_as(
        "SELECT list.name, info.name FROM pragma_index_list('tracks') AS list
         JOIN pragma_index_info(list.name) AS info
         WHERE list.\"unique\" = 1 AND list.partial = 0",
    )
    .fetch_all(&mut *connection)
    .await
    .map_err(sql_error)?;
    let native_unique = unique_indexes
        .iter()
        .any(|(index, column)| index == NATIVE_PATH_INDEX && column == "native_path");
    let index_columns: Vec<(String, i64)> = sqlx::query_as(
        "SELECT list.name, COUNT(*) FROM pragma_index_list('tracks') AS list
         JOIN pragma_index_info(list.name) AS info
         WHERE list.\"unique\" = 1 GROUP BY list.name",
    )
    .fetch_all(&mut *connection)
    .await
    .map_err(sql_error)?;
    let display_unique = unique_indexes
        .iter()
        .any(|(_, column)| column == "file_path");
    let native_index_is_single = index_columns
        .iter()
        .any(|(index, count)| index == NATIVE_PATH_INDEX && *count == 1);
    if !native_unique || !native_index_is_single || display_unique {
        return Err(DbErr::Migration(
            "tracks must be unique by native_path alone, not by display path".to_string(),
        ));
    }
    Ok(())
}

/// Mark a statement this module assembled from its own constants as safe.
/// No statement here ever interpolates data; values are always bound.
const fn trusted(sql: String) -> AssertSqlSafe<String> {
    AssertSqlSafe(sql)
}

async fn execute(connection: &mut SqliteConnection, sql: impl Into<String>) -> Result<(), DbErr> {
    sqlx::query(trusted(sql.into()))
        .execute(&mut *connection)
        .await
        .map(|_| ())
        .map_err(sql_error)
}

fn sql_error(error: sqlx::Error) -> DbErr {
    DbErr::Migration(format!("native track path migration: {error}"))
}

#[cfg(test)]
mod tests;
