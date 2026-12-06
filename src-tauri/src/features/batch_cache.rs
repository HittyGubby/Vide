use lofty::prelude::AudioFile;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::features::cache::CacheManager;
use crate::features::plugin::PluginManager;
use crate::infra::db::{Database, QueryFilter};
use crate::models::song::Song;

/// A downloaded file at or below this length is almost certainly a preview,
/// a "track unavailable" clip, or a broken stream.
const SHORT_SECS: f64 = 30.0;
/// Tolerance for "exactly 30s / exactly 60s" preview markers.
const PREVIEW_TOLERANCE_SECS: f64 = 2.0;
/// Difference against the platform-provided duration that counts as "severe".
const DURATION_MISMATCH_SECS: f64 = 30.0;
/// Per-track ceiling: a stalled plugin process must not wedge the whole run.
const DOWNLOAD_TIMEOUT_SECS: u64 = 180;

#[derive(Debug, Clone, Serialize)]
pub struct CacheAuditItem {
    pub song_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub platform: String,
    pub source_id: String,
    /// "ok" | "suspect" | "error"
    pub status: String,
    pub reasons: Vec<String>,
    pub size_bytes: u64,
    pub duration_secs: Option<f64>,
    pub metadata_duration_secs: Option<f64>,
    pub cache_path: Option<String>,
    /// True when this run downloaded the file.
    pub downloaded: bool,
    /// True when an existing cache entry was reused.
    pub reused: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CacheAuditSummary {
    pub total: usize,
    /// Tracks that finished without any suspicion.
    pub ok: usize,
    pub suspect: usize,
    pub failed: usize,
    pub downloaded: usize,
    pub reused: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct CacheAuditProgress {
    pub done: usize,
    pub total: usize,
    pub ok: usize,
    pub suspect: usize,
    pub failed: usize,
    pub downloaded: usize,
    pub reused: usize,
    pub current: String,
    pub status: String,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CacheAuditReport {
    pub summary: CacheAuditSummary,
    pub report_path: String,
    pub json_path: String,
    pub generated_at: String,
}

pub type AuditProgressFn = Arc<dyn Fn(CacheAuditProgress) + Send + Sync>;

/// Inspect a cached/local audio file and return its size and (when readable)
/// duration plus every suspicion reason.
async fn inspect_file(path: &Path, expected: Option<f64>) -> (u64, Option<f64>, Vec<String>) {
    let size = std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    let mut reasons = Vec::new();
    if size == 0 {
        reasons.push("文件为空".to_string());
    }

    let duration = read_duration(path).await;
    match duration {
        None => reasons.push("无法读取时长（可能已损坏或不是音频）".to_string()),
        Some(actual) => {
            if actual < SHORT_SECS {
                reasons.push(format!("时长过短（{actual:.1}s < 30s）"));
            }
            if (actual - 30.0).abs() <= PREVIEW_TOLERANCE_SECS {
                reasons.push("恰好 30 秒，疑似试听片段".to_string());
            }
            if (actual - 60.0).abs() <= PREVIEW_TOLERANCE_SECS {
                reasons.push("恰好 60 秒，疑似试听片段".to_string());
            }
            if let Some(expected) = expected.filter(|value| *value >= 20.0) {
                let diff = (expected - actual).abs();
                if diff >= DURATION_MISMATCH_SECS
                    || (actual < expected * 0.6 && diff >= 15.0)
                {
                    reasons.push(format!(
                        "与元数据时长严重不符（元数据 {expected:.0}s / 实际 {actual:.0}s）"
                    ));
                }
            }
        }
    }
    (size, duration, reasons)
}

async fn read_duration(path: &Path) -> Option<f64> {
    // lofty first: it is fast and already a dependency. Cached files end in
    // .media, which lofty may not detect by extension, so ffprobe is the
    // fallback (and the only option for exotic containers).
    if let Ok(tagged) = lofty::read_from_path(path) {
        let secs = tagged.properties().duration().as_secs_f64();
        if secs > 0.0 {
            return Some(secs);
        }
    }
    if let Some(secs) = ffprobe_duration(path, "format=duration").await {
        return Some(secs);
    }
    ffprobe_duration(path, "stream=duration").await
}

async fn ffprobe_duration(path: &Path, entry: &str) -> Option<f64> {
    let output = tokio::process::Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", entry])
        .args(["-of", "default=noprint_wrappers=1:nokey=1"])
        .arg(path)
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let value = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && *line != "N/A")?
        .parse::<f64>()
        .ok()?;
    (value > 0.0).then_some(value)
}

fn base_item(song: &Song) -> CacheAuditItem {
    let source = song.sources.first();
    CacheAuditItem {
        song_id: song.id.0.clone(),
        title: song
            .metadata
            .display_title
            .clone()
            .unwrap_or_else(|| song.title.clone()),
        artist: song
            .metadata
            .artist_override
            .clone()
            .unwrap_or_else(|| song.artist.clone()),
        album: song
            .metadata
            .album_override
            .clone()
            .unwrap_or_else(|| song.album.clone()),
        platform: source.map(|s| s.platform.clone()).unwrap_or_default(),
        source_id: source.map(|s| s.id.clone()).unwrap_or_default(),
        status: "ok".to_string(),
        reasons: Vec::new(),
        size_bytes: 0,
        duration_secs: None,
        metadata_duration_secs: song.metadata.duration,
        cache_path: None,
        downloaded: false,
        reused: false,
        error: None,
    }
}

fn finish_item(
    item: &mut CacheAuditItem,
    size: u64,
    duration: Option<f64>,
    reasons: Vec<String>,
) {
    item.size_bytes = size;
    item.duration_secs = duration;
    item.reasons = reasons;
    item.status = if !item.reasons.is_empty() {
        "suspect".to_string()
    } else {
        "ok".to_string()
    };
}

async fn audit_song(
    song: Song,
    cache: CacheManager,
    plugins: Option<Arc<PluginManager>>,
) -> CacheAuditItem {
    let mut item = base_item(&song);
    let expected = song.metadata.duration;

    // A song that already has a real local file does not need caching; audit
    // the file so previews imported as "local" are still reported.
    if let Some(path) = song.paths.iter().find(|path| path.exists()) {
        item.cache_path = Some(path.to_string_lossy().to_string());
        let (size, duration, reasons) = inspect_file(path, expected).await;
        finish_item(&mut item, size, duration, reasons);
        return item;
    }

    if let Some(path) = cache.get_cached(&song.id).await.ok().flatten() {
        item.cache_path = Some(path.to_string_lossy().to_string());
        item.reused = true;
        let (size, duration, reasons) = inspect_file(&path, expected).await;
        finish_item(&mut item, size, duration, reasons);
        return item;
    }

    let Some(plugins) = plugins else {
        item.status = "error".to_string();
        item.error = Some("插件系统不可用".to_string());
        return item;
    };

    let mut last_error: Option<String> = None;
    for source in &song.sources {
        let descriptor = match plugins
            .stream(&source.platform, &source.id, &song.id.0)
            .await
        {
            Ok(descriptor) => descriptor,
            Err(error) => {
                last_error = Some(format!("{}: {}", source.platform, error));
                continue;
            }
        };
        let download = cache.download_from_descriptor(&song.id, &descriptor);
        match tokio::time::timeout(Duration::from_secs(DOWNLOAD_TIMEOUT_SECS), download).await {
            Ok(Ok(path)) => {
                item.cache_path = Some(path.to_string_lossy().to_string());
                item.downloaded = true;
                let (size, duration, reasons) = inspect_file(&path, expected).await;
                finish_item(&mut item, size, duration, reasons);
                return item;
            }
            Ok(Err(error)) => {
                last_error = Some(format!("{}: {}", source.platform, error));
            }
            Err(_) => {
                last_error = Some(format!("{}: 下载超时", source.platform));
            }
        }
    }

    item.status = "error".to_string();
    item.error = last_error.or_else(|| Some("没有可用的在线来源".to_string()));
    item
}

fn csv_field(value: &str) -> String {
    if value.contains(',')
        || value.contains('"')
        || value.contains('\n')
        || value.contains('\r')
    {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

fn write_report(
    data_dir: &Path,
    items: &[CacheAuditItem],
    summary: &CacheAuditSummary,
    generated_at: &str,
) -> Result<(PathBuf, PathBuf), String> {
    std::fs::create_dir_all(data_dir).map_err(|e| format!("create data dir: {e}"))?;
    let csv_path = data_dir.join("online-cache-report.csv");
    let json_path = data_dir.join("online-cache-report.json");

    let mut csv = String::from("\u{feff}");
    csv.push_str(
        "song_id,title,artist,album,platform,source_id,status,reasons,size_bytes,duration_secs,metadata_duration_secs,downloaded,reused,cache_path,error\n",
    );
    for item in items {
        let row = [
            item.song_id.clone(),
            item.title.clone(),
            item.artist.clone(),
            item.album.clone(),
            item.platform.clone(),
            item.source_id.clone(),
            item.status.clone(),
            item.reasons.join("; "),
            item.size_bytes.to_string(),
            item.duration_secs.map(|v| format!("{v:.2}")).unwrap_or_default(),
            item.metadata_duration_secs
                .map(|v| format!("{v:.2}"))
                .unwrap_or_default(),
            item.downloaded.to_string(),
            item.reused.to_string(),
            item.cache_path.clone().unwrap_or_default(),
            item.error.clone().unwrap_or_default(),
        ];
        csv.push_str(&row.map(|field| csv_field(&field)).join(","));
        csv.push('\n');
    }
    std::fs::write(&csv_path, csv).map_err(|e| format!("write csv: {e}"))?;

    let json = serde_json::json!({
        "generated_at": generated_at,
        "summary": summary,
        "items": items,
    });
    std::fs::write(
        &json_path,
        serde_json::to_string_pretty(&json).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("write json: {e}"))?;

    Ok((csv_path, json_path))
}

/// Download every online song that is not already cached and audit each file.
///
/// Existing cache entries are reused (and audited), local files are audited in
/// place, and failures are reported rather than aborting the run.
pub async fn cache_and_audit(
    db: Arc<Database>,
    plugins: Option<Arc<PluginManager>>,
    data_dir: PathBuf,
    concurrency: usize,
    on_progress: Option<AuditProgressFn>,
) -> Result<CacheAuditReport, String> {
    let songs = db
        .query_songs(&QueryFilter::default())
        .await
        .map_err(|e| e.to_string())?;
    let online: Vec<Song> = songs
        .into_iter()
        .filter(|song| !song.sources.is_empty())
        .collect();
    let total = online.len();

    let cache = CacheManager::new(db.as_ref().clone(), &data_dir)
        .await
        .map_err(|e| format!("cache init: {e}"))?;
    let semaphore = Arc::new(tokio::sync::Semaphore::new(concurrency.max(1)));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<CacheAuditItem>();

    for song in online {
        let cache = cache.clone();
        let plugins = plugins.clone();
        let semaphore = semaphore.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            let _permit = semaphore.acquire_owned().await;
            let item = audit_song(song, cache, plugins).await;
            let _ = tx.send(item);
        });
    }
    drop(tx);

    let mut items = Vec::with_capacity(total);
    let mut summary = CacheAuditSummary {
        total,
        ..Default::default()
    };
    let mut done = 0usize;

    while let Some(item) = rx.recv().await {
        done += 1;
        match item.status.as_str() {
            "suspect" => summary.suspect += 1,
            "error" => summary.failed += 1,
            _ => summary.ok += 1,
        }
        if item.downloaded {
            summary.downloaded += 1;
        }
        if item.reused {
            summary.reused += 1;
        }

        if let Some(callback) = &on_progress {
            callback(CacheAuditProgress {
                done,
                total,
                ok: summary.ok,
                suspect: summary.suspect,
                failed: summary.failed,
                downloaded: summary.downloaded,
                reused: summary.reused,
                current: item.title.clone(),
                status: item.status.clone(),
                reasons: item.reasons.clone(),
            });
        }
        items.push(item);
    }

    // Suspect and failed tracks first, then by title, so the report is easy to
    // scan for the entries that actually need attention.
    items.sort_by(|a, b| {
        let rank = |status: &str| match status {
            "error" => 0,
            "suspect" => 1,
            _ => 2,
        };
        rank(&a.status)
            .cmp(&rank(&b.status))
            .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
    });

    let generated_at = chrono::Local::now()
        .format("%Y/%m/%d %H:%M:%S")
        .to_string();
    let (csv_path, json_path) = write_report(&data_dir, &items, &summary, &generated_at)?;

    Ok(CacheAuditReport {
        summary,
        report_path: csv_path.to_string_lossy().to_string(),
        json_path: json_path.to_string_lossy().to_string(),
        generated_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infra::config::{resolve_plugin_dir, AppConfig};

    /// Manual, long-running task: downloads the whole online library into the
    /// cache and writes online-cache-report.{csv,json} to the app data dir.
    ///
    ///   cargo test --lib batch_cache::tests::audit_online_library -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "downloads and audits the entire online library"]
    async fn audit_online_library() {
        let data_dir = crate::app_data_dir();
        let db = Arc::new(
            Database::open(&data_dir.join("vide.db"))
                .await
                .expect("open database"),
        );
        let config = AppConfig::load(&db).await.unwrap_or_default();
        let plugin_dir = resolve_plugin_dir(&config.plugin_dir);
        assert!(
            plugin_dir.exists(),
            "plugin directory not found: {}",
            plugin_dir.display()
        );
        let plugins = Arc::new(PluginManager::init(&plugin_dir, &db, 4).await);
        eprintln!(
            "plugins: {} manifests, dir {}",
            plugins.manifest_count(),
            plugin_dir.display()
        );

        let progress: AuditProgressFn = Arc::new(|p: CacheAuditProgress| {
            if p.done % 10 == 0 || p.done == p.total {
                eprintln!(
                    "[{}/{}] ok={} suspect={} failed={} downloaded={} reused={} :: {} ({})",
                    p.done,
                    p.total,
                    p.ok,
                    p.suspect,
                    p.failed,
                    p.downloaded,
                    p.reused,
                    p.current,
                    p.status
                );
            }
        });

        let report = cache_and_audit(db, Some(plugins), data_dir, 3, Some(progress))
            .await
            .expect("cache audit");
        eprintln!(
            "DONE total={} ok={} suspect={} failed={} downloaded={} reused={}",
            report.summary.total,
            report.summary.ok,
            report.summary.suspect,
            report.summary.failed,
            report.summary.downloaded,
            report.summary.reused
        );
        eprintln!("CSV: {}", report.report_path);
        eprintln!("JSON: {}", report.json_path);
    }
}
