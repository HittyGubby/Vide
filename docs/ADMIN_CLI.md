# vide-admin

Scriptable management interface for Vide. The CLI links the same Rust core as
the desktop app and server: it reads/writes the same SQLite database, uses the
same plugin runtime and the same asset/cache directories.

The client does not carry management UI; use this binary from scripts.

## Install and data directory

    vide-admin --version
    vide-admin --data-dir ~/.local/share/vide get status --pretty

Default data dir is the platform app data dir (for example
~/.local/share/vide). Storage layout migration is not part of the runtime;
the local library was migrated manually once. Stop the desktop app and
vide.service before bulk writes against the same database.

Everything the app stores as a file lives under assets/:

    assets/audio      audio files
    assets/lyrics     lyrics files
    assets/covers     per-song covers
    assets/images     remote image cache (keyed by URL hash)
    assets/analysis   playback analysis (recomputable)

## Output contract

- stdout: JSON (or JSONL with --jsonl).
- --stdin-jsonl: read one request per line and emit one result per line:

    {"op":"get.song","params":{"id":"...","layers":["db","media"]}}

  Each result is {"index":N,"op":"...","ok":true,"data":...} or an error
  object. The process exits 1 if any request failed; every request is
  attempted.
- stderr: diagnostics.
- errors:

    {"api_version":1,"ok":false,"error":{"code":"not_found","message":"..."}}

Exit codes: 0 success, 1 command error, 2 usage error.

## get

    get list  [QUERY] [--limit N] [--offset N] [--with media]
    get song  ID... --layers db,media,assets,online [--kind audio,lyrics,cover]
    get search --platform P --query Q [--limit N]
    get parse  --url URL
    get config
    get status

- get list uses the same query language as the desktop app, including
  SORT BY field ASC|DESC. Empty query returns the whole library.
- --with media adds assets/media summaries from the database (no probe,
  no network); use get song --layers media for actual duration.
- --layers is mandatory for get song: db, media (actual audio file),
  assets (lyrics/cover files), online (plugin resolve). No implicit layer.
- get song returns file paths only; it never returns binary content. Read the
  path to get lyrics/cover bytes.
- get parse parses an online list URL; it does not write to the database.
  Select entries in your script, then set create.
- get status is read-only (version, library/assets/plugins).
- get config is the writable management config; use set config.

Examples:

    vide-admin get list 'playlist:Best! SORT BY title ASC' --jsonl
    vide-admin get song SONG_ID --layers db,media,assets --kind audio,lyrics --pretty
    vide-admin get search --platform netease --query "hello" --limit 10

## set

    set create --json JSON | --json-file FILE
    set update ID --json JSON | --json-file FILE [--replace] [--dry-run]
    set delete ID... [--dry-run] [--keep-cache]
    set config --json JSON [--dry-run]

- set create accepts a full Song JSON (id required).
- set update is a JSON merge patch. Objects merge; arrays are replaced.
  This applies to tags/sources/paths. Use get then modify then set.
- --replace replaces the whole Song object (id is forced to the path id).
- set delete cascades sources/tags/paths/assets; --keep-cache leaves files.
- set config patches library_roots, exclude_roots, plugin_dir,
  concurrency_limits, scan_extensions.

## run

    run cache add    (--id ID... | --query Q) --kind audio,lyrics,cover,metadata [--force] [--concurrency N]
    run cache import --song ID --kind audio|lyrics|cover --file FILE [--replace]
    run cache verify (--id ID... | --query Q) [--kind ...]
    run cache clear  (--id ID... | --query Q) [--kind ...]
    run cache prune  [--max-size BYTES]
    run scan
    run export --out FILE
    run import --json FILE
    run plugins reload

Cache semantics:

- add fetches from the plugin. An existing valid cache is reused (hit);
  --force is the only way to replace it. Songs run concurrently with
  --concurrency (default 4, max 16); kinds within one song stay ordered.
- import brings a user file into the asset store. Without --replace an
  existing valid asset is a conflict.
- Automatic playback/cache paths never overwrite an existing valid cache and
  never judge its duration/content; auditing is a script concern.
- metadata is a logical cache kind (resolve online info into the DB), no file.
- verify reports missing/empty/size-mismatch/undecodable files; it does not
  modify them.
- prune applies the explicit policy (LRU to max size, drop invalid rows).
- clear deletes files and rows; lyrics also clears the FTS index.

Selectors:

- --id may be repeated.
- --query uses the Vide query language.
- Batch operations execute one song at a time; failures are per-result.

## Examples

Audit online songs (skeleton; use --jsonl and a script):

    vide-admin get list 'playlist:online' --jsonl \
      | jq -r .id \
      | while read id; do
          vide-admin get song "$id" --layers assets --kind audio --jsonl
        done

Replace a broken track with a local file:

    vide-admin run cache import --song SONG_ID --kind audio --file ./fixed.flac --replace
    vide-admin run cache verify --id SONG_ID --kind audio

Use another platform's source for a song:

    vide-admin set update SONG_ID --json '{"sources":[{"platform":"netease","id":"NEW_ID"}]}'
    vide-admin run cache add --id SONG_ID --kind audio --force
    vide-admin get song SONG_ID --layers media,assets --pretty

## Not in scope

- GUI interaction state (desktop lyrics, theme, shortcuts).
- Player/runtime control. It must be implemented in the process that owns
  PlayerManager; direct mpv socket control is intentionally excluded.
- Fixed playlists. Lists are queries; online/local list URLs are parsed with
  get parse and materialized only by explicit script decisions.
