use std::time::{SystemTime, UNIX_EPOCH};

use crate::features::plugin::PluginManager;
use crate::infra::db::Database;
use crate::models::asset::{AssetEntry, AssetKind};
use crate::models::song::SongId;

/// Read the lyrics file tracked by the song's lyrics asset.
pub async fn read_lyrics(db: &Database, song_id: &SongId) -> Option<String> {
    let asset = db.get_asset(song_id, AssetKind::Lyrics).await.ok()??;
    let text = tokio::fs::read_to_string(&asset.path).await.ok()?;
    (!text.trim().is_empty()).then_some(text)
}

/// Write a lyrics file, register the asset and refresh the FTS index.
pub async fn store_lyrics(db: &Database, song_id: &SongId, text: &str) -> Result<(), String> {
    let dir = db.data_dir().join("assets").join("lyrics");
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| format!("create lyrics dir: {e}"))?;
    let path = dir.join(format!("{}.lrc", song_id.0));
    tokio::fs::write(&path, text)
        .await
        .map_err(|e| format!("write lyrics: {e}"))?;
    let meta = tokio::fs::metadata(&path)
        .await
        .map_err(|e| format!("stat lyrics: {e}"))?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let entry = AssetEntry {
        song_id: song_id.clone(),
        kind: AssetKind::Lyrics,
        path,
        size: meta.len(),
        source: "lyrics".to_string(),
        last_used: now,
        valid: true,
        mtime,
    };
    db.upsert_asset(&entry).await.map_err(|e| e.to_string())?;
    db.upsert_lyrics_index(song_id, text)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Resolve lyrics: asset file, embedded tag, then the online plugin.
pub async fn fetch_lyrics(
    db: &Database,
    plugins: Option<&PluginManager>,
    song_id: &SongId,
) -> Result<Option<String>, String> {
    if let Some(text) = read_lyrics(db, song_id).await {
        return Ok(Some(text));
    }

    let song = db
        .get_song(song_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "song not found".to_string())?;

    if let Some(path) = song.paths.iter().find(|path| path.exists()) {
        if let Some(text) = crate::features::metadata::extract_lyrics(path) {
            let _ = store_lyrics(db, song_id, &text).await;
            return Ok(Some(text));
        }
    }

    if let Some(plugins) = plugins {
        if let Some(source) = song.sources.first() {
            if let Ok(Some(lyrics)) = plugins.lyrics(&source.platform, &source.id).await {
                if !lyrics.text.is_empty() {
                    let _ = store_lyrics(db, song_id, &lyrics.text).await;
                    return Ok(Some(lyrics.text));
                }
            }
        }
    }

    Ok(None)
}
