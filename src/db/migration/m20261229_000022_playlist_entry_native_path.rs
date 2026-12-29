//! Migration: keep the exact native path of an unresolved imported playlist
//! entry (#258).
//!
//! An imported local entry that matches no track keeps its location for
//! later relinking. `match_file_path` is display text: for a name that is not
//! valid UTF-8 it is lossy, and text containing U+FFFD can't tell a lossy
//! rendering from a real name that contains U+FFFD, so it is never used as
//! path evidence. `match_native_path` holds the location's key, encoded by
//! `crate::local::native_path` like `tracks.native_path`, and reconciliation
//! consults it before anything else.
//!
//! The column is added in place: no rebuild, no foreign-key interaction. Like
//! `tracks.native_path`, only blobs are accepted, so a text value can never
//! stand in for a key. `down` drops it; an unresolved entry then relinks by
//! its display text and fingerprint, as before this migration.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const COLUMN: &str = "match_native_path";
const CHECK: &str = "ck_playlist_entries_match_native_path";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager.has_column("playlist_entries", COLUMN).await? {
            return Ok(());
        }
        manager
            .get_connection()
            .execute_unprepared(&format!(
                "ALTER TABLE playlist_entries ADD COLUMN {COLUMN} BLOB NULL
                 CONSTRAINT {CHECK} CHECK (
                     {COLUMN} IS NULL OR (
                         typeof({COLUMN}) = 'blob' AND length({COLUMN}) BETWEEN 2 AND 65537
                     )
                 )"
            ))
            .await
            .map(drop)
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if !manager.has_column("playlist_entries", COLUMN).await? {
            return Ok(());
        }
        manager
            .get_connection()
            .execute_unprepared(&format!(
                "ALTER TABLE playlist_entries DROP COLUMN {COLUMN}"
            ))
            .await
            .map(drop)
    }
}

#[cfg(test)]
mod tests {
    use sea_orm_migration::sea_orm::{
        ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement,
    };

    use super::*;
    use crate::db::migration::Migrator;

    const LOCAL_SOURCE_ID: &str = "dbae1f16-7921-5209-939e-ce3177ec7b57";

    async fn database_through(migrations: u32) -> DatabaseConnection {
        let db = Database::connect("sqlite::memory:")
            .await
            .expect("open in-memory database");
        Migrator::up(&db, Some(migrations))
            .await
            .expect("apply migrations");
        db
    }

    async fn insert_unresolved_entry(db: &DatabaseConnection) {
        db.execute_unprepared(
            "INSERT INTO playlists (id, name, created_at, updated_at)
             VALUES ('playlist', 'Imported', '2026-12-29T00:00:00Z', '2026-12-29T00:00:00Z')",
        )
        .await
        .expect("insert playlist");
        db.execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "INSERT INTO playlist_entries (id, playlist_id, position, source_id, match_file_path)
             VALUES ('entry', 'playlist', 0, ?, '/music/later.flac')",
            [LOCAL_SOURCE_ID.into()],
        ))
        .await
        .expect("insert unresolved entry");
    }

    async fn has_column(db: &DatabaseConnection) -> bool {
        SchemaManager::new(db)
            .has_column("playlist_entries", COLUMN)
            .await
            .expect("inspect playlist entry columns")
    }

    async fn set_key(db: &DatabaseConnection, value: sea_orm_migration::sea_orm::Value) -> bool {
        db.execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "UPDATE playlist_entries SET match_native_path = ? WHERE id = 'entry'",
            [value],
        ))
        .await
        .is_ok()
    }

    #[tokio::test]
    async fn up_adds_a_nullable_key_and_keeps_existing_entries() {
        let db = database_through(21).await;
        insert_unresolved_entry(&db).await;

        Migration
            .up(&SchemaManager::new(&db))
            .await
            .expect("add the key");

        assert!(has_column(&db).await);
        let row = db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT match_file_path, match_native_path FROM playlist_entries".to_string(),
            ))
            .await
            .expect("read entry")
            .expect("entry kept");
        assert_eq!(
            row.try_get::<Option<String>>("", "match_file_path")
                .expect("display path"),
            Some("/music/later.flac".to_string())
        );
        assert_eq!(
            row.try_get::<Option<Vec<u8>>>("", COLUMN).expect("key"),
            None
        );
    }

    #[tokio::test]
    async fn only_a_blob_of_key_length_is_stored() {
        let db = database_through(22).await;
        insert_unresolved_entry(&db).await;

        assert!(set_key(&db, b"\x01/music/later.flac".to_vec().into()).await);
        assert!(set_key(&db, Option::<Vec<u8>>::None.into()).await);
        assert!(
            !set_key(&db, "\x01/music/later.flac".into()).await,
            "text would compare unequal to the same bytes as a blob"
        );
        assert!(!set_key(&db, b"\x01".to_vec().into()).await, "a tag alone");
        assert!(
            !set_key(&db, vec![1_u8; 65_538].into()).await,
            "longer than any key"
        );
    }

    #[tokio::test]
    async fn down_drops_the_key_and_up_restores_it() {
        let db = database_through(22).await;
        insert_unresolved_entry(&db).await;
        assert!(set_key(&db, b"\x01/music/later.flac".to_vec().into()).await);

        Migration
            .down(&SchemaManager::new(&db))
            .await
            .expect("drop the key");
        assert!(!has_column(&db).await);
        Migration
            .down(&SchemaManager::new(&db))
            .await
            .expect("a second down is a no-op");

        Migration
            .up(&SchemaManager::new(&db))
            .await
            .expect("add the key again");
        Migration
            .up(&SchemaManager::new(&db))
            .await
            .expect("a second up is a no-op");
        assert!(has_column(&db).await);
    }
}
