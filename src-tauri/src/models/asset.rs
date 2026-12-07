use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::models::song::SongId;

/// One managed file asset for a song.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AssetKind {
    Audio,
    Lyrics,
    Cover,
    /// Logical online metadata cache; no file row is stored.
    Metadata,
}

impl AssetKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            AssetKind::Audio => "audio",
            AssetKind::Lyrics => "lyrics",
            AssetKind::Cover => "cover",
            AssetKind::Metadata => "metadata",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "audio" => Some(AssetKind::Audio),
            "lyrics" | "lyric" => Some(AssetKind::Lyrics),
            "cover" | "image" => Some(AssetKind::Cover),
            "metadata" | "meta" => Some(AssetKind::Metadata),
            _ => None,
        }
    }
}

impl std::fmt::Display for AssetKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A file asset tracked on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetEntry {
    pub song_id: SongId,
    pub kind: AssetKind,
    pub path: PathBuf,
    pub size: u64,
    pub source: String,
    pub last_used: u64,
    pub valid: bool,
    pub mtime: u64,
}
