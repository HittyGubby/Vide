use std::io::Read;
use std::path::PathBuf;

use serde_json::{json, Value};
use vide_lib::admin::{AdminContext, AdminError, AdminResult, Layer};
use vide_lib::AssetKind;

const API_VERSION: u32 = 1;

fn usage() -> &'static str {
    "vide-admin — scriptable Vide management interface

Usage:
  vide-admin [--data-dir DIR] [--json|--jsonl] [--pretty] <group> ...

  get list   [QUERY] [--limit N] [--offset N]
  get song   ID... --layers db,media,assets,online [--kind audio,lyrics,cover]
  get search --platform P --query Q [--limit N]
  get parse  --url URL
  get config
  get status

  set create --json JSON | --json-file FILE
  set update ID --json JSON | --json-file FILE [--replace] [--dry-run]
  set delete ID... [--dry-run] [--keep-cache]
  set config --json JSON [--dry-run]

  run cache add    (--id ID... | --query Q) --kind audio,lyrics,cover [--force] [--concurrency N]
  run cache import --song ID --kind audio|lyrics|cover --file FILE [--replace]
  run cache verify (--id ID... | --query Q) [--kind ...]
  run cache clear  (--id ID... | --query Q) [--kind ...]
  run cache prune  [--max-size BYTES]
  run scan
  run export --out FILE
  run import --json FILE
  run plugins reload

Selectors: --id may be repeated; --query uses the Vide query language.
stdout carries JSON; diagnostics go to stderr."
}

#[derive(Default)]
struct Globals {
    data_dir: Option<PathBuf>,
    jsonl: bool,
    pretty: bool,
    stdin_jsonl: bool,
}

struct Selector {
    ids: Vec<String>,
    query: Option<String>,
}

fn take_value(args: &[String], index: &mut usize) -> Option<String> {
    *index += 1;
    args.get(*index).cloned()
}

fn parse_selector(args: &[String], allow_positional: bool) -> AdminResult<(Selector, Vec<String>)> {
    let mut selector = Selector {
        ids: Vec::new(),
        query: None,
    };
    let mut rest = Vec::new();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--id" => {
                if let Some(value) = take_value(args, &mut index) {
                    selector.ids.push(value);
                } else {
                    return Err(AdminError::invalid("--id needs a value"));
                }
            }
            "--query" => {
                if let Some(value) = take_value(args, &mut index) {
                    selector.query = Some(value);
                } else {
                    return Err(AdminError::invalid("--query needs a value"));
                }
            }
            other if other.starts_with("--") => {
                rest.push(other.to_string());
                // Keep the value of flags parsed elsewhere out of the
                // positional id list.
                if matches!(
                    other,
                    "--layers"
                        | "--kind"
                        | "--limit"
                        | "--offset"
                        | "--platform"
                        | "--file"
                        | "--song"
                        | "--json"
                        | "--json-file"
                        | "--max-size"
                        | "--out"
                ) {
                    if let Some(value) = take_value(args, &mut index) {
                        rest.push(value);
                    }
                }
            }
            other => {
                if allow_positional {
                    selector.ids.push(other.to_string());
                } else {
                    rest.push(other.to_string());
                }
            }
        }
        index += 1;
    }
    Ok((selector, rest))
}

fn parse_kinds(args: &[String], default: &[AssetKind]) -> AdminResult<Vec<AssetKind>> {
    let mut kinds = Vec::new();
    let mut index = 0;
    while index < args.len() {
        if args[index] == "--kind" {
            let Some(value) = take_value(args, &mut index) else {
                return Err(AdminError::invalid("--kind needs a value"));
            };
            for part in value.split(',') {
                let kind = AssetKind::parse(part.trim())
                    .ok_or_else(|| AdminError::invalid(format!("unknown kind: {part}")))?;
                kinds.push(kind);
            }
        }
        index += 1;
    }
    if kinds.is_empty() {
        kinds.extend_from_slice(default);
    }
    Ok(kinds)
}

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|arg| arg == name)
}

fn value_of(args: &[String], name: &str) -> Option<String> {
    let mut index = 0;
    while index < args.len() {
        if args[index] == name {
            return take_value(args, &mut index);
        }
        index += 1;
    }
    None
}

fn json_input(args: &[String]) -> AdminResult<Value> {
    let raw = if let Some(raw) = value_of(args, "--json") {
        raw
    } else if let Some(path) = value_of(args, "--json-file") {
        std::fs::read_to_string(&path)
            .map_err(|e| AdminError::new("io_error", format!("read {path}: {e}")))?
    } else {
        return Err(AdminError::invalid("--json or --json-file is required"));
    };
    serde_json::from_str(&raw).map_err(|e| AdminError::invalid(format!("invalid JSON: {e}")))
}

fn output(value: &Value, globals: &Globals) -> AdminResult<()> {
    let text = if globals.pretty {
        serde_json::to_string_pretty(value)
    } else {
        serde_json::to_string(value)
    }
    .map_err(|e| AdminError::new("invalid", e.to_string()))?;
    println!("{text}");
    Ok(())
}

fn output_list(items: &[Value], globals: &Globals) -> AdminResult<()> {
    if globals.jsonl {
        for item in items {
            println!(
                "{}",
                serde_json::to_string(item)
                    .map_err(|e| AdminError::new("invalid", e.to_string()))?
            );
        }
        Ok(())
    } else {
        output(&Value::Array(items.to_vec()), globals)
    }
}

async fn run(mut args: Vec<String>, globals: Globals) -> AdminResult<()> {
    if args.is_empty() || args[0] == "--help" || args[0] == "help" {
        println!("{}", usage());
        return Ok(());
    }

    let data_dir = globals
        .data_dir
        .clone()
        .unwrap_or_else(vide_lib::app_data_dir);
    let mut ctx = AdminContext::open(data_dir).await?;

    let group = args.remove(0);
    match group.as_str() {
        "get" => {
            let command = args.remove(0);
            match command.as_str() {
                "list" => {
                    let mut query_parts = Vec::new();
                    let mut index = 0;
                    while index < args.len() {
                        match args[index].as_str() {
                            "--limit" | "--offset" | "--with" => index += 2,
                            other if other.starts_with("--") => index += 1,
                            other => {
                                query_parts.push(other.to_string());
                                index += 1;
                            }
                        }
                    }
                    let query = query_parts.join(" ");
                    let with_media = value_of(&args, "--with")
                        .map(|value| {
                            value
                                .split(',')
                                .any(|part| part == "media" || part == "assets")
                        })
                        .unwrap_or(false);
                    let mut items: Vec<Value> = if with_media {
                        ctx.list_with_media(&query).await?
                    } else {
                        ctx.list(&query)
                            .await?
                            .iter()
                            .map(serde_json::to_value)
                            .collect::<Result<_, _>>()?
                    };
                    let offset = value_of(&args, "--offset")
                        .and_then(|value| value.parse::<usize>().ok())
                        .unwrap_or(0);
                    let limit = value_of(&args, "--limit")
                        .and_then(|value| value.parse::<usize>().ok());
                    if offset > 0 {
                        items = items.into_iter().skip(offset).collect();
                    }
                    if let Some(limit) = limit {
                        items.truncate(limit);
                    }
                    output_list(&items, &globals)?;
                }
                "song" => {
                    let (selector, _) = parse_selector(&args, true)?;
                    let layers_arg = value_of(&args, "--layers")
                        .ok_or_else(|| AdminError::invalid("--layers is required (db,media,assets,online)"))?;
                    let layers: Vec<Layer> = layers_arg
                        .split(',')
                        .map(|part| {
                            Layer::parse(part.trim())
                                .ok_or_else(|| AdminError::invalid(format!("unknown layer: {part}")))
                        })
                        .collect::<Result<_, _>>()?;
                    let kinds = parse_kinds(&args, &[])?;
                    let mut items = Vec::new();
                    for id in &selector.ids {
                        items.push(ctx.get_song_value(id, &layers, &kinds).await?);
                    }
                    output_list(&items, &globals)?;
                }
                "search" => {
                    let platform = value_of(&args, "--platform")
                        .ok_or_else(|| AdminError::invalid("--platform is required"))?;
                    let query = value_of(&args, "--query")
                        .ok_or_else(|| AdminError::invalid("--query is required"))?;
                    let limit = value_of(&args, "--limit")
                        .and_then(|value| value.parse::<usize>().ok())
                        .unwrap_or(20);
                    let tracks = ctx.search_online(&platform, &query, limit).await?;
                    output(&serde_json::to_value(tracks).map_err(|e| AdminError::new("invalid", e.to_string()))?, &globals)?;
                }
                "parse" => {
                    let url = value_of(&args, "--url")
                        .ok_or_else(|| AdminError::invalid("--url is required"))?;
                    let tracks = ctx.parse_playlist(&url).await?;
                    output(&serde_json::to_value(tracks).map_err(|e| AdminError::new("invalid", e.to_string()))?, &globals)?;
                }
                "config" => output(&ctx.config_value().await?, &globals)?,
                "status" => output(&ctx.get_status().await?, &globals)?,
                other => return Err(AdminError::invalid(format!("unknown get command: {other}"))),
            }
        }
        "set" => {
            let command = args.remove(0);
            match command.as_str() {
                "create" => {
                    let value = json_input(&args)?;
                    let dry_run = flag(&args, "--dry-run");
                    let created = ctx.create_song(value, dry_run).await?;
                    output(&json!({"ok": true, "data": created, "dry_run": dry_run}), &globals)?;
                }
                "update" => {
                    let id = args
                        .iter()
                        .find(|arg| !arg.starts_with("--"))
                        .cloned()
                        .ok_or_else(|| AdminError::invalid("set update needs a song id"))?;
                    let patch = json_input(&args)?;
                    let updated = ctx
                        .update_song(&id, patch, flag(&args, "--replace"), flag(&args, "--dry-run"))
                        .await?;
                    output(&json!({"ok": true, "data": updated}), &globals)?;
                }
                "delete" => {
                    let (selector, _) = parse_selector(&args, true)?;
                    let result = ctx
                        .delete_songs(&selector.ids, flag(&args, "--keep-cache"), flag(&args, "--dry-run"))
                        .await?;
                    output(&result, &globals)?;
                }
                "config" => {
                    let patch = json_input(&args)?;
                    let result = ctx.set_config(patch, flag(&args, "--dry-run")).await?;
                    output(&result, &globals)?;
                }
                other => return Err(AdminError::invalid(format!("unknown set command: {other}"))),
            }
        }
        "run" => {
            let command = args.remove(0);
            match command.as_str() {
                "cache" => {
                    let action = args.remove(0);
                    match action.as_str() {
                        "add" => {
                            let (selector, _) = parse_selector(&args, false)?;
                            let kinds = parse_kinds(&args, &[AssetKind::Audio])?;
                            let songs = ctx
                                .select_songs(&selector.ids, selector.query.as_deref())
                                .await?;
                            let concurrency = value_of(&args, "--concurrency")
                                .and_then(|value| value.parse::<usize>().ok())
                                .unwrap_or(4);
                            let result = ctx
                                .cache_add(&songs, &kinds, flag(&args, "--force"), concurrency)
                                .await?;
                            output(&Value::Array(result), &globals)?;
                        }
                        "import" => {
                            let id = value_of(&args, "--song")
                                .ok_or_else(|| AdminError::invalid("--song is required"))?;
                            let kind = value_of(&args, "--kind")
                                .and_then(|value| AssetKind::parse(&value))
                                .ok_or_else(|| AdminError::invalid("--kind audio|lyrics|cover is required"))?;
                            let file = value_of(&args, "--file")
                                .ok_or_else(|| AdminError::invalid("--file is required"))?;
                            let result = ctx
                                .cache_import(&id, kind, std::path::Path::new(&file), flag(&args, "--replace"))
                                .await?;
                            output(&result, &globals)?;
                        }
                        "verify" => {
                            let (selector, _) = parse_selector(&args, false)?;
                            let kinds = parse_kinds(&args, &[])?;
                            let songs = ctx
                                .select_songs(&selector.ids, selector.query.as_deref())
                                .await?;
                            let result = ctx.cache_verify(&songs, &kinds).await?;
                            output(&Value::Array(result), &globals)?;
                        }
                        "clear" => {
                            let (selector, _) = parse_selector(&args, false)?;
                            let kinds = parse_kinds(&args, &[])?;
                            let songs = ctx
                                .select_songs(&selector.ids, selector.query.as_deref())
                                .await?;
                            let result = ctx.cache_clear(&songs, &kinds).await?;
                            output(&result, &globals)?;
                        }
                        "prune" => {
                            let max_size = value_of(&args, "--max-size")
                                .and_then(|value| value.parse::<u64>().ok());
                            let result = ctx.cache_prune(max_size).await?;
                            output(&result, &globals)?;
                        }
                        other => return Err(AdminError::invalid(format!("unknown cache action: {other}"))),
                    }
                }
                "scan" => {
                    let result = ctx.scan().await?;
                    output(&serde_json::to_value(result).map_err(|e| AdminError::new("invalid", e.to_string()))?, &globals)?;
                }
                "export" => {
                    let out = value_of(&args, "--out")
                        .ok_or_else(|| AdminError::invalid("--out is required"))?;
                    let result = ctx.export(std::path::Path::new(&out)).await?;
                    output(&result, &globals)?;
                }
                "import" => {
                    let file = value_of(&args, "--json")
                        .ok_or_else(|| AdminError::invalid("--json FILE is required"))?;
                    let result = ctx.import(std::path::Path::new(&file)).await?;
                    output(&result, &globals)?;
                }
                "plugins" => {
                    let action = args.remove(0);
                    if action != "reload" {
                        return Err(AdminError::invalid("only 'run plugins reload' is supported"));
                    }
                    let result = ctx.reload_plugins().await?;
                    output(&result, &globals)?;
                }
                other => return Err(AdminError::invalid(format!("unknown run command: {other}"))),
            }
        }
        other => return Err(AdminError::invalid(format!("unknown command: {other}"))),
    }
    Ok(())
}

fn ids_param(params: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    if let Some(id) = params.get("id").and_then(Value::as_str) {
        ids.push(id.to_string());
    }
    if let Some(list) = params.get("ids").and_then(Value::as_array) {
        for value in list {
            if let Some(id) = value.as_str() {
                ids.push(id.to_string());
            }
        }
    }
    ids
}

fn query_param(params: &Value) -> Option<String> {
    params
        .get("query")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn kinds_param(params: &Value, default: &[AssetKind]) -> AdminResult<Vec<AssetKind>> {
    let mut kinds = Vec::new();
    if let Some(value) = params.get("kind").and_then(Value::as_str) {
        for part in value.split(',') {
            kinds.push(
                AssetKind::parse(part.trim())
                    .ok_or_else(|| AdminError::invalid(format!("unknown kind: {part}")))?,
            );
        }
    }
    if let Some(list) = params.get("kinds").and_then(Value::as_array) {
        for value in list {
            let Some(name) = value.as_str() else { continue };
            kinds.push(
                AssetKind::parse(name)
                    .ok_or_else(|| AdminError::invalid(format!("unknown kind: {name}")))?,
            );
        }
    }
    if kinds.is_empty() {
        kinds.extend_from_slice(default);
    }
    Ok(kinds)
}

fn layers_param(params: &Value) -> AdminResult<Vec<Layer>> {
    let mut layers = Vec::new();
    if let Some(value) = params.get("layers").and_then(Value::as_str) {
        for part in value.split(',') {
            layers.push(
                Layer::parse(part.trim())
                    .ok_or_else(|| AdminError::invalid(format!("unknown layer: {part}")))?,
            );
        }
    }
    if let Some(list) = params.get("layers").and_then(Value::as_array) {
        for value in list {
            let Some(name) = value.as_str() else { continue };
            layers.push(
                Layer::parse(name)
                    .ok_or_else(|| AdminError::invalid(format!("unknown layer: {name}")))?,
            );
        }
    }
    if layers.is_empty() {
        return Err(AdminError::invalid("layers is required"));
    }
    Ok(layers)
}

fn bool_param(params: &Value, name: &str) -> bool {
    params.get(name).and_then(Value::as_bool).unwrap_or(false)
}

async fn dispatch_op(
    ctx: &mut AdminContext,
    op: &str,
    params: &Value,
) -> AdminResult<Value> {
    match op {
        "get.list" => {
            let query = query_param(params).unwrap_or_default();
            let with_media = bool_param(params, "with_media")
                || params
                    .get("with")
                    .and_then(Value::as_str)
                    .map(|value| value.split(',').any(|part| part == "media" || part == "assets"))
                    .unwrap_or(false);
            let mut items = if with_media {
                ctx.list_with_media(&query).await?
            } else {
                ctx.list(&query)
                    .await?
                    .iter()
                    .map(serde_json::to_value)
                    .collect::<Result<Vec<_>, _>>()?
            };
            let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
            let limit = params.get("limit").and_then(Value::as_u64).map(|v| v as usize);
            if offset > 0 {
                items = items.into_iter().skip(offset).collect();
            }
            if let Some(limit) = limit {
                items.truncate(limit);
            }
            Ok(Value::Array(items))
        }
        "get.song" => {
            let ids = ids_param(params);
            if ids.is_empty() {
                return Err(AdminError::invalid("id/ids is required"));
            }
            let layers = layers_param(params)?;
            let kinds = kinds_param(params, &[])?;
            let mut items = Vec::new();
            for id in ids {
                items.push(ctx.get_song_value(&id, &layers, &kinds).await?);
            }
            Ok(Value::Array(items))
        }
        "get.search" => {
            let platform = params
                .get("platform")
                .and_then(Value::as_str)
                .ok_or_else(|| AdminError::invalid("platform is required"))?;
            let query = query_param(params)
                .ok_or_else(|| AdminError::invalid("query is required"))?;
            let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
            let tracks = ctx.search_online(platform, &query, limit).await?;
            Ok(serde_json::to_value(tracks)?)
        }
        "get.parse" => {
            let url = params
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| AdminError::invalid("url is required"))?;
            Ok(serde_json::to_value(ctx.parse_playlist(url).await?)?)
        }
        "get.config" => ctx.config_value().await,
        "get.status" => ctx.get_status().await,
        "set.create" => {
            let value = params
                .get("song")
                .or_else(|| params.get("value"))
                .cloned()
                .ok_or_else(|| AdminError::invalid("song/value is required"))?;
            let dry_run = bool_param(params, "dry_run");
            Ok(json!({
                "ok": true,
                "data": ctx.create_song(value, dry_run).await?,
                "dry_run": dry_run,
            }))
        }
        "set.update" => {
            let id = params
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| AdminError::invalid("id is required"))?;
            let patch = params
                .get("patch")
                .cloned()
                .ok_or_else(|| AdminError::invalid("patch is required"))?;
            let updated = ctx
                .update_song(
                    id,
                    patch,
                    bool_param(params, "replace"),
                    bool_param(params, "dry_run"),
                )
                .await?;
            Ok(json!({"ok": true, "data": updated}))
        }
        "set.delete" => {
            let ids = ids_param(params);
            if ids.is_empty() {
                return Err(AdminError::invalid("id/ids is required"));
            }
            ctx.delete_songs(
                &ids,
                bool_param(params, "keep_cache"),
                bool_param(params, "dry_run"),
            )
            .await
        }
        "set.config" => {
            let patch = params
                .get("patch")
                .cloned()
                .ok_or_else(|| AdminError::invalid("patch is required"))?;
            ctx.set_config(patch, bool_param(params, "dry_run")).await
        }
        "run.cache.add" => {
            let ids = ids_param(params);
            let songs = ctx
                .select_songs(&ids, query_param(params).as_deref())
                .await?;
            let kinds = kinds_param(params, &[AssetKind::Audio])?;
            let concurrency = params
                .get("concurrency")
                .and_then(Value::as_u64)
                .unwrap_or(4) as usize;
            Ok(Value::Array(
                ctx.cache_add(&songs, &kinds, bool_param(params, "force"), concurrency)
                    .await?,
            ))
        }
        "run.cache.import" => {
            let id = params
                .get("song")
                .or_else(|| params.get("id"))
                .and_then(Value::as_str)
                .ok_or_else(|| AdminError::invalid("song is required"))?;
            let kind = params
                .get("kind")
                .and_then(Value::as_str)
                .and_then(AssetKind::parse)
                .ok_or_else(|| AdminError::invalid("kind is required"))?;
            let file = params
                .get("file")
                .and_then(Value::as_str)
                .ok_or_else(|| AdminError::invalid("file is required"))?;
            ctx.cache_import(
                id,
                kind,
                std::path::Path::new(file),
                bool_param(params, "replace"),
            )
            .await
        }
        "run.cache.verify" => {
            let ids = ids_param(params);
            let songs = ctx
                .select_songs(&ids, query_param(params).as_deref())
                .await?;
            let kinds = kinds_param(params, &[])?;
            Ok(Value::Array(ctx.cache_verify(&songs, &kinds).await?))
        }
        "run.cache.clear" => {
            let ids = ids_param(params);
            let songs = ctx
                .select_songs(&ids, query_param(params).as_deref())
                .await?;
            let kinds = kinds_param(params, &[])?;
            ctx.cache_clear(&songs, &kinds).await
        }
        "run.cache.prune" => {
            let max_size = params.get("max_size").and_then(Value::as_u64);
            ctx.cache_prune(max_size).await
        }
        "run.scan" => Ok(serde_json::to_value(ctx.scan().await?)?),
        "run.export" => {
            let out = params
                .get("out")
                .and_then(Value::as_str)
                .ok_or_else(|| AdminError::invalid("out is required"))?;
            ctx.export(std::path::Path::new(out)).await
        }
        "run.import" => {
            let file = params
                .get("file")
                .and_then(Value::as_str)
                .ok_or_else(|| AdminError::invalid("file is required"))?;
            ctx.import(std::path::Path::new(file)).await
        }
        "run.plugins.reload" => ctx.reload_plugins().await,
        other => Err(AdminError::invalid(format!("unknown op: {other}"))),
    }
}

async fn run_batch(globals: Globals) -> i32 {
    let data_dir = globals
        .data_dir
        .clone()
        .unwrap_or_else(vide_lib::app_data_dir);
    let mut ctx = match AdminContext::open(data_dir).await {
        Ok(ctx) => ctx,
        Err(error) => {
            eprintln!(
                "{}",
                serde_json::to_string(&json!({
                    "api_version": API_VERSION,
                    "ok": false,
                    "error": {"code": error.code, "message": error.message},
                }))
                .unwrap_or_default()
            );
            return 1;
        }
    };

    let mut input = String::new();
    if let Err(error) = std::io::stdin().read_to_string(&mut input) {
        eprintln!(
            "{}",
            serde_json::to_string(&json!({
                "api_version": API_VERSION,
                "ok": false,
                "error": {"code": "io_error", "message": error.to_string()},
            }))
            .unwrap_or_default()
        );
        return 1;
    }

    let mut failures = 0usize;
    for (index, line) in input.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let parsed: Result<Value, _> = serde_json::from_str(line);
        let request = match parsed {
            Ok(value) => value,
            Err(error) => {
                failures += 1;
                println!(
                    "{}",
                    serde_json::to_string(&json!({
                        "index": index,
                        "ok": false,
                        "error": {"code": "invalid", "message": error.to_string()},
                    }))
                    .unwrap_or_default()
                );
                continue;
            }
        };
        let op = request.get("op").and_then(Value::as_str).unwrap_or_default();
        let params = request.get("params").cloned().unwrap_or(Value::Null);
        let result = dispatch_op(&mut ctx, op, &params).await;
        match result {
            Ok(data) => println!(
                "{}",
                serde_json::to_string(&json!({"index": index, "op": op, "ok": true, "data": data}))
                    .unwrap_or_default()
            ),
            Err(error) => {
                failures += 1;
                println!(
                    "{}",
                    serde_json::to_string(&json!({
                        "index": index,
                        "op": op,
                        "ok": false,
                        "error": {"code": error.code, "message": error.message},
                    }))
                    .unwrap_or_default()
                );
            }
        }
    }
    if failures > 0 { 1 } else { 0 }
}

#[tokio::main]
async fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut globals = Globals::default();

    if args.iter().any(|arg| arg == "--version") {
        println!("vide-admin {} (api {})", env!("CARGO_PKG_VERSION"), API_VERSION);
        return;
    }

    // Extract global flags anywhere in the command line.
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--data-dir" => {
                index += 1;
                globals.data_dir = args.get(index).map(PathBuf::from);
                args.remove(index);
                args.remove(index - 1);
                index -= 1;
            }
            "--jsonl" => {
                globals.jsonl = true;
                args.remove(index);
            }
            "--pretty" => {
                globals.pretty = true;
                args.remove(index);
            }
            "--stdin-jsonl" => {
                globals.stdin_jsonl = true;
                args.remove(index);
            }
            _ => index += 1,
        }
    }

    if globals.stdin_jsonl {
        let code = run_batch(globals).await;
        if code != 0 {
            std::process::exit(code);
        }
        return;
    }

    match run(args, globals).await {
        Ok(()) => {}
        Err(error) => {
            let value = json!({
                "api_version": API_VERSION,
                "ok": false,
                "error": {"code": error.code, "message": error.message},
            });
            eprintln!(
                "{}",
                serde_json::to_string(&value).unwrap_or_else(|_| "{\"ok\":false}".to_string())
            );
            std::process::exit(1);
        }
    }
}
