use sea_orm::{
    sea_query::OnConflict, ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection,
    DbErr, EntityTrait, Order, PaginatorTrait, QueryFilter as _, QueryOrder, QuerySelect, Schema,
    Set, Statement,
};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::models::{
    asset::{AssetEntry, AssetKind},
    song::{Song as DomainSong, SongId, Source},
    tag::Tag,
    SongMetadata,
};

pub mod entity;

// ── QueryFilter ────────────────────────────────────────────────────

/// Basic query filter for song queries. Phase 3 will expand this with
/// the full search parser.
#[derive(Debug, Clone, Default)]
pub struct QueryFilter {
    pub order_by: Option<String>,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
    pub ids: Option<Vec<SongId>>,
    pub query: Option<String>,
}

// ── Table Initialization ──────────────────────────────────────────

macro_rules! create_table {
    ($db:expr, $schema:expr, $backend:expr, $entity:expr) => {{
        let mut stmt = $schema.create_table_from_entity($entity);
        stmt.if_not_exists();
        $db.execute($backend.build(&stmt)).await?;
    }};
}

async fn ensure_tables(db: &DatabaseConnection, data_dir: &Path) -> Result<(), DbErr> {
    let backend = db.get_database_backend();
    let schema = Schema::new(backend);

    create_table!(db, schema, backend, entity::song::Entity);
    create_table!(db, schema, backend, entity::song_path::Entity);
    create_table!(db, schema, backend, entity::song_source::Entity);
    create_table!(db, schema, backend, entity::tag::Entity);
    create_table!(db, schema, backend, entity::song_asset::Entity);
    create_table!(db, schema, backend, entity::setting::Entity);

    // CREATE TABLE IF NOT EXISTS never adds columns to an existing database,
    // so new columns are applied with an explicit ALTER TABLE migration.
    ensure_song_columns(db).await?;

    // Tag usage history is independent of the songs currently in the library.
    db.execute(Statement::from_string(
        backend,
        "CREATE TABLE IF NOT EXISTS tag_history (
            namespace TEXT NOT NULL,
            value TEXT NOT NULL,
            last_used TEXT NOT NULL,
            use_count INTEGER NOT NULL DEFAULT 1,
            PRIMARY KEY (namespace, value)
        )"
        .to_owned(),
    ))
    .await?;

    ensure_lyrics_fts(db).await?;
    migrate_storage(db, data_dir).await?;

    Ok(())
}

async fn table_exists(db: &DatabaseConnection, name: &str) -> Result<bool, DbErr> {
    let rows = db
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?",
            vec![name.to_string().into()],
        ))
        .await?;
    Ok(!rows.is_empty())
}

/// Full-text index over lyrics files. The index is derived: it can be rebuilt
/// from the files at any time.
async fn ensure_lyrics_fts(db: &DatabaseConnection) -> Result<(), DbErr> {
    let attempts = [
        "CREATE VIRTUAL TABLE IF NOT EXISTS lyrics_fts USING fts5(song_id UNINDEXED, text, tokenize='trigram')",
        "CREATE VIRTUAL TABLE IF NOT EXISTS lyrics_fts USING fts5(song_id UNINDEXED, text, tokenize='unicode61')",
    ];
    let mut last_error = None;
    for sql in attempts {
        match db
            .execute(Statement::from_string(DatabaseBackend::Sqlite, sql.to_owned()))
            .await
        {
            Ok(_) => return Ok(()),
            Err(error) => last_error = Some(error),
        }
    }
    // A SQLite build without FTS5 must not prevent the app from opening; lyrics
    // search simply returns no matches until the index is available.
    if let Some(error) = last_error {
        tracing::warn!("lyrics FTS unavailable: {error}");
    }
    Ok(())
}

/// Add columns introduced after the first release to existing databases.
async fn ensure_song_columns(db: &DatabaseConnection) -> Result<(), DbErr> {
    let backend = db.get_database_backend();
    let rows = db
        .query_all(Statement::from_string(
            backend,
            "PRAGMA table_info(songs)".to_owned(),
        ))
        .await?;
    let has_play_count = rows.iter().any(|row| {
        row.try_get_by_index::<String>(1)
            .map(|name| name == "play_count")
            .unwrap_or(false)
    });
    if !has_play_count {
        db.execute(Statement::from_string(
            backend,
            "ALTER TABLE songs ADD COLUMN play_count INTEGER NOT NULL DEFAULT 0".to_owned(),
        ))
        .await?;
    }
    Ok(())
}

async fn upsert_asset_row(
    db: &DatabaseConnection,
    song_id: &str,
    kind: AssetKind,
    path: &Path,
    size: u64,
    source: &str,
    last_used: u64,
    valid: bool,
    mtime: u64,
) -> Result<(), DbErr> {
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "INSERT INTO song_assets (song_id, kind, path, size, source, last_used, valid, mtime)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(song_id, kind) DO UPDATE SET
           path = excluded.path, size = excluded.size, source = excluded.source,
           last_used = excluded.last_used, valid = excluded.valid, mtime = excluded.mtime",
        vec![
            song_id.to_string().into(),
            kind.as_str().to_string().into(),
            path.to_string_lossy().to_string().into(),
            (size as i64).into(),
            source.to_string().into(),
            (last_used as i64).into(),
            (if valid { 1i64 } else { 0i64 }).into(),
            (mtime as i64).into(),
        ],
    ))
    .await?;
    Ok(())
}

fn file_identity(path: &Path) -> (u64, u64) {
    let Ok(meta) = std::fs::metadata(path) else {
        return (0, 0);
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    (meta.len(), mtime)
}

/// Move legacy cache files into assets/audio and move their rows into
/// song_assets. Runs once; the legacy table is dropped afterwards.
async fn migrate_cache_entries(db: &DatabaseConnection, data_dir: &Path) -> Result<(), DbErr> {
    if !table_exists(db, "cache_entries").await? {
        return Ok(());
    }
    let rows = db
        .query_all(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT song_id, path, size, source, last_used, valid
             FROM cache_entries ORDER BY valid DESC, last_used DESC"
                .to_owned(),
        ))
        .await?;

    let audio_dir = data_dir.join("assets").join("audio");
    let _ = std::fs::create_dir_all(&audio_dir);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);

    let mut seen = std::collections::HashSet::new();
    for row in rows {
        let song_id: String = row.try_get_by_index(0)?;
        if !seen.insert(song_id.clone()) {
            continue;
        }
        let old_path = PathBuf::from(row.try_get_by_index::<String>(1)?);
        let recorded_size: i64 = row.try_get_by_index(2).unwrap_or(0);
        let source: String = row.try_get_by_index(3).unwrap_or_default();
        let last_used: i64 = row.try_get_by_index(4).unwrap_or(now as i64);
        let valid: i64 = row.try_get_by_index(5).unwrap_or(1);

        let dest = audio_dir.join(format!("{song_id}.media"));
        if old_path != dest {
            if old_path.exists() {
                if dest.exists() {
                    let _ = std::fs::remove_file(&old_path);
                } else if std::fs::rename(&old_path, &dest).is_err() {
                    if std::fs::copy(&old_path, &dest).is_ok() {
                        let _ = std::fs::remove_file(&old_path);
                    }
                }
            }
        }

        let (size, mtime) = file_identity(&dest);
        let size = if size > 0 {
            size
        } else {
            recorded_size.max(0) as u64
        };
        let is_valid = valid != 0 && dest.exists();
        upsert_asset_row(
            db,
            &song_id,
            AssetKind::Audio,
            &dest,
            size,
            &source,
            last_used.max(0) as u64,
            is_valid,
            mtime,
        )
        .await?;
    }

    db.execute(Statement::from_string(
        DatabaseBackend::Sqlite,
        "DROP TABLE cache_entries".to_owned(),
    ))
    .await?;
    Ok(())
}

/// Move metadata.lyrics into assets/lyrics and build the FTS index.
async fn migrate_lyrics(db: &DatabaseConnection, data_dir: &Path) -> Result<(), DbErr> {
    let rows = db
        .query_all(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT song_id, metadata_json FROM songs".to_owned(),
        ))
        .await?;
    let lyrics_dir = data_dir.join("assets").join("lyrics");
    let _ = std::fs::create_dir_all(&lyrics_dir);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);

    for row in rows {
        let song_id: String = row.try_get_by_index(0)?;
        let raw: String = row.try_get_by_index(1)?;
        let Ok(mut value) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(object) = value.as_object_mut() else {
            continue;
        };
        let lyrics = object
            .get("lyrics")
            .and_then(Value::as_str)
            .map(str::to_string);

        if let Some(text) = lyrics.as_deref().filter(|text| !text.trim().is_empty()) {
            let path = lyrics_dir.join(format!("{song_id}.lrc"));
            if std::fs::write(&path, text).is_err() {
                // Keep the JSON value if the file cannot be written, so the
                // lyrics are not lost.
                continue;
            }
            let (size, mtime) = file_identity(&path);
            upsert_asset_row(
                db,
                &song_id,
                AssetKind::Lyrics,
                &path,
                size,
                "migrated",
                now,
                true,
                mtime,
            )
            .await?;
            let _ = db
                .execute(Statement::from_sql_and_values(
                    DatabaseBackend::Sqlite,
                    "DELETE FROM lyrics_fts WHERE song_id = ?",
                    vec![song_id.clone().into()],
                ))
                .await;
            let _ = db
                .execute(Statement::from_sql_and_values(
                    DatabaseBackend::Sqlite,
                    "INSERT INTO lyrics_fts (song_id, text) VALUES (?, ?)",
                    vec![song_id.clone().into(), text.to_string().into()],
                ))
                .await;
        }

        // Remove null/empty values too, not only migrated text.
        if object.remove("lyrics").is_some() {
            let updated = serde_json::to_string(&value).unwrap_or(raw);
            db.execute(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "UPDATE songs SET metadata_json = ? WHERE song_id = ?",
                vec![updated.into(), song_id.into()],
            ))
            .await?;
        }
    }
    Ok(())
}

/// Playlists are no longer part of the data model (lists are queries).
async fn migrate_playlists(db: &DatabaseConnection) -> Result<(), DbErr> {
    for sql in [
        "DROP TABLE IF EXISTS playlist_entries",
        "DROP TABLE IF EXISTS playlists",
    ] {
        db.execute(Statement::from_string(DatabaseBackend::Sqlite, sql.to_owned()))
            .await?;
    }
    Ok(())
}

/// Storage layout version. Bump when a migration must run again.
const STORAGE_VERSION: i64 = 2;

async fn storage_version(db: &DatabaseConnection) -> i64 {
    db.query_one(Statement::from_string(
        DatabaseBackend::Sqlite,
        "PRAGMA user_version".to_owned(),
    ))
    .await
    .ok()
    .flatten()
    .and_then(|row| row.try_get_by_index::<i64>(0).ok())
    .unwrap_or(0)
}

async fn migrate_storage(db: &DatabaseConnection, data_dir: &Path) -> Result<(), DbErr> {
    if storage_version(db).await >= STORAGE_VERSION {
        return Ok(());
    }
    migrate_cache_entries(db, data_dir).await?;
    migrate_lyrics(db, data_dir).await?;
    migrate_playlists(db).await?;
    db.execute(Statement::from_string(
        DatabaseBackend::Sqlite,
        format!("PRAGMA user_version = {STORAGE_VERSION}"),
    ))
    .await?;
    Ok(())
}

// ── Database ──────────────────────────────────────────────────────

/// Database wrapper providing an async SQLite connection via SeaORM.
/// `Clone` shares the underlying SeaORM connection pool (which is itself
/// an `Arc`), so cloning is cheap and safe.
#[derive(Clone)]
pub struct Database {
    pub(crate) conn: DatabaseConnection,
    pub(crate) data_dir: PathBuf,
}

impl Database {
    /// Open or create the database at the given path, run schema setup, enable WAL mode.
    pub async fn open(path: &Path) -> Result<Self, DbErr> {
        let url = format!("sqlite://{}?mode=rwc", path.display());
        let conn = sea_orm::Database::connect(&url).await?;

        conn.execute(Statement::from_string(
            conn.get_database_backend(),
            "PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;".to_owned(),
        ))
        .await?;

        let data_dir = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        ensure_tables(&conn, &data_dir).await?;

        Ok(Database { conn, data_dir })
    }

    /// Open an in-memory database (for testing).
    pub async fn open_in_memory() -> Result<Self, DbErr> {
        let conn = sea_orm::Database::connect("sqlite::memory:").await?;
        conn.execute(Statement::from_string(
            conn.get_database_backend(),
            "PRAGMA foreign_keys=ON;".to_owned(),
        ))
        .await?;
        // Tests never have legacy cache/playlist tables, so this directory is
        // only a placeholder for the migration helpers.
        let data_dir = std::env::temp_dir().join(format!("vide-db-{}", std::process::id()));
        ensure_tables(&conn, &data_dir).await?;
        Ok(Database { conn, data_dir })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub async fn schema_version(&self) -> i64 {
        storage_version(&self.conn).await
    }

    // ── Songs ─────────────────────────────────────────────────────

    /// Insert or replace a song and all its associated data.
    pub async fn upsert_song(&self, song: &DomainSong) -> Result<(), DbErr> {
        use entity::{song, song_path, song_source, tag};

        // `added_time` is a first-class column and the single source of truth.
        // Keep an existing value when the incoming song does not carry one
        // (re-scan, metadata rebuild, tag edits) and stamp brand-new rows, so
        // no code path can silently clear it.
        let added_time = match song
            .metadata
            .added_time
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(value) => value.to_string(),
            None => song::Entity::find_by_id(song.id.0.clone())
                .one(&self.conn)
                .await?
                .and_then(|row| row.added_time)
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(crate::infra::time::now_timestamp),
        };

        let mut metadata = song.metadata.clone();
        metadata.added_time = Some(added_time.clone());
        let meta_json = serde_json::to_string(&metadata).unwrap_or_default();

        // Upsert main song row
        let active = song::ActiveModel {
            song_id: Set(song.id.0.clone()),
            title: Set(song.title.clone()),
            artist: Set(song.artist.clone()),
            album: Set(song.album.clone()),
            duration: Set(song.metadata.duration),
            added_time: Set(Some(added_time)),
            metadata_json: Set(meta_json),
            // Never overwritten by an upsert: the column is authoritative and
            // only increment_play_count changes it.
            play_count: Set(0),
        };

        song::Entity::insert(active)
            .on_conflict(
                OnConflict::columns([song::Column::SongId])
                    .update_columns([
                        song::Column::Title,
                        song::Column::Artist,
                        song::Column::Album,
                        song::Column::Duration,
                        song::Column::AddedTime,
                        song::Column::MetadataJson,
                    ])
                    .to_owned(),
            )
            .exec(&self.conn)
            .await?;

        // Replace paths
        song_path::Entity::delete_many()
            .filter(song_path::Column::SongId.eq(&song.id.0))
            .exec(&self.conn)
            .await?;
        for path in &song.paths {
            let path_str = path.to_string_lossy().to_string();
            // A path belongs to exactly one song. If a file at this path was
            // re-indexed under a new id, move the path instead of leaving two
            // songs claiming it.
            song_path::Entity::delete_many()
                .filter(song_path::Column::Path.eq(&path_str))
                .filter(song_path::Column::SongId.ne(&song.id.0))
                .exec(&self.conn)
                .await?;
            song_path::Entity::insert(song_path::ActiveModel {
                song_id: Set(song.id.0.clone()),
                path: Set(path_str),
            })
            .exec(&self.conn)
            .await?;
        }

        // Replace sources
        song_source::Entity::delete_many()
            .filter(song_source::Column::SongId.eq(&song.id.0))
            .exec(&self.conn)
            .await?;
        for src in &song.sources {
            song_source::Entity::insert(song_source::ActiveModel {
                song_id: Set(song.id.0.clone()),
                platform: Set(src.platform.clone()),
                source_id: Set(src.id.clone()),
            })
            .exec(&self.conn)
            .await?;
        }

        // Replace tags
        tag::Entity::delete_many()
            .filter(tag::Column::SongId.eq(&song.id.0))
            .exec(&self.conn)
            .await?;
        for tag_item in &song.tags {
            tag::Entity::insert(tag::ActiveModel {
                song_id: Set(song.id.0.clone()),
                namespace: Set(tag_item.namespace.clone()),
                value: Set(tag_item.value.clone()),
            })
            .exec(&self.conn)
            .await?;
        }

        Ok(())
    }

    /// Remove path rows whose file no longer exists, then drop songs that have
    /// no paths, no sources and no user tags left.
    ///
    /// This replaces the old "delete every local song before rescanning"
    /// behaviour, which also wiped tags, playlist entries and cache rows for
    /// files that still existed. Songs that only lost a path keep their tags
    /// and can be re-linked when a drive is mounted again.
    ///
    /// Returns a pair: stale paths removed, then empty songs removed.
    pub async fn prune_missing_paths(&self, excludes: &[std::path::PathBuf]) -> Result<(u64, u64), DbErr> {
        use entity::{song_path, song_source};

        let rows = song_path::Entity::find().all(&self.conn).await?;
        let mut removed_paths = 0u64;
        // Songs whose path was removed because the user explicitly excluded
        // it are removed as a whole (including tags); a merely missing drive
        // keeps tagged songs around for re-linking.
        let mut excluded_songs = std::collections::HashSet::new();
        for row in rows {
            let path = Path::new(&row.path);
            let excluded = excludes.iter().any(|exclude| path.starts_with(exclude));
            if excluded || !path.exists() {
                song_path::Entity::delete_many()
                    .filter(song_path::Column::SongId.eq(&row.song_id))
                    .filter(song_path::Column::Path.eq(&row.path))
                    .exec(&self.conn)
                    .await?;
                if excluded {
                    excluded_songs.insert(row.song_id.clone());
                }
                removed_paths += 1;
            }
        }

        let mut removed_ids = std::collections::HashSet::new();
        let mut removed_songs = 0u64;

        // Explicitly excluded songs: remove even when they still have tags.
        for id in excluded_songs {
            let has_path = song_path::Entity::find()
                .filter(song_path::Column::SongId.eq(&id))
                .count(&self.conn)
                .await?
                > 0;
            let has_source = song_source::Entity::find()
                .filter(song_source::Column::SongId.eq(&id))
                .count(&self.conn)
                .await?
                > 0;
            if has_path || has_source {
                continue;
            }
            self.delete_song_cascade(&id).await?;
            removed_ids.insert(id);
            removed_songs += 1;
        }

        // Songs that lost their last path and have no source/tag. One query
        // instead of three count queries per song keeps the startup scan light.
        let statement = Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT song_id FROM songs WHERE NOT EXISTS (SELECT 1 FROM song_paths WHERE song_paths.song_id = songs.song_id) AND NOT EXISTS (SELECT 1 FROM song_sources WHERE song_sources.song_id = songs.song_id) AND NOT EXISTS (SELECT 1 FROM tags WHERE tags.song_id = songs.song_id)".to_string(),
        );
        let orphan_rows = self.conn.query_all(statement).await?;
        for row in orphan_rows {
            let id: String = row.try_get_by_index(0)?;
            if removed_ids.contains(&id) {
                continue;
            }
            self.delete_song_cascade(&id).await?;
            removed_songs += 1;
        }

        Ok((removed_paths, removed_songs))
    }



    /// Delete a song and every association row that points at it.
    pub async fn delete_song(&self, id: &SongId) -> Result<(), DbErr> {
        self.delete_song_cascade(&id.0).await
    }

    async fn delete_song_cascade(&self, id: &str) -> Result<(), DbErr> {
        use entity::{song, song_asset, song_path, song_source, tag};
        song_path::Entity::delete_many()
            .filter(song_path::Column::SongId.eq(id))
            .exec(&self.conn)
            .await?;
        song_source::Entity::delete_many()
            .filter(song_source::Column::SongId.eq(id))
            .exec(&self.conn)
            .await?;
        tag::Entity::delete_many()
            .filter(tag::Column::SongId.eq(id))
            .exec(&self.conn)
            .await?;
        song_asset::Entity::delete_many()
            .filter(song_asset::Column::SongId.eq(id))
            .exec(&self.conn)
            .await?;
        let _ = self
            .conn
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "DELETE FROM lyrics_fts WHERE song_id = ?",
                vec![id.to_string().into()],
            ))
            .await;
        song::Entity::delete_many()
            .filter(song::Column::SongId.eq(id))
            .exec(&self.conn)
            .await?;
        Ok(())
    }

    /// Load every local path → song id in one query (used by the scanner to
    /// avoid a database round-trip for every already-indexed file).
    pub async fn all_song_paths(&self) -> Result<HashMap<String, SongId>, DbErr> {
        use entity::song_path;
        let rows = song_path::Entity::find().all(&self.conn).await?;
        Ok(rows
            .into_iter()
            .map(|row| (row.path, SongId(row.song_id)))
            .collect())
    }

    /// Find the song that currently owns a local path.
    pub async fn find_song_id_by_path(&self, path: &str) -> Result<Option<SongId>, DbErr> {
        use entity::song_path;
        let row = song_path::Entity::find()
            .filter(song_path::Column::Path.eq(path))
            .one(&self.conn)
            .await?;
        Ok(row.map(|row| SongId(row.song_id)))
    }

    /// Retrieve a single song by ID, returning None if not found.
    pub async fn get_song(&self, id: &SongId) -> Result<Option<DomainSong>, DbErr> {
        use entity::{song, song_path, song_source, tag};

        let db_song = song::Entity::find()
            .filter(song::Column::SongId.eq(&id.0))
            .one(&self.conn)
            .await?;

        let db_song = match db_song {
            Some(s) => s,
            None => return Ok(None),
        };

        // Load paths
        let paths: Vec<std::path::PathBuf> = song_path::Entity::find()
            .filter(song_path::Column::SongId.eq(&id.0))
            .all(&self.conn)
            .await?
            .into_iter()
            .map(|row| std::path::PathBuf::from(row.path))
            .collect();

        // Load sources
        let sources: Vec<Source> = song_source::Entity::find()
            .filter(song_source::Column::SongId.eq(&id.0))
            .all(&self.conn)
            .await?
            .into_iter()
            .map(|row| Source {
                platform: row.platform,
                id: row.source_id,
            })
            .collect();

        // Load tags
        let tags: Vec<Tag> = tag::Entity::find()
            .filter(tag::Column::SongId.eq(&id.0))
            .all(&self.conn)
            .await?
            .into_iter()
            .map(|row| Tag {
                namespace: row.namespace,
                value: row.value,
            })
            .collect();

        let mut metadata: SongMetadata =
            serde_json::from_str(&db_song.metadata_json).unwrap_or_default();
        if metadata.duration.is_none() {
            metadata.duration = db_song.duration;
        }
        // The column wins: `metadata_json` is a compatibility copy.
        if db_song.added_time.is_some() {
            metadata.added_time = db_song.added_time.clone();
        }
        metadata.play_count = db_song.play_count.max(0) as u64;

        Ok(Some(DomainSong {
            id: SongId(db_song.song_id),
            title: db_song.title,
            artist: db_song.artist,
            album: db_song.album,
            tags,
            sources,
            paths,
            metadata,
        }))
    }


    /// Count one playback start for a song. The column is the single source
    /// of truth for the play count.
    pub async fn increment_play_count(&self, id: &SongId) -> Result<(), DbErr> {
        self.conn
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "UPDATE songs SET play_count = play_count + 1 WHERE song_id = ?",
                vec![id.0.clone().into()],
            ))
            .await?;
        Ok(())
    }

    /// Load tags, sources and paths for a batch of songs.
    ///
    /// The list/search commands used to return songs with these fields empty
    /// (only `get_song` loaded them), which broke local-file detection in the
    /// UI — "details" saw no paths and treated a local file as an unplayable
    /// online entry. Three batched queries keep this cheap for the full list.
    async fn attach_associations(&self, songs: &mut [DomainSong]) -> Result<(), DbErr> {
        use entity::{song_path, song_source, tag};

        if songs.is_empty() {
            return Ok(());
        }
        let ids: Vec<String> = songs.iter().map(|song| song.id.0.clone()).collect();
        // SQLite has a bound-parameter limit; chunk the id lists so a very
        // large library cannot overflow it.
        const CHUNK: usize = 500;

        let mut paths: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for chunk in ids.chunks(CHUNK) {
            for row in song_path::Entity::find()
                .filter(song_path::Column::SongId.is_in(chunk.to_vec()))
                .all(&self.conn)
                .await?
            {
                paths.entry(row.song_id).or_default().push(PathBuf::from(row.path));
            }
        }

        let mut sources: HashMap<String, Vec<Source>> = HashMap::new();
        for chunk in ids.chunks(CHUNK) {
            for row in song_source::Entity::find()
                .filter(song_source::Column::SongId.is_in(chunk.to_vec()))
                .all(&self.conn)
                .await?
            {
                sources.entry(row.song_id).or_default().push(Source {
                    platform: row.platform,
                    id: row.source_id,
                });
            }
        }

        let mut tags: HashMap<String, Vec<Tag>> = HashMap::new();
        for chunk in ids.chunks(CHUNK) {
            for row in tag::Entity::find()
                .filter(tag::Column::SongId.is_in(chunk.to_vec()))
                .all(&self.conn)
                .await?
            {
                tags.entry(row.song_id).or_default().push(Tag {
                    namespace: row.namespace,
                    value: row.value,
                });
            }
        }

        for song in songs.iter_mut() {
            if let Some(found) = paths.remove(&song.id.0) {
                song.paths = found;
            }
            if let Some(found) = sources.remove(&song.id.0) {
                song.sources = found;
            }
            if let Some(found) = tags.remove(&song.id.0) {
                song.tags = found;
            }
        }
        Ok(())
    }

    /// Query songs with an optional filter.
    pub async fn query_songs(&self, filter: &QueryFilter) -> Result<Vec<DomainSong>, DbErr> {
        use entity::song;

        let mut select = song::Entity::find();

        if let Some(ids) = &filter.ids {
            let id_strs: Vec<&str> = ids.iter().map(|id| id.0.as_str()).collect();
            select = select.filter(song::Column::SongId.is_in(id_strs));
        } else if let Some(q) = &filter.query {
            select = select.filter(
                sea_orm::Condition::any()
                    .add(song::Column::Title.contains(q))
                    .add(song::Column::Artist.contains(q))
                    .add(song::Column::Album.contains(q)),
            );
        }

        // Default ordering
        select = select.order_by(song::Column::AddedTime, Order::Desc);

        if let Some(l) = filter.limit {
            select = select.limit(l);
        }
        if let Some(o) = filter.offset {
            select = select.offset(o);
        }

        let db_songs = select.all(&self.conn).await?;

        let mut songs: Vec<DomainSong> = db_songs
            .into_iter()
            .map(|s| {
                let mut metadata: SongMetadata =
                    serde_json::from_str(&s.metadata_json).unwrap_or_default();
                if metadata.duration.is_none() {
                    metadata.duration = s.duration;
                }
                // The column wins: `metadata_json` is a compatibility copy.
                if s.added_time.is_some() {
                    metadata.added_time = s.added_time.clone();
                }
                metadata.play_count = s.play_count.max(0) as u64;
                DomainSong {
                    id: SongId(s.song_id),
                    title: s.title,
                    artist: s.artist,
                    album: s.album,
                    tags: Vec::new(),
                    sources: Vec::new(),
                    paths: Vec::new(),
                    metadata,
                }
            })
            .collect();

        self.attach_associations(&mut songs).await?;
        Ok(songs)
    }


    /// Escape LIKE metacharacters and turn a prefix into a prefix pattern.
    fn like_prefix(prefix: &str) -> String {
        let mut escaped = String::with_capacity(prefix.len() + 2);
        for ch in prefix.chars() {
            match ch {
                '%' | '_' | '\\' => {
                    escaped.push('\\');
                    escaped.push(ch);
                }
                _ => escaped.push(ch),
            }
        }
        escaped.push('%');
        escaped
    }

    /// Distinct values of a text-searchable field, for query autocomplete.
    /// Field names are matched against a fixed list; the prefix is always a
    /// bound parameter.
    pub async fn query_field_values(
        &self,
        field: &str,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<String>, DbErr> {
        // Prefix matching (not substring) so the list the editor shows really
        // starts with what was typed: a substring match would fill the LIMIT
        // with rows whose value starts with something else, and the completion
        // list would then appear to drop every later entry.
        let sql = match field {
            "id" => "SELECT DISTINCT song_id AS value FROM songs WHERE song_id LIKE ? ESCAPE '\\' ORDER BY song_id LIMIT ?",
            "title" => "SELECT DISTINCT title AS value FROM songs WHERE title LIKE ? ESCAPE '\\' ORDER BY title LIMIT ?",
            "artist" => "SELECT DISTINCT artist AS value FROM songs WHERE artist LIKE ? ESCAPE '\\' ORDER BY artist LIMIT ?",
            "album" => "SELECT DISTINCT album AS value FROM songs WHERE album LIKE ? ESCAPE '\\' ORDER BY album LIMIT ?",
            "source" => "SELECT DISTINCT platform AS value FROM song_sources WHERE platform LIKE ? ESCAPE '\\' ORDER BY platform LIMIT ?",
            "source_id" => "SELECT DISTINCT source_id AS value FROM song_sources WHERE source_id LIKE ? ESCAPE '\\' ORDER BY source_id LIMIT ?",
            "path" => "SELECT DISTINCT path AS value FROM song_paths WHERE path LIKE ? ESCAPE '\\' ORDER BY path LIMIT ?",
            "tags" => "SELECT DISTINCT namespace || ':' || value AS value FROM tags WHERE namespace || ':' || value LIKE ? ESCAPE '\\' ORDER BY value LIMIT ?",
            "file_name" => "SELECT DISTINCT json_extract(metadata_json, '$.file_name') AS value FROM songs WHERE json_extract(metadata_json, '$.file_name') LIKE ? ESCAPE '\\' ORDER BY value LIMIT ?",
            "notes" => "SELECT DISTINCT json_extract(metadata_json, '$.notes') AS value FROM songs WHERE json_extract(metadata_json, '$.notes') LIKE ? ESCAPE '\\' ORDER BY value LIMIT ?",
            "added_time" => "SELECT DISTINCT added_time AS value FROM songs WHERE added_time LIKE ? ESCAPE '\\' ORDER BY value LIMIT ?",
            _ => return Ok(Vec::new()),
        };
        let like = Self::like_prefix(prefix);
        let statement = Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            sql,
            vec![like.into(), (limit as i64).into()],
        );
        let rows = self.conn.query_all(statement).await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| row.try_get_by_index::<String>(0).ok())
            .filter(|value| !value.trim().is_empty())
            .collect())
    }

    /// Distinct values for a tag namespace, for namespace:value autocomplete.
    pub async fn tag_values(
        &self,
        namespace: &str,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<String>, DbErr> {
        let statement = Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT DISTINCT value FROM tags WHERE namespace = ? AND value LIKE ? ESCAPE '\\' ORDER BY value LIMIT ?",
            vec![
                namespace.to_string().into(),
                Self::like_prefix(prefix).into(),
                (limit as i64).into(),
            ],
        );
        let rows = self.conn.query_all(statement).await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| row.try_get_by_index::<String>(0).ok())
            .collect())
    }

    /// List songs in "My Library" — those with at least one local path
    /// OR at least one user tag. External search results without paths
    /// or tags are excluded.
    pub async fn list_library_songs(&self) -> Result<Vec<DomainSong>, DbErr> {
        use entity::{song, song_path, tag};
        use sea_orm::FromQueryResult;

        #[derive(FromQueryResult)]
        struct IdRow {
            song_id: String,
        }

        let path_ids: Vec<String> = song_path::Entity::find()
            .select_only()
            .column(song_path::Column::SongId)
            .distinct()
            .into_model::<IdRow>()
            .all(&self.conn)
            .await?
            .into_iter()
            .map(|r| r.song_id)
            .collect();

        let tag_ids: Vec<String> = tag::Entity::find()
            .select_only()
            .column(tag::Column::SongId)
            .distinct()
            .into_model::<IdRow>()
            .all(&self.conn)
            .await?
            .into_iter()
            .map(|r| r.song_id)
            .collect();

        let mut all_ids: Vec<String> = Vec::with_capacity(path_ids.len() + tag_ids.len());
        all_ids.extend(path_ids);
        all_ids.extend(tag_ids);
        all_ids.sort();
        all_ids.dedup();

        if all_ids.is_empty() {
            return Ok(Vec::new());
        }

        let db_songs = song::Entity::find()
            .filter(song::Column::SongId.is_in(all_ids))
            .order_by(song::Column::AddedTime, Order::Desc)
            .all(&self.conn)
            .await?;

        let mut songs: Vec<DomainSong> = db_songs
            .into_iter()
            .map(|s| {
                let mut metadata: SongMetadata =
                    serde_json::from_str(&s.metadata_json).unwrap_or_default();
                if metadata.duration.is_none() {
                    metadata.duration = s.duration;
                }
                // The column wins: `metadata_json` is a compatibility copy.
                if s.added_time.is_some() {
                    metadata.added_time = s.added_time.clone();
                }
                metadata.play_count = s.play_count.max(0) as u64;
                DomainSong {
                    id: SongId(s.song_id),
                    title: s.title,
                    artist: s.artist,
                    album: s.album,
                    tags: Vec::new(),
                    sources: Vec::new(),
                    paths: Vec::new(),
                    metadata,
                }
            })
            .collect();

        self.attach_associations(&mut songs).await?;
        Ok(songs)
    }

    // ── Assets ────────────────────────────────────────────────────

    /// Insert or replace one asset row (audio/lyrics/cover).
    pub async fn upsert_asset(&self, entry: &AssetEntry) -> Result<(), DbErr> {
        use entity::song_asset;

        song_asset::Entity::insert(song_asset::ActiveModel {
            song_id: Set(entry.song_id.0.clone()),
            kind: Set(entry.kind.as_str().to_string()),
            path: Set(entry.path.to_string_lossy().to_string()),
            size: Set(entry.size as i64),
            source: Set(entry.source.clone()),
            last_used: Set(entry.last_used as i64),
            valid: Set(if entry.valid { 1 } else { 0 }),
            mtime: Set(entry.mtime as i64),
        })
        .on_conflict(
            OnConflict::columns([song_asset::Column::SongId, song_asset::Column::Kind])
                .update_columns([
                    song_asset::Column::Path,
                    song_asset::Column::Size,
                    song_asset::Column::Source,
                    song_asset::Column::LastUsed,
                    song_asset::Column::Valid,
                    song_asset::Column::Mtime,
                ])
                .to_owned(),
        )
        .exec(&self.conn)
        .await?;
        Ok(())
    }

    fn asset_from_model(row: entity::song_asset::Model) -> AssetEntry {
        AssetEntry {
            song_id: SongId(row.song_id),
            kind: AssetKind::parse(&row.kind).unwrap_or(AssetKind::Audio),
            path: PathBuf::from(row.path),
            size: row.size.max(0) as u64,
            source: row.source,
            last_used: row.last_used.max(0) as u64,
            valid: row.valid != 0,
            mtime: row.mtime.max(0) as u64,
        }
    }

    /// All assets for one song, ordered by kind.
    pub async fn get_assets(&self, song_id: &SongId) -> Result<Vec<AssetEntry>, DbErr> {
        use entity::song_asset;

        let rows = song_asset::Entity::find()
            .filter(song_asset::Column::SongId.eq(&song_id.0))
            .all(&self.conn)
            .await?;
        Ok(rows.into_iter().map(Self::asset_from_model).collect())
    }

    pub async fn get_asset(
        &self,
        song_id: &SongId,
        kind: AssetKind,
    ) -> Result<Option<AssetEntry>, DbErr> {
        use entity::song_asset;

        let row = song_asset::Entity::find()
            .filter(song_asset::Column::SongId.eq(&song_id.0))
            .filter(song_asset::Column::Kind.eq(kind.as_str()))
            .one(&self.conn)
            .await?;
        Ok(row.map(Self::asset_from_model))
    }

    pub async fn delete_asset(&self, song_id: &SongId, kind: AssetKind) -> Result<(), DbErr> {
        use entity::song_asset;

        song_asset::Entity::delete_many()
            .filter(song_asset::Column::SongId.eq(&song_id.0))
            .filter(song_asset::Column::Kind.eq(kind.as_str()))
            .exec(&self.conn)
            .await?;
        Ok(())
    }

    /// Delete every asset row for a song (used by cascade deletes).
    pub async fn delete_assets_for_song(&self, song_id: &SongId) -> Result<(), DbErr> {
        use entity::song_asset;

        song_asset::Entity::delete_many()
            .filter(song_asset::Column::SongId.eq(&song_id.0))
            .exec(&self.conn)
            .await?;
        Ok(())
    }

    pub async fn list_assets(&self) -> Result<Vec<AssetEntry>, DbErr> {
        use entity::song_asset;

        let rows = song_asset::Entity::find().all(&self.conn).await?;
        Ok(rows.into_iter().map(Self::asset_from_model).collect())
    }

    // ── Settings ──────────────────────────────────────────────────

    /// Update a setting value. Value is serialized as JSON.
    pub async fn update_setting(&self, key: &str, value: &Value) -> Result<(), DbErr> {
        use entity::setting;

        let val_str = serde_json::to_string(value).unwrap_or_default();

        setting::Entity::insert(setting::ActiveModel {
            key: Set(key.to_string()),
            value: Set(val_str),
        })
        .on_conflict(
            OnConflict::columns([setting::Column::Key])
                .update_columns([setting::Column::Value])
                .to_owned(),
        )
        .exec(&self.conn)
        .await?;

        Ok(())
    }

    /// Get a setting value, deserialized from JSON.
    pub async fn get_setting(&self, key: &str) -> Result<Option<Value>, DbErr> {
        use entity::setting;

        let result = setting::Entity::find()
            .filter(setting::Column::Key.eq(key))
            .one(&self.conn)
            .await?;

        match result {
            Some(row) => Ok(serde_json::from_str(&row.value).ok()),
            None => Ok(None),
        }
    }

    // ── Asset bulk helpers ────────────────────────────────────────

    /// Valid assets of one kind, least recently used first.
    pub async fn list_assets_lru(&self, kind: AssetKind) -> Result<Vec<AssetEntry>, DbErr> {
        use entity::song_asset;

        let rows = song_asset::Entity::find()
            .filter(song_asset::Column::Kind.eq(kind.as_str()))
            .filter(song_asset::Column::Valid.eq(1))
            .order_by(song_asset::Column::LastUsed, Order::Asc)
            .all(&self.conn)
            .await?;
        Ok(rows.into_iter().map(Self::asset_from_model).collect())
    }

    /// Drop assets, optionally filtered by kind. Returns removed row count.
    pub async fn delete_all_assets(&self, kind: Option<AssetKind>) -> Result<u64, DbErr> {
        use entity::song_asset;

        let mut query = song_asset::Entity::delete_many();
        if let Some(kind) = kind {
            query = query.filter(song_asset::Column::Kind.eq(kind.as_str()));
        }
        let result = query.exec(&self.conn).await?;
        Ok(result.rows_affected)
    }

    pub async fn delete_invalid_assets(&self) -> Result<u64, DbErr> {
        use entity::song_asset;

        let result = song_asset::Entity::delete_many()
            .filter(song_asset::Column::Valid.eq(0))
            .exec(&self.conn)
            .await?;
        Ok(result.rows_affected)
    }

    /// Replace the derived FTS row for one song.
    pub async fn upsert_lyrics_index(&self, song_id: &SongId, text: &str) -> Result<(), DbErr> {
        let _ = self
            .conn
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "DELETE FROM lyrics_fts WHERE song_id = ?",
                vec![song_id.0.clone().into()],
            ))
            .await;
        let _ = self
            .conn
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "INSERT INTO lyrics_fts (song_id, text) VALUES (?, ?)",
                vec![song_id.0.clone().into(), text.to_string().into()],
            ))
            .await;
        Ok(())
    }

    /// Run an FTS5 MATCH query and return the matching song ids.
    pub async fn search_lyrics(&self, match_query: &str) -> Result<Vec<String>, DbErr> {
        let rows = self
            .conn
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "SELECT song_id FROM lyrics_fts WHERE lyrics_fts MATCH ?",
                vec![match_query.to_string().into()],
            ))
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| row.try_get_by_index::<String>(0).ok())
            .collect())
    }

    pub async fn delete_lyrics_index(&self, song_id: &SongId) -> Result<(), DbErr> {
        let _ = self
            .conn
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "DELETE FROM lyrics_fts WHERE song_id = ?",
                vec![song_id.0.clone().into()],
            ))
            .await;
        Ok(())
    }

    /// Clear the derived lyrics index (files are untouched).
    pub async fn clear_lyrics_fts(&self) -> Result<(), DbErr> {
        let _ = self
            .conn
            .execute(Statement::from_string(
                DatabaseBackend::Sqlite,
                "DELETE FROM lyrics_fts".to_owned(),
            ))
            .await;
        Ok(())
    }

    /// Raw metadata_json for every song — enough to count text caches without
    /// loading tags, sources and paths for the whole library.
    pub async fn list_metadata_json(&self) -> Result<Vec<String>, DbErr> {
        use entity::song;

        let rows = song::Entity::find()
            .select_only()
            .column(song::Column::MetadataJson)
            .into_tuple::<(String,)>()
            .all(&self.conn)
            .await?;
        Ok(rows.into_iter().map(|(json,)| json).collect())
    }

    // ── Search Presets ─────────────────────────────────────────────

    const SEARCH_PRESETS_KEY: &'static str = "search_presets";

    /// List all saved search presets, in insertion order.
    pub async fn list_search_presets(&self) -> Result<Vec<crate::models::SearchPreset>, DbErr> {
        match self.get_setting(Self::SEARCH_PRESETS_KEY).await? {
            Some(val) => Ok(serde_json::from_value(val).unwrap_or_default()),
            None => Ok(Vec::new()),
        }
    }

    /// Replace the full set of search presets.
    pub async fn save_search_presets(
        &self,
        presets: &[crate::models::SearchPreset],
    ) -> Result<(), DbErr> {
        self.update_setting(Self::SEARCH_PRESETS_KEY, &serde_json::to_value(presets).unwrap())
            .await
    }

    /// Get the ID of the last-selected search preset, if any.
    pub async fn get_last_search_preset(&self) -> Result<Option<String>, DbErr> {
        match self.get_setting("last_search_preset").await? {
            Some(val) => Ok(val.as_str().map(str::to_string)),
            None => Ok(None),
        }
    }

    /// Persist the last-selected search preset ID.
    pub async fn set_last_search_preset(&self, id: &str) -> Result<(), DbErr> {
        self.update_setting("last_search_preset", &serde_json::json!(id)).await
    }

    // ── App Settings ──────────────────────────────────────────────

    const SETTINGS_KEY: &'static str = "video_settings";

    /// Remember a tag the user added so the editor can offer it later.
    pub async fn record_tag_history(&self, namespace: &str, value: &str) -> Result<(), DbErr> {
        self.conn
            .execute(Statement::from_sql_and_values(
                self.conn.get_database_backend(),
                "INSERT INTO tag_history (namespace, value, last_used, use_count)
                 VALUES (?, ?, ?, 1)
                 ON CONFLICT(namespace, value) DO UPDATE SET
                   last_used = excluded.last_used,
                   use_count = tag_history.use_count + 1",
                [
                    namespace.to_string().into(),
                    value.to_string().into(),
                    crate::infra::time::now_precise().into(),
                ],
            ))
            .await?;
        Ok(())
    }

    /// Forget one tag from the usage history (it stays on the songs).
    pub async fn remove_tag_history(&self, namespace: &str, value: &str) -> Result<(), DbErr> {
        self.conn
            .execute(Statement::from_sql_and_values(
                self.conn.get_database_backend(),
                "DELETE FROM tag_history WHERE namespace = ? AND value = ?",
                [namespace.to_string().into(), value.to_string().into()],
            ))
            .await?;
        Ok(())
    }

    /// Most recently used tags, newest first.
    pub async fn list_tag_history(&self, limit: u64) -> Result<Vec<Tag>, DbErr> {
        use sea_orm::FromQueryResult;

        #[derive(FromQueryResult)]
        struct HistoryRow {
            namespace: String,
            value: String,
        }

        let rows = HistoryRow::find_by_statement(Statement::from_sql_and_values(
            self.conn.get_database_backend(),
            "SELECT namespace, value FROM tag_history
             ORDER BY last_used DESC, use_count DESC, namespace, value
             LIMIT ?",
            [(limit.min(200) as i64).into()],
        ))
        .all(&self.conn)
        .await?;

        Ok(rows
            .into_iter()
            .map(|row| Tag {
                namespace: row.namespace,
                value: row.value,
            })
            .collect())
    }

    /// Load the full app settings, merging stored value over defaults.
    pub async fn load_app_settings(&self) -> Result<crate::models::AppSettings, DbErr> {
        let defaults = crate::models::AppSettings::default();
        match self.get_setting(Self::SETTINGS_KEY).await? {
            Some(val) => {
                let mut s: crate::models::AppSettings = serde_json::from_value(val).unwrap_or_default();
                // Backfill any fields missing from older saved data.
                if s.font_family.is_empty() {
                    s.font_family = defaults.font_family;
                }
                if s.desktop_lyrics_position.is_empty() {
                    s.desktop_lyrics_position = defaults.desktop_lyrics_position;
                }
                // Migrate starter stylesheets that still document the old
                // language-keyed classes. Custom user CSS is left alone.
                if s.desktop_lyrics_css.contains("class=\"english\"") {
                    s.desktop_lyrics_css = defaults.desktop_lyrics_css;
                }
                if s.detail_lyrics_css.contains("class=\"english\"") {
                    s.detail_lyrics_css = defaults.detail_lyrics_css;
                }
                Ok(s)
            }
            None => Ok(defaults),
        }
    }

    /// Persist the full app settings object.
    pub async fn save_app_settings(&self, settings: &crate::models::AppSettings) -> Result<(), DbErr> {
        self.update_setting(Self::SETTINGS_KEY, &serde_json::to_value(settings).unwrap())
            .await
    }

    // ── Playback memory (remember progress / last played song) ──────

    const LAST_PLAYED_KEY: &'static str = "last_played";

    /// Save a snapshot of the last-played song and its position (seconds).
    pub async fn save_last_played(&self, song_id: &str, position_secs: f64) -> Result<(), DbErr> {
        let value = serde_json::json!({ "song_id": song_id, "position": position_secs });
        self.update_setting(Self::LAST_PLAYED_KEY, &value).await
    }

    /// Load the last-played snapshot, if any.
    pub async fn load_last_played(&self) -> Result<Option<(String, f64)>, DbErr> {
        match self.get_setting(Self::LAST_PLAYED_KEY).await? {
            Some(val) => {
                let song_id = val.get("song_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let position = val.get("position").and_then(|v| v.as_f64()).unwrap_or(0.0);
                if song_id.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some((song_id, position)))
                }
            }
            None => Ok(None),
        }
    }
}

// ── Tests ──────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::SongMetadata;

    #[tokio::test]
    async fn test_upsert_and_get_song() {
        let db = Database::open_in_memory().await.unwrap();

        let song = DomainSong {
            id: SongId("test123".to_string()),
            title: "Test Song".to_string(),
            artist: "Test Artist".to_string(),
            album: "Test Album".to_string(),
            tags: vec![Tag {
                namespace: "genre".to_string(),
                value: "pop".to_string(),
            }],
            sources: vec![Source {
                platform: "youtube".to_string(),
                id: "abc123".to_string(),
            }],
            paths: vec![std::path::PathBuf::from("/music/test.mp3")],
            metadata: SongMetadata::default(),
        };

        db.upsert_song(&song).await.unwrap();
        let loaded = db
            .get_song(&SongId("test123".to_string()))
            .await
            .unwrap()
            .unwrap();

        assert_eq!(loaded.id, song.id);
        assert_eq!(loaded.title, "Test Song");
        assert_eq!(loaded.tags.len(), 1);
        assert_eq!(loaded.sources.len(), 1);
        assert_eq!(loaded.paths.len(), 1);
    }

    #[tokio::test]
    async fn test_query_and_library_lists_attach_associations() {
        let db = Database::open_in_memory().await.unwrap();
        let song = DomainSong {
            id: SongId("assoc1".to_string()),
            title: "Local Track".to_string(),
            artist: "Artist".to_string(),
            album: "Album".to_string(),
            tags: vec![Tag {
                namespace: "mood".to_string(),
                value: "dark".to_string(),
            }],
            sources: vec![Source {
                platform: "local".to_string(),
                id: "assoc1".to_string(),
            }],
            paths: vec![std::path::PathBuf::from("/music/assoc1.ogg")],
            metadata: SongMetadata::default(),
        };
        db.upsert_song(&song).await.unwrap();

        for songs in [
            db.query_songs(&QueryFilter::default()).await.unwrap(),
            db.list_library_songs().await.unwrap(),
        ] {
            assert_eq!(songs.len(), 1);
            assert_eq!(songs[0].paths, song.paths);
            assert_eq!(songs[0].sources.len(), 1);
            assert_eq!(songs[0].tags.len(), 1);
        }
    }

    #[tokio::test]
    async fn test_path_belongs_to_one_song() {
        let db = Database::open_in_memory().await.unwrap();
        let path = std::path::PathBuf::from("/music/shared.mp3");
        let make = |id: &str| DomainSong {
            id: SongId(id.to_string()),
            title: id.to_string(),
            artist: String::new(),
            album: String::new(),
            tags: vec![],
            sources: vec![],
            paths: vec![path.clone()],
            metadata: SongMetadata::default(),
        };
        db.upsert_song(&make("old")).await.unwrap();
        db.upsert_song(&make("new")).await.unwrap();

        assert_eq!(
            db.find_song_id_by_path("/music/shared.mp3").await.unwrap(),
            Some(SongId("new".to_string()))
        );
        let old = db.get_song(&SongId("old".to_string())).await.unwrap().unwrap();
        assert!(old.paths.is_empty());
    }

    #[tokio::test]
    async fn test_prune_missing_paths_keeps_metadata() {
        let db = Database::open_in_memory().await.unwrap();

        let existing_path = std::env::temp_dir().join(format!(
            "vide-prune-test-{}.mp3",
            std::process::id()
        ));
        std::fs::write(&existing_path, b"not really audio").unwrap();

        let make_song = |id: &str, paths: Vec<std::path::PathBuf>, tags: Vec<Tag>| DomainSong {
            id: SongId(id.to_string()),
            title: id.to_string(),
            artist: String::new(),
            album: String::new(),
            tags,
            sources: vec![],
            paths,
            metadata: SongMetadata::default(),
        };

        db.upsert_song(&make_song("keep", vec![existing_path.clone()], vec![]))
            .await
            .unwrap();
        db.upsert_song(&make_song(
            "orphan",
            vec![std::path::PathBuf::from("/definitely/missing/orphan.mp3")],
            vec![],
        ))
        .await
        .unwrap();
        db.upsert_song(&make_song(
            "tagged-ghost",
            vec![std::path::PathBuf::from("/definitely/missing/ghost.mp3")],
            vec![Tag {
                namespace: "mood".to_string(),
                value: "dark".to_string(),
            }],
        ))
        .await
        .unwrap();

        let (paths_removed, songs_removed) = db.prune_missing_paths(&[]).await.unwrap();
        assert_eq!(paths_removed, 2);
        assert_eq!(songs_removed, 1);

        let keep = db.get_song(&SongId("keep".to_string())).await.unwrap().unwrap();
        assert_eq!(keep.paths, vec![existing_path.clone()]);

        assert!(db
            .get_song(&SongId("orphan".to_string()))
            .await
            .unwrap()
            .is_none());

        let ghost = db
            .get_song(&SongId("tagged-ghost".to_string()))
            .await
            .unwrap()
            .unwrap();
        assert!(ghost.paths.is_empty());
        assert_eq!(ghost.tags.len(), 1);

        let _ = std::fs::remove_file(existing_path);
    }

    #[tokio::test]
    async fn test_excluded_paths_remove_tagged_songs() {
        let db = Database::open_in_memory().await.unwrap();
        let song = DomainSong {
            id: SongId("excluded".to_string()),
            title: "Excluded".to_string(),
            artist: String::new(),
            album: String::new(),
            tags: vec![Tag {
                namespace: "mood".to_string(),
                value: "dark".to_string(),
            }],
            sources: vec![],
            paths: vec![std::path::PathBuf::from(
                "/tmp/vide-excluded-dir/song.mp3",
            )],
            metadata: SongMetadata::default(),
        };
        db.upsert_song(&song).await.unwrap();

        let (paths, songs) = db
            .prune_missing_paths(&[std::path::PathBuf::from("/tmp/vide-excluded-dir")])
            .await
            .unwrap();
        assert_eq!(paths, 1);
        assert_eq!(songs, 1);
        assert!(db
            .get_song(&SongId("excluded".to_string()))
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn test_field_and_tag_value_queries() {
        let db = Database::open_in_memory().await.unwrap();
        let song = DomainSong {
            id: SongId("values1".to_string()),
            title: "Hello World".to_string(),
            artist: "Björk".to_string(),
            album: "Album".to_string(),
            tags: vec![Tag {
                namespace: "genre".to_string(),
                value: "Folk".to_string(),
            }],
            sources: vec![],
            paths: vec![],
            metadata: SongMetadata::default(),
        };
        db.upsert_song(&song).await.unwrap();

        let titles = db.query_field_values("title", "Hello", 10).await.unwrap();
        assert_eq!(titles, vec!["Hello World"]);

        // Completion values are prefix matches: an interior fragment must not
        // match, otherwise the LIMIT fills with unrelated values and later
        // suggestions become unreachable.
        let artists = db.query_field_values("artist", "Bj", 10).await.unwrap();
        assert_eq!(artists, vec!["Björk"]);
        assert!(db
            .query_field_values("artist", "jörk", 10)
            .await
            .unwrap()
            .is_empty());

        let tags = db.tag_values("genre", "fo", 10).await.unwrap();
        assert_eq!(tags, vec!["Folk"]);
    }

    #[tokio::test]
    async fn test_get_song_not_found() {
        let db = Database::open_in_memory().await.unwrap();
        let result = db.get_song(&SongId("nonexistent".to_string())).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_settings_roundtrip() {
        let db = Database::open_in_memory().await.unwrap();
        let val = serde_json::json!({"key": "value"});

        db.update_setting("test_key", &val).await.unwrap();
        let loaded = db.get_setting("test_key").await.unwrap().unwrap();
        assert_eq!(loaded, val);
    }

    #[tokio::test]
    async fn test_setting_not_found() {
        let db = Database::open_in_memory().await.unwrap();
        let result = db.get_setting("nonexistent").await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_query_songs_with_text_search() {
        let db = Database::open_in_memory().await.unwrap();

        let song1 = DomainSong {
            id: SongId("s1".to_string()),
            title: "Hello World".to_string(),
            artist: "Artist A".to_string(),
            album: "Album X".to_string(),
            tags: vec![],
            sources: vec![],
            paths: vec![],
            metadata: SongMetadata::default(),
        };
        let song2 = DomainSong {
            id: SongId("s2".to_string()),
            title: "Goodbye World".to_string(),
            artist: "Artist B".to_string(),
            album: "Album Y".to_string(),
            tags: vec![],
            sources: vec![],
            paths: vec![],
            metadata: SongMetadata::default(),
        };

        db.upsert_song(&song1).await.unwrap();
        db.upsert_song(&song2).await.unwrap();

        let filter = QueryFilter {
            query: Some("Hello".to_string()),
            ..Default::default()
        };
        let results = db.query_songs(&filter).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id.0, "s1");
    }

    /// Run the storage migration against a data directory.
    ///
    /// VIDE_MIGRATE_DIR points at a copy of the app data dir for a dry run;
    /// without it the real app dir is migrated (stop vide/vide.service first).
    #[tokio::test]
    #[ignore = "migrates cache entries, lyrics and playlists"]
    async fn migrate_database() {
        let dir = std::env::var("VIDE_MIGRATE_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| crate::app_data_dir());
        let db = Database::open(&dir.join("vide.db")).await.unwrap();
        let assets = db.list_assets().await.unwrap();
        let audio = assets.iter().filter(|a| a.kind == AssetKind::Audio).count();
        let lyrics = assets.iter().filter(|a| a.kind == AssetKind::Lyrics).count();
        eprintln!(
            "migration done: {} assets ({} audio, {} lyrics) in {}",
            assets.len(),
            audio,
            lyrics,
            dir.display()
        );
        let hits = db.search_lyrics("love").await.unwrap_or_default();
        eprintln!("fts sample 'love': {} songs", hits.len());
    }

    #[tokio::test]
    #[ignore = "reconcile asset rows with the files on disk"]
    async fn reconcile_asset_files() {
        let dir = std::env::var("VIDE_MIGRATE_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| crate::app_data_dir());
        let db = Database::open(&dir.join("vide.db")).await.unwrap();
        let assets = db.list_assets().await.unwrap();
        let mut fixed = 0usize;
        for mut asset in assets {
            let meta = std::fs::metadata(&asset.path).ok();
            let valid = meta.as_ref().map(|m| m.is_file() && m.len() > 0).unwrap_or(false);
            let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let mtime = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if asset.valid != valid || asset.size != size || asset.mtime != mtime {
                asset.valid = valid;
                asset.size = size;
                asset.mtime = mtime;
                db.upsert_asset(&asset).await.unwrap();
                fixed += 1;
            }
        }
        let assets = db.list_assets().await.unwrap();
        let valid_audio = assets
            .iter()
            .filter(|a| a.kind == AssetKind::Audio && a.valid)
            .count();
        eprintln!("reconciled {fixed} assets; valid audio={valid_audio}");
    }

    #[tokio::test]
    async fn test_asset_roundtrip_and_delete() {
        let db = Database::open_in_memory().await.unwrap();
        let song_id = SongId("asset1".to_string());
        let entry = AssetEntry {
            song_id: song_id.clone(),
            kind: AssetKind::Audio,
            path: std::path::PathBuf::from("/tmp/asset1.media"),
            size: 123,
            source: "test".to_string(),
            last_used: 1,
            valid: true,
            mtime: 2,
        };
        db.upsert_asset(&entry).await.unwrap();
        let loaded = db.get_asset(&song_id, AssetKind::Audio).await.unwrap().unwrap();
        assert_eq!(loaded.size, 123);
        db.delete_assets_for_song(&song_id).await.unwrap();
        assert!(db.get_assets(&song_id).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_search_presets_roundtrip() {
        let db = Database::open_in_memory().await.unwrap();

        let presets = vec![
            crate::models::SearchPreset {
                id: "preset_1".to_string(),
                name: "Russian Folk".to_string(),
                query: "country:russia AND genre:folk".to_string(),
            },
            crate::models::SearchPreset {
                id: "preset_2".to_string(),
                name: "Pop".to_string(),
                query: "genre:pop".to_string(),
            },
        ];

        db.save_search_presets(&presets).await.unwrap();
        let loaded = db.list_search_presets().await.unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].name, "Russian Folk");
        assert_eq!(loaded[1].query, "genre:pop");

        // Last-selected round-trip
        assert!(db.get_last_search_preset().await.unwrap().is_none());
        db.set_last_search_preset("preset_1").await.unwrap();
        assert_eq!(
            db.get_last_search_preset().await.unwrap().unwrap(),
            "preset_1"
        );
    }
}
