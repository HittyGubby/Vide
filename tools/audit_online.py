#!/usr/bin/env python3
"""Audit online songs through vide-admin and write a CSV report.

Usage:
  python3 tools/audit_online.py [--limit N] [--out PATH]

Requires vide-admin on PATH (or set VIDE_ADMIN). Uses one batch
--stdin-jsonl process for all get.song requests.
"""
import argparse
import csv
import json
import os
import subprocess
import sys

ADMIN = os.environ.get("VIDE_ADMIN", "vide-admin")


def run(args, stdin=None):
    return subprocess.run(
        [ADMIN, *args],
        input=stdin,
        text=True,
        capture_output=True,
        check=False,
    )


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--limit", type=int, default=0)
    parser.add_argument("--out", default=os.path.expanduser("~/.local/share/vide/reports/online-audit.csv"))
    args = parser.parse_args()

    listing = run(["get", "list", "", "--jsonl"])
    if listing.returncode != 0:
        sys.stderr.write(listing.stderr)
        return 1
    songs = []
    for line in listing.stdout.splitlines():
        if not line.strip():
            continue
        song = json.loads(line)
        if not song.get("sources"):
            continue
        songs.append(song)
        if args.limit and len(songs) >= args.limit:
            break

    requests = []
    for song in songs:
        requests.append(json.dumps({
            "op": "get.song",
            "params": {
                "id": song["id"],
                "layers": ["db", "media", "assets"],
                "kinds": ["audio", "lyrics"],
            },
        }))
    result = run(["--stdin-jsonl"], stdin="\n".join(requests) + "\n")
    if not result.stdout.strip():
        sys.stderr.write(result.stderr)
        return 1

    rows = []
    by_id = {song["id"]: song for song in songs}
    for line in result.stdout.splitlines():
        item = json.loads(line)
        if not item.get("ok"):
            rows.append({
                "song_id": item.get("op", ""),
                "title": "",
                "artist": "",
                "platform": "",
                "status": "error",
                "reasons": item.get("error", {}).get("message", ""),
                "size": "",
                "duration": "",
                "metadata_duration": "",
                "path": "",
            })
            continue
        data = item["data"][0]
        db = data.get("db", {})
        metadata = db.get("metadata") or {}
        media = data.get("media") or {}
        files = media.get("files") or []
        audio = next((f for f in files if f.get("size", 0) > 0), files[0] if files else {})
        size = audio.get("size", 0)
        duration = audio.get("duration_secs")
        expected = metadata.get("duration")
        reasons = []
        if not media.get("path"):
            reasons.append("缺少本地/缓存音频")
        if size == 0:
            reasons.append("文件为空")
        if duration is None:
            reasons.append("无法读取时长")
        else:
            if duration < 30:
                reasons.append(f"时长过短（{duration:.1f}s < 30s）")
            if abs(duration - 30) <= 2:
                reasons.append("恰好 30 秒，疑似试听")
            if abs(duration - 60) <= 2:
                reasons.append("恰好 60 秒，疑似试听")
            if expected and expected >= 20:
                diff = abs(expected - duration)
                if diff >= 30 or (duration < expected * 0.6 and diff >= 15):
                    reasons.append(f"与元数据时长不符（{expected:.0f}s / {duration:.0f}s）")
        sources = (db.get("sources") or [])
        platform = sources[0]["platform"] if sources else ""
        rows.append({
            "song_id": db.get("id", ""),
            "title": db.get("title", ""),
            "artist": db.get("artist", ""),
            "platform": platform,
            "status": "suspect" if reasons else "ok",
            "reasons": "; ".join(reasons),
            "size": size,
            "duration": "" if duration is None else f"{duration:.2f}",
            "metadata_duration": "" if expected is None else f"{expected:.2f}",
            "path": media.get("path", ""),
        })

    os.makedirs(os.path.dirname(args.out), exist_ok=True)
    fields = ["song_id", "title", "artist", "platform", "status", "reasons",
              "size", "duration", "metadata_duration", "path"]
    with open(args.out, "w", newline="", encoding="utf-8-sig") as handle:
        writer = csv.DictWriter(handle, fieldnames=fields)
        writer.writeheader()
        writer.writerows(rows)
    print(f"wrote {len(rows)} rows to {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
