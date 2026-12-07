use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::features::cache::CacheManager;
use crate::features::library::ScanResult;
use crate::features::plugin::types::Track;
use crate::features::plugin::PluginManager;
use crate::infra::config::{resolve_plugin_dir, AppConfig};
use crate::infra::db::Database;
use crate::models::asset::{AssetEntry, AssetKind};
use crate::models::song::{Song, SongId};

#[derive(Debug, Clone, serde::Serialize)]
pub struct AdminError {
    pub code: String,
    pub message: String,
}

impl AdminError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        AdminError {
            code: code.to_string(),
            message: message.into(),
        }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid", message)
    }
}

impl From<serde_json::Error> for AdminError {
    fn from(error: serde_json::Error) -> Self {
        Self::new("invalid", error.to_string())
    }
}

impl From<sea_orm::DbErr> for AdminError {
    fn from(error: sea_orm::DbErr) -> Self {
        Self::new("db_error", error.to_string())
    }
}

impl From<std::io::Error> for AdminError {
    fn from(error: std::io::Error) -> Self {
        Self::new("io_error", error.to_string())
    }
}

pub type AdminResult<T> = Result<T, AdminError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    Db,
    Media,
    Assets,
    Online,
}

impl Layer {
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "db" => Some(Layer::Db),
            "media" => Some(Layer::Media),
            "assets" => Some(Layer::Assets),
            "online" => Some(Layer::Online),
            _ => None,
        }
    }
}

pub struct AdminContext {
    pub db: Arc<Database>,
    pub config: AppConfig,
    pub plugins: Option<Arc<PluginManager>>,
    pub cache: CacheManager,
    pub data_dir: PathBuf,
}

impl AdminContext {
    pub async fn open(data_dir: PathBuf) -> AdminResult<Self> {
        std::fs::create_dir_all(&data_dir)?;
        let db = Arc::new(Database::open(&data_dir.join("vide.db")).await?);
        let config = AppConfig::load(&db).await.unwrap_or_default();
        let plugin_dir = resolve_plugin_dir(&config.plugin_dir);
        let plugins = if plugin_dir.exists() {
            Some(Arc::new(
                PluginManager::init(&plugin_dir, &db, 4).await,
            ))
        } else {
            None
        };
        let cache = CacheManager::new(db.as_ref().clone(), &data_dir)
            .await
            .map_err(|e| AdminError::new("io_error", e.to_string()))?;
        Ok(AdminContext {
            db,
            config,
            plugins,
            cache,
            data_dir,
        })
    }

    pub async fn schema_version(&self) -> i64 {
        self.db.schema_version().await
    }

    pub async fn select_songs(
        &self,
        ids: &[String],
        query: Option<&str>,
    ) -> AdminResult<Vec<Song>> {
        if !ids.is_empty() {
            let mut songs = Vec::new();
            for id in ids {
                match self.db.get_song(&SongId(id.clone())).await? {
                    Some(song) => songs.push(song),
                    None => {
                        return Err(AdminError::new(
                            "not_found",
                            format!("song not found: {id}"),
                        ))
                    }
                }
            }
            return Ok(songs);
        }
        if let Some(query) = query {
            return crate::features::search::search(&self.db, query)
                .await
                .map_err(|e| AdminError::new("invalid", e));
        }
        Err(AdminError::invalid("either --id or --query is required"))
    }

    pub async fn list(&self, query: &str) -> AdminResult<Vec<Song>> {
        crate::features::search::search(&self.db, query)
            .await
            .map_err(|e| AdminError::new("invalid", e))
    }

    /// List songs with asset summaries (no probe, no network). Used by
    /// "get list --with media" for script-side filtering.
    pub async fn list_with_media(&self, query: &str) -> AdminResult<Vec<Value>> {
        let songs = self.list(query).await?;
        let mut values = Vec::with_capacity(songs.len());
        for song in songs {
            let assets = self.db.get_assets(&song.id).await?;
            let mut value = serde_json::to_value(&song)?;
            let summaries: Vec<Value> = assets
                .iter()
                .map(|asset| {
                    json!({
                        "kind": asset.kind.as_str(),
                        "path": asset.path,
                        "size": asset.size,
                        "valid": asset.valid,
                    })
                })
                .collect();
            if let Some(object) = value.as_object_mut() {
                object.insert("assets".to_string(), Value::Array(summaries.clone()));
                let audio = assets.iter().find(|asset| asset.kind == AssetKind::Audio);
                object.insert(
                    "media".to_string(),
                    match audio {
                        Some(asset) => json!({
                            "source": "cache",
                            "path": asset.path,
                            "size": asset.size,
                            "valid": asset.valid,
                        }),
                        None => Value::Null,
                    },
                );
            }
            values.push(value);
        }
        Ok(values)
    }

    pub async fn get_song_value(
        &self,
        id: &str,
        layers: &[Layer],
        kinds: &[AssetKind],
    ) -> AdminResult<Value> {
        let song = self
            .db
            .get_song(&SongId(id.to_string()))
            .await?
            .ok_or_else(|| AdminError::new("not_found", format!("song not found: {id}")))?;
        let mut output = serde_json::Map::new();

        for layer in layers {
            match layer {
                Layer::Db => {
                    output.insert("db".to_string(), serde_json::to_value(&song)?);
                }
                Layer::Media => {
                    output.insert("media".to_string(), self.media_layer(&song).await);
                }
                Layer::Assets => {
                    let assets = self.db.get_assets(&song.id).await?;
                    let filtered: Vec<Value> = assets
                        .into_iter()
                        .filter(|asset| kinds.is_empty() || kinds.contains(&asset.kind))
                        .map(|asset| {
                            json!({
                                "kind": asset.kind.as_str(),
                                "path": asset.path,
                                "size": asset.size,
                                "mtime": asset.mtime,
                                "source": asset.source,
                                "valid": asset.valid,
                            })
                        })
                        .collect();
                    output.insert("assets".to_string(), Value::Array(filtered));
                }
                Layer::Online => {
                    output.insert("online".to_string(), self.online_layer(&song).await);
                }
            }
        }
        Ok(Value::Object(output))
    }

    async fn media_layer(&self, song: &Song) -> Value {
        let local = song.paths.iter().find(|path| path.is_file()).cloned();
        let cached = self.cache.get_cached(&song.id).await.ok().flatten();
        let candidate = local.clone().or(cached.clone());
        let mut files = Vec::new();
        if let Some(path) = &local {
            files.push(self.media_fact("local", path).await);
        }
        if let Some(path) = &cached {
            files.push(self.media_fact("cache", path).await);
        }
        json!({
            "path": candidate,
            "source": if local.is_some() { "local" } else if cached.is_some() { "cache" } else { "none" },
            "files": files,
        })
    }

    async fn media_fact(&self, source: &str, path: &Path) -> Value {
        let meta = std::fs::metadata(path).ok();
        let duration = probe_duration(path).await;
        json!({
            "source": source,
            "path": path,
            "size": meta.as_ref().map(|m| m.len()).unwrap_or(0),
            "duration_secs": duration,
            "valid": meta.as_ref().map(|m| m.len() > 0).unwrap_or(false),
        })
    }

    async fn online_layer(&self, song: &Song) -> Value {
        let Some(plugins) = &self.plugins else {
            return json!({"error": {"code": "plugin_error", "message": "plugin system unavailable"}});
        };
        let Some(source) = song.sources.first() else {
            return json!({"error": {"code": "not_found", "message": "song has no online source"}});
        };
        match plugins
            .stream(&source.platform, &source.id, &song.id.0)
            .await
        {
            Ok(descriptor) => match serde_json::to_value(descriptor) {
                Ok(value) => json!({"platform": source.platform, "descriptor": value}),
                Err(error) => json!({"error": {"code": "invalid", "message": error.to_string()}}),
            },
            Err(error) => json!({"error": {"code": "plugin_error", "message": error}}),
        }
    }

    pub async fn search_online(
        &self,
        platform: &str,
        query: &str,
        limit: usize,
    ) -> AdminResult<Vec<Track>> {
        let plugins = self
            .plugins
            .as_ref()
            .ok_or_else(|| AdminError::new("plugin_error", "plugin system unavailable"))?;
        plugins
            .search(platform, query, limit.min(u32::MAX as usize) as u32)
            .await
            .map_err(|e| AdminError::new("plugin_error", e))
    }

    pub async fn parse_playlist(&self, url: &str) -> AdminResult<Vec<Track>> {
        let plugins = self
            .plugins
            .as_ref()
            .ok_or_else(|| AdminError::new("plugin_error", "plugin system unavailable"))?;
        plugins
            .playlist(url)
            .await
            .map_err(|e| AdminError::new("plugin_error", e))
    }

    pub async fn config_value(&self) -> AdminResult<Value> {
        let settings = self.db.load_app_settings().await?;
        Ok(json!({
            "library_roots": self.config.library_roots.iter().map(|p| p.to_string_lossy().to_string()).collect::<Vec<_>>(),
            "exclude_roots": self.config.exclude_roots.iter().map(|p| p.to_string_lossy().to_string()).collect::<Vec<_>>(),
            "plugin_dir": self.config.plugin_dir.to_string_lossy(),
            "concurrency_limits": self.config.concurrency_limits,
            "scan_extensions": settings.scan_extensions,
        }))
    }

    pub async fn set_config(&mut self, patch: Value, dry_run: bool) -> AdminResult<Value> {
        let object = patch
            .as_object()
            .ok_or_else(|| AdminError::invalid("config patch must be an object"))?;
        let mut next = self.config.clone();
        let mut scan_extensions = self.db.load_app_settings().await?.scan_extensions;

        if let Some(value) = object.get("library_roots") {
            next.library_roots = parse_paths(value)?;
        }
        if let Some(value) = object.get("exclude_roots") {
            next.exclude_roots = parse_paths(value)?;
        }
        if let Some(value) = object.get("plugin_dir").and_then(Value::as_str) {
            next.plugin_dir = PathBuf::from(value);
        }
        if let Some(value) = object.get("concurrency_limits") {
            next.concurrency_limits = serde_json::from_value(value.clone())
                .map_err(|e| AdminError::invalid(format!("concurrency_limits: {e}")))?;
        }
        if let Some(value) = object.get("scan_extensions") {
            scan_extensions = serde_json::from_value(value.clone())
                .map_err(|e| AdminError::invalid(format!("scan_extensions: {e}")))?;
        }

        if dry_run {
            return Ok(json!({
                "library_roots": next.library_roots.iter().map(|p| p.to_string_lossy().to_string()).collect::<Vec<_>>(),
                "exclude_roots": next.exclude_roots.iter().map(|p| p.to_string_lossy().to_string()).collect::<Vec<_>>(),
                "plugin_dir": next.plugin_dir.to_string_lossy(),
                "concurrency_limits": next.concurrency_limits,
                "scan_extensions": scan_extensions,
            }));
        }

        next.save(&self.db).await?;
        let mut settings = self.db.load_app_settings().await?;
        settings.scan_extensions = scan_extensions;
        self.db.save_app_settings(&settings).await?;
        self.config = next;
        self.config_value().await
    }

    pub async fn get_status(&self) -> AdminResult<Value> {
        let asset_entries = self.db.list_assets().await?;
        let mut asset_counts = std::collections::BTreeMap::new();
        let mut asset_sizes = std::collections::BTreeMap::new();
        for asset in &asset_entries {
            *asset_counts.entry(asset.kind.as_str().to_string()).or_insert(0u64) += 1;
            let size = std::fs::metadata(&asset.path).map(|m| m.len()).unwrap_or(0);
            *asset_sizes.entry(asset.kind.as_str().to_string()).or_insert(0u64) += size;
        }
        let songs = self.db.list_library_songs().await?;
        Ok(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "storage_version": self.schema_version().await,
            "library_songs": songs.len(),
            "assets": asset_counts,
            "asset_sizes": asset_sizes,
            "plugins": self.plugins.as_ref().map(|p| p.manifest_count()).unwrap_or(0),
            "data_dir": self.data_dir,
        }))
    }

    pub async fn create_song(&self, value: Value, dry_run: bool) -> AdminResult<Value> {
        let song: Song = serde_json::from_value(value)
            .map_err(|e| AdminError::invalid(format!("song: {e}")))?;
        if song.id.0.trim().is_empty() {
            return Err(AdminError::invalid("song.id is required"));
        }
        if !dry_run {
            if self.db.get_song(&song.id).await?.is_some() {
                return Err(AdminError::new("conflict", format!("song already exists: {}", song.id.0)));
            }
            self.db.upsert_song(&song).await?;
        }
        Ok(serde_json::to_value(song)?)
    }

    pub async fn update_song(
        &self,
        id: &str,
        patch: Value,
        replace: bool,
        dry_run: bool,
    ) -> AdminResult<Value> {
        let song = self
            .db
            .get_song(&SongId(id.to_string()))
            .await?
            .ok_or_else(|| AdminError::new("not_found", format!("song not found: {id}")))?;
        let merged = if replace {
            let mut value = patch;
            if let Some(object) = value.as_object_mut() {
                object.insert("id".to_string(), Value::String(id.to_string()));
            }
            value
        } else {
            let mut base = serde_json::to_value(&song)?;
            deep_merge(&mut base, patch);
            base
        };
        let updated: Song = serde_json::from_value(merged)
            .map_err(|e| AdminError::invalid(format!("song patch: {e}")))?;
        if updated.id.0 != id {
            return Err(AdminError::invalid("song.id cannot be changed"));
        }
        if !dry_run {
            self.db.upsert_song(&updated).await?;
        }
        Ok(serde_json::to_value(updated)?)
    }

    pub async fn delete_songs(
        &self,
        ids: &[String],
        keep_cache: bool,
        dry_run: bool,
    ) -> AdminResult<Value> {
        let mut deleted = Vec::new();
        for id in ids {
            let song_id = SongId(id.clone());
            let song = self.db.get_song(&song_id).await?;
            if song.is_none() {
                return Err(AdminError::new("not_found", format!("song not found: {id}")));
            }
            let assets = self.db.get_assets(&song_id).await?;
            if !dry_run {
                if !keep_cache {
                    for asset in &assets {
                        let _ = std::fs::remove_file(&asset.path);
                    }
                }
                self.db.delete_song(&song_id).await?;
            }
            deleted.push(json!({
                "id": id,
                "assets": assets.len(),
                "keep_cache": keep_cache,
            }));
        }
        Ok(json!({"deleted": deleted, "dry_run": dry_run}))
    }

    pub async fn cache_add(
        &self,
        songs: &[Song],
        kinds: &[AssetKind],
        force: bool,
        concurrency: usize,
    ) -> AdminResult<Vec<Value>> {
        use futures::stream::{self, StreamExt};

        let plugins = self
            .plugins
            .as_ref()
            .ok_or_else(|| AdminError::new("plugin_error", "plugin system unavailable"))?;
        let concurrency = concurrency.clamp(1, 16);

        // Songs are independent; kinds within one song stay ordered so an
        // audio cache is not raced by lyrics/cover work for the same row.
        let mut results: Vec<(usize, Value)> = stream::iter(songs.iter().enumerate())
            .map(|(index, song)| async move {
                let mut entries = Vec::new();
                for kind in kinds {
                    entries.push(self.cache_one(song, *kind, force, plugins).await);
                }
                (
                    index,
                    json!({"song_id": song.id.0, "kinds": entries}),
                )
            })
            .buffer_unordered(concurrency)
            .collect()
            .await;

        results.sort_by_key(|(index, _)| *index);
        Ok(results.into_iter().map(|(_, value)| value).collect())
    }

    async fn cache_one(
        &self,
        song: &Song,
        kind: AssetKind,
        force: bool,
        plugins: &PluginManager,
    ) -> Value {
        match kind {
            AssetKind::Audio => {
                if !force {
                    if let Ok(Some(path)) = self.cache.get_cached(&song.id).await {
                        return json!({"kind": "audio", "status": "hit", "path": path});
                    }
                }
                let Some(source) = song.sources.first() else {
                    return json!({"kind": "audio", "status": "error", "error": "no online source"});
                };
                match plugins.stream(&source.platform, &source.id, &song.id.0).await {
                    Ok(descriptor) => {
                        let download = if force {
                            self.cache
                                .download_from_descriptor_forced(&song.id, &descriptor)
                                .await
                        } else {
                            self.cache
                                .download_from_descriptor(&song.id, &descriptor)
                                .await
                        };
                        match download {
                            Ok(path) => json!({"kind": "audio", "status": "downloaded", "path": path}),
                            Err(error) => json!({"kind": "audio", "status": "error", "error": error.to_string()}),
                        }
                    }
                    Err(error) => json!({"kind": "audio", "status": "error", "error": error}),
                }
            }
            AssetKind::Lyrics => match crate::features::lyrics::fetch_lyrics(
                &self.db,
                Some(plugins),
                &song.id,
            )
            .await
            {
                Ok(Some(_)) => json!({"kind": "lyrics", "status": "cached", "path": self.asset_path(&song.id, AssetKind::Lyrics)}),
                Ok(None) => json!({"kind": "lyrics", "status": "not_found"}),
                Err(error) => json!({"kind": "lyrics", "status": "error", "error": error}),
            },
            AssetKind::Cover => self.cache_cover(song).await,
            AssetKind::Metadata => {
                let Some(source) = song.sources.first() else {
                    return json!({"kind": "metadata", "status": "error", "error": "no online source"});
                };
                match plugins.resolve(&source.platform, &source.id).await {
                    Ok(track) => {
                        let mut updated = song.clone();
                        if updated.metadata.duration.is_none() {
                            updated.metadata.duration = track.duration;
                        }
                        if updated.metadata.cover_url.is_none() {
                            updated.metadata.cover_url = track.cover_url.clone();
                        }
                        if updated.metadata.added_time.is_none() {
                            updated.metadata.added_time = Some(crate::infra::time::now_timestamp());
                        }
                        if let Err(error) = self.db.upsert_song(&updated).await {
                            return json!({"kind": "metadata", "status": "error", "error": error.to_string()});
                        }
                        json!({"kind": "metadata", "status": "cached", "track": track})
                    }
                    Err(error) => json!({"kind": "metadata", "status": "error", "error": error}),
                }
            }
        }
    }

    fn asset_path(&self, id: &SongId, kind: AssetKind) -> PathBuf {
        match kind {
            AssetKind::Audio => self.data_dir.join("assets/audio").join(format!("{}.media", id.0)),
            AssetKind::Lyrics => self.data_dir.join("assets/lyrics").join(format!("{}.lrc", id.0)),
            AssetKind::Cover => self.data_dir.join("assets/covers").join(&id.0),
            AssetKind::Metadata => PathBuf::new(),
        }
    }

    async fn cache_cover(&self, song: &Song) -> Value {
        let Some(url) = song.metadata.cover_url.clone() else {
            return json!({"kind": "cover", "status": "not_found"});
        };
        let dir = self.data_dir.join("assets/covers");
        let _ = std::fs::create_dir_all(&dir);
        let dest = dir.join(&song.id.0);
        if dest.exists() {
            return json!({"kind": "cover", "status": "hit", "path": dest});
        }
        let client = match reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .build()
        {
            Ok(client) => client,
            Err(error) => return json!({"kind": "cover", "status": "error", "error": error.to_string()}),
        };
        match client.get(&url).send().await {
            Ok(response) if response.status().is_success() => match response.bytes().await {
                Ok(bytes) => match std::fs::write(&dest, &bytes) {
                    Ok(()) => {
                        let _ = self.upsert_asset_file(&song.id, AssetKind::Cover, &dest, "cover").await;
                        json!({"kind": "cover", "status": "downloaded", "path": dest})
                    }
                    Err(error) => json!({"kind": "cover", "status": "error", "error": error.to_string()}),
                },
                Err(error) => json!({"kind": "cover", "status": "error", "error": error.to_string()}),
            },
            Ok(response) => json!({"kind": "cover", "status": "error", "error": format!("HTTP {}", response.status())}),
            Err(error) => json!({"kind": "cover", "status": "error", "error": error.to_string()}),
        }
    }

    async fn upsert_asset_file(
        &self,
        id: &SongId,
        kind: AssetKind,
        path: &Path,
        source: &str,
    ) -> AdminResult<()> {
        let meta = std::fs::metadata(path)?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let entry = AssetEntry {
            song_id: id.clone(),
            kind,
            path: path.to_path_buf(),
            size: meta.len(),
            source: source.to_string(),
            last_used: mtime,
            valid: true,
            mtime,
        };
        self.db.upsert_asset(&entry).await?;
        Ok(())
    }

    pub async fn cache_import(
        &self,
        id: &str,
        kind: AssetKind,
        file: &Path,
        replace: bool,
    ) -> AdminResult<Value> {
        let song_id = SongId(id.to_string());
        if self.db.get_song(&song_id).await?.is_none() {
            return Err(AdminError::new("not_found", format!("song not found: {id}")));
        }
        if !file.exists() {
            return Err(AdminError::new("io_error", format!("file not found: {}", file.display())));
        }
        if !replace {
            if let Some(asset) = self.db.get_asset(&song_id, kind).await? {
                if asset.valid && asset.path.exists() {
                    return Err(AdminError::new(
                        "conflict",
                        format!("{} already cached; use --replace", kind.as_str()),
                    ));
                }
            }
        }
        match kind {
            AssetKind::Metadata => {
                return Err(AdminError::invalid("metadata is not a file asset"));
            }
            AssetKind::Lyrics => {
                let text = std::fs::read_to_string(file)?;
                crate::features::lyrics::store_lyrics(&self.db, &song_id, &text)
                    .await
                    .map_err(|e| AdminError::new("io_error", e))?;
                Ok(json!({"kind": "lyrics", "status": "imported", "path": self.asset_path(&song_id, kind)}))
            }
            AssetKind::Audio | AssetKind::Cover => {
                let dest = self.asset_path(&song_id, kind);
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                if kind == AssetKind::Cover {
                    let extension = file
                        .extension()
                        .and_then(|value| value.to_str())
                        .unwrap_or("jpg");
                    let dest = dest.with_extension(extension);
                    std::fs::copy(file, &dest)?;
                    self.upsert_asset_file(&song_id, kind, &dest, "import").await?;
                    Ok(json!({"kind": "cover", "status": "imported", "path": dest}))
                } else {
                    std::fs::copy(file, &dest)?;
                    self.upsert_asset_file(&song_id, kind, &dest, "import").await?;
                    Ok(json!({"kind": "audio", "status": "imported", "path": dest}))
                }
            }
        }
    }

    pub async fn cache_verify(&self, songs: &[Song], kinds: &[AssetKind]) -> AdminResult<Vec<Value>> {
        let mut results = Vec::new();
        for song in songs {
            let assets = self.db.get_assets(&song.id).await?;
            let mut entries = Vec::new();
            for asset in assets {
                if !kinds.is_empty() && !kinds.contains(&asset.kind) {
                    continue;
                }
                let meta = std::fs::metadata(&asset.path).ok();
                let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                let mut problems = Vec::new();
                if !asset.path.exists() {
                    problems.push("missing file");
                } else if size == 0 {
                    problems.push("empty file");
                } else if asset.size != 0 && size != asset.size {
                    problems.push("size mismatch");
                }
                if asset.kind == AssetKind::Audio && problems.is_empty() {
                    if probe_duration(&asset.path).await.is_none() {
                        problems.push("undecodable");
                    }
                }
                entries.push(json!({
                    "kind": asset.kind.as_str(),
                    "path": asset.path,
                    "valid": asset.valid && problems.is_empty(),
                    "problems": problems,
                }));
            }
            results.push(json!({"song_id": song.id.0, "assets": entries}));
        }
        Ok(results)
    }

    pub async fn cache_clear(
        &self,
        songs: &[Song],
        kinds: &[AssetKind],
    ) -> AdminResult<Value> {
        let mut removed = 0u64;
        for song in songs {
            let assets = self.db.get_assets(&song.id).await?;
            for asset in assets {
                if !kinds.is_empty() && !kinds.contains(&asset.kind) {
                    continue;
                }
                if std::fs::remove_file(&asset.path).is_ok() {
                    removed += 1;
                }
                self.db.delete_asset(&song.id, asset.kind).await?;
                if asset.kind == AssetKind::Lyrics {
                    self.db.delete_lyrics_index(&song.id).await?;
                }
            }
        }
        Ok(json!({"removed": removed}))
    }

    pub async fn cache_prune(&self, max_bytes: Option<u64>) -> AdminResult<Value> {
        let freed = if let Some(max_bytes) = max_bytes {
            self.cache
                .evict(max_bytes)
                .await
                .map_err(|e| AdminError::new("io_error", e.to_string()))?
        } else {
            0
        };
        let invalid = self.db.delete_invalid_assets().await?;
        Ok(json!({"freed_bytes": freed, "invalid_rows": invalid}))
    }

    pub async fn scan(&self) -> AdminResult<ScanResult> {
        let settings = self.db.load_app_settings().await?;
        let extensions = if settings.scan_extensions.is_empty() {
            crate::models::settings::default_scan_extensions()
        } else {
            settings.scan_extensions
        };
        Ok(crate::features::library::scan_roots(
            &self.db,
            &self.config.library_roots,
            &self.config.exclude_roots,
            &extensions,
        )
        .await)
    }

    pub async fn export(&self, out: &Path) -> AdminResult<Value> {
        let songs = self.db.list_library_songs().await?;
        let json = serde_json::to_string_pretty(&songs)?;
        std::fs::write(out, json)?;
        Ok(json!({"songs": songs.len(), "path": out}))
    }

    pub async fn import(&self, file: &Path) -> AdminResult<Value> {
        let raw = std::fs::read_to_string(file)?;
        let songs: Vec<Song> = serde_json::from_str(&raw)
            .map_err(|e| AdminError::invalid(format!("import songs: {e}")))?;
        for song in &songs {
            self.db.upsert_song(song).await?;
        }
        Ok(json!({"imported": songs.len()}))
    }

    pub async fn reload_plugins(&self) -> AdminResult<Value> {
        let plugins = self
            .plugins
            .as_ref()
            .ok_or_else(|| AdminError::new("plugin_error", "plugin system unavailable"))?;
        let plugin_dir = resolve_plugin_dir(&self.config.plugin_dir);
        plugins
            .reload_from(plugin_dir)
            .await
            .map_err(|e| AdminError::new("plugin_error", e))?;
        Ok(serde_json::to_value(plugins.state().await)?)
    }
}

fn parse_paths(value: &Value) -> AdminResult<Vec<PathBuf>> {
    let list: Vec<String> = serde_json::from_value(value.clone())
        .map_err(|e| AdminError::invalid(format!("path list: {e}")))?;
    Ok(list.into_iter().map(PathBuf::from).collect())
}

fn deep_merge(base: &mut Value, patch: Value) {
    match (base, patch) {
        (Value::Object(base), Value::Object(patch)) => {
            for (key, value) in patch {
                if let Some(existing) = base.get_mut(&key) {
                    deep_merge(existing, value);
                } else {
                    base.insert(key, value);
                }
            }
        }
        (base, patch) => *base = patch,
    }
}

async fn probe_duration(path: &Path) -> Option<f64> {
    use lofty::prelude::AudioFile;
    if let Ok(tagged) = lofty::read_from_path(path) {
        let secs = tagged.properties().duration().as_secs_f64();
        if secs > 0.0 {
            return Some(secs);
        }
    }
    let output = tokio::process::Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration"])
        .args(["-of", "default=noprint_wrappers=1:nokey=1"])
        .arg(path)
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|value| *value > 0.0)
}
