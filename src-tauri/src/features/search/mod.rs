use crate::infra::db::Database;
use crate::models::song::Song;
use crate::models::tag::Tag;
use crate::models::SongId;

pub mod fuzzy;
pub mod parser;

use fuzzy::FuzzyMatch;
use parser::{build_tag_index, parse_query};

/// A trailing SORT BY directive, parsed by core so the CLI and the UI share
/// exactly one implementation.
#[derive(Debug, Clone)]
pub struct SortSpec {
    pub field: String,
    pub asc: bool,
}

/// Split a trailing "SORT BY field [ASC|DESC]" from the filter query.
/// A SORT BY inside a quoted CONTAINS value is not a directive.
pub fn split_sort_clause(query: &str) -> (String, Option<SortSpec>) {
    let lower = query.to_ascii_lowercase();
    let mut candidates = Vec::new();
    let mut in_quote = false;
    let mut escaped = false;
    for (index, ch) in query.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_quote = !in_quote;
            continue;
        }
        if !in_quote
            && lower[index..].starts_with("sort by")
            && (index == 0 || query[..index].chars().next_back().is_some_and(char::is_whitespace))
        {
            candidates.push(index);
        }
    }

    for start in candidates.into_iter().rev() {
        let mut rest = query[start + "sort by".len()..].trim_start();
        let field_len = rest
            .char_indices()
            .take_while(|(_, ch)| ch.is_ascii_alphanumeric() || *ch == '_')
            .last()
            .map(|(i, ch)| i + ch.len_utf8())
            .unwrap_or(0);
        if field_len == 0 {
            continue;
        }
        let field = rest[..field_len].to_string();
        rest = rest[field_len..].trim();
        let asc = if rest.is_empty() {
            true
        } else {
            let upper = rest.to_ascii_uppercase();
            if upper == "ASC" {
                true
            } else if upper == "DESC" {
                false
            } else {
                continue;
            }
        };
        let filter = query[..start].trim().to_string();
        return (filter, Some(SortSpec { field, asc }));
    }
    (query.trim().to_string(), None)
}

fn display_title(song: &Song) -> &str {
    song.metadata
        .display_title
        .as_deref()
        .unwrap_or(&song.title)
}

fn display_artist(song: &Song) -> &str {
    song.metadata
        .artist_override
        .as_deref()
        .unwrap_or(&song.artist)
}

fn display_album(song: &Song) -> &str {
    song.metadata
        .album_override
        .as_deref()
        .unwrap_or(&song.album)
}

enum SortKey {
    Number(f64),
    Text(String),
}

fn sort_key(song: &Song, field: &str) -> SortKey {
    match field.to_ascii_lowercase().as_str() {
        "title" | "name" | "song_metadata" => SortKey::Text(display_title(song).to_lowercase()),
        "artist" => SortKey::Text(display_artist(song).to_lowercase()),
        "album" => SortKey::Text(display_album(song).to_lowercase()),
        "tags" => SortKey::Text(
            song.tags
                .iter()
                .map(|tag| format!("{}:{}", tag.namespace, tag.value))
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase(),
        ),
        "added_time" => SortKey::Text(song.metadata.added_time.clone().unwrap_or_default()),
        "duration" => SortKey::Number(song.metadata.duration.unwrap_or(0.0)),
        "play_count" => SortKey::Number(song.metadata.play_count as f64),
        "file_name" => SortKey::Text(
            song.metadata.file_name.clone().unwrap_or_default().to_lowercase(),
        ),
        "notes" => SortKey::Text(
            song.metadata.notes.clone().unwrap_or_default().to_lowercase(),
        ),
        "path" => SortKey::Text(
            song.paths
                .iter()
                .map(|path| path.to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase(),
        ),
        "source" => SortKey::Text(
            song.sources
                .iter()
                .map(|source| source.platform.clone())
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase(),
        ),
        _ => SortKey::Text(display_title(song).to_lowercase()),
    }
}

fn sort_songs(songs: &mut [Song], spec: &SortSpec) {
    songs.sort_by(|left, right| {
        let ordering = match (sort_key(left, &spec.field), sort_key(right, &spec.field)) {
            (SortKey::Number(a), SortKey::Number(b)) => a.partial_cmp(&b).unwrap_or(std::cmp::Ordering::Equal),
            (a, b) => {
                let a = match a { SortKey::Text(value) => value, SortKey::Number(value) => value.to_string() };
                let b = match b { SortKey::Text(value) => value, SortKey::Number(value) => value.to_string() };
                a.cmp(&b)
            }
        };
        if spec.asc { ordering } else { ordering.reverse() }
    });
}

/// Structured search: parse a query string and return matching songs.
///
/// Supports boolean operators (AND/OR/NOT), tag filters (ns:value),
/// and text field filters (field CONTAINS "value").
pub async fn search(db: &Database, query: &str) -> Result<Vec<Song>, String> {
    // Search the library set (paths OR tags), not every row in the songs
    // table: online search results that were made playable but never saved
    // into the library must not leak into a library query.
    let songs = db
        .list_library_songs()
        .await
        .map_err(|e| e.to_string())?;

    if songs.is_empty() {
        return Ok(Vec::new());
    }

    // query_songs now attaches tags, so build the tag index from them instead
    // of issuing a second full scan.
    let all_tags: Vec<(SongId, Tag)> = songs
        .iter()
        .flat_map(|song| {
            song.tags
                .iter()
                .cloned()
                .map(|tag| (song.id.clone(), tag))
        })
        .collect();
    let tag_index = build_tag_index(&all_tags);

    let (filter, sort) = split_sort_clause(query);

    let mut results = if filter.trim().is_empty() {
        songs.clone()
    } else {
        // Parse and evaluate
        let ast = parse_query(&filter).map_err(|e| e.to_string())?;

        // Lyrics CONTAINS is resolved through the FTS index, not metadata.
        let mut lyrics_values = Vec::new();
        parser::collect_text_filters(&ast, "lyrics", &mut lyrics_values);
        let mut lyrics_index = parser::LyricsIndex::new();
        for value in lyrics_values {
            if value.trim().is_empty() {
                continue;
            }
            let match_query = value
                .split_whitespace()
                .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" AND ");
            if let Ok(ids) = db.search_lyrics(&match_query).await {
                lyrics_index.insert(value, ids.into_iter().collect());
            }
        }

        parser::evaluate_with_lyrics(&ast, &songs, &tag_index, &lyrics_index)
    };

    if let Some(sort) = sort {
        sort_songs(&mut results, &sort);
    }

    Ok(results)
}

/// Secondary fuzzy search: match songs by loose text matching on
/// title, artist, and album. Returns results sorted by relevance.
pub async fn fuzzy_search_songs(
    db: &Database,
    text: &str,
) -> Result<Vec<FuzzyMatch>, String> {
    let songs = db
        .list_library_songs()
        .await
        .map_err(|e| e.to_string())?;

    Ok(fuzzy::fuzzy_search(text, &songs))
}

/// Autocomplete suggestions for the search bar.
///
/// Returns up to `limit` suggestions matching the given prefix.
/// Suggestions include tag namespaces, field names, and known values.
pub async fn autocomplete(
    db: &Database,
    prefix: &str,
    limit: usize,
) -> Result<Vec<String>, String> {
    let mut suggestions: Vec<String> = Vec::new();
    let prefix = prefix.to_lowercase();

    // Field names
    let fields = [
        "song_metadata", "tags", "id", "title", "artist", "album", "source",
        "source_id", "path", "file_name", "notes", "lyrics",
        "added_time", "duration", "play_count",
    ];
    for f in &fields {
        if f.starts_with(&prefix) {
            suggestions.push(f.to_string());
        }
    }

    // Tag namespaces from the database
    if let Ok(namespaces) = crate::features::tags::get_namespaces(db).await {
        for ns in &namespaces {
            if ns.to_lowercase().starts_with(&prefix) {
                suggestions.push(format!("{}:", ns));
            }
        }
    }

    // Song title prefix matches. Use the same prefix-matching query as the
    // editor so a large library cannot hide later titles behind a LIMIT filled
    // with unrelated substring hits.
    if let Ok(titles) = db.query_field_values("title", &prefix, limit).await {
        for title in titles {
            if suggestions.len() >= limit {
                break;
            }
            // Keep a title containing quotes/backslashes a valid query string.
            let escaped = title.replace('\\', "\\\\").replace('"', "\\\"");
            let s = format!("title CONTAINS \"{escaped}\"");
            if !suggestions.contains(&s) {
                suggestions.push(s);
            }
        }
    }

    suggestions.truncate(limit);
    Ok(suggestions)
}

#[cfg(test)]
mod tests {
    use super::split_sort_clause;

    #[test]
    fn sort_directive_is_split_from_filter() {
        let (filter, sort) =
            split_sort_clause("title CONTAINS \"hello\" SORT BY added_time DESC");
        assert_eq!(filter, "title CONTAINS \"hello\"");
        let sort = sort.expect("sort");
        assert_eq!(sort.field, "added_time");
        assert!(!sort.asc);

        let (filter, sort) = split_sort_clause("SORT BY title");
        assert!(filter.is_empty());
        assert!(sort.expect("sort").asc);

        // A SORT BY inside a quoted value is not a directive.
        let (filter, sort) = split_sort_clause("title CONTAINS \"sort by title\"");
        assert_eq!(filter, "title CONTAINS \"sort by title\"");
        assert!(sort.is_none());
    }
}
