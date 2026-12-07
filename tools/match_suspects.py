#!/usr/bin/env python3
"""Suggest replacements for suspicious songs using vide-admin search.

Reads an audit CSV (tools/audit_online.py output) and prints candidates.
It never writes to the database; review a candidate and apply it explicitly
with set update + run cache.
"""
import argparse
import csv
import json
import os
import re
import subprocess
import sys

ADMIN = os.environ.get("VIDE_ADMIN", "vide-admin")


def norm(text):
    return re.sub(r"[^\w]+", " ", (text or "").lower()).strip()


def score(song, track):
    title = norm(song.get("title"))
    artist = norm(song.get("artist"))
    cand_title = norm(track.get("title"))
    cand_artist = norm(track.get("artist") or "")
    value = 0
    if title and title == cand_title:
        value += 60
    elif title and (title in cand_title or cand_title in title):
        value += 35
    if artist and cand_artist and (artist == cand_artist or artist in cand_artist):
        value += 30
    expected = song.get("metadata_duration") or song.get("metadata_duration_secs")
    duration = track.get("duration")
    try:
        expected = float(expected) if expected not in ("", None) else None
        duration = float(duration) if duration is not None else None
    except ValueError:
        expected = duration = None
    if expected and duration:
        diff = abs(expected - duration)
        if diff <= 5:
            value += 10
        elif diff > 60:
            value -= 20
    return value


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("audit_csv")
    parser.add_argument("--platform", default="netease")
    parser.add_argument("--limit", type=int, default=100)
    parser.add_argument("--min-score", type=int, default=50)
    parser.add_argument("--jsonl", action="store_true")
    args = parser.parse_args()

    with open(args.audit_csv, newline="", encoding="utf-8-sig") as handle:
        rows = [row for row in csv.DictReader(handle) if row.get("status") == "suspect"]
    rows = rows[: args.limit]

    requests = [
        json.dumps({
            "op": "get.search",
            "params": {
                "platform": args.platform,
                "query": f"{row.get('title', '')} {row.get('artist', '')}".strip(),
                "limit": 8,
            },
        })
        for row in rows
    ]
    if not requests:
        return 0
    result = subprocess.run(
        [ADMIN, "--stdin-jsonl"],
        input="\n".join(requests) + "\n",
        text=True,
        capture_output=True,
        check=False,
    )
    if not result.stdout.strip():
        sys.stderr.write(result.stderr)
        return 1

    out = []
    for index, line in enumerate(result.stdout.splitlines()):
        item = json.loads(line)
        if not item.get("ok"):
            continue
        song = rows[item["index"]]
        for track in item.get("data") or []:
            value = score(song, track)
            if value >= args.min_score:
                out.append({
                    "song_id": song["song_id"],
                    "song_title": song["title"],
                    "candidate_platform": track.get("platform"),
                    "candidate_source_id": track.get("source_id"),
                    "candidate_title": track.get("title"),
                    "candidate_artist": track.get("artist"),
                    "candidate_duration": track.get("duration"),
                    "score": value,
                })

    if args.jsonl:
        for row in out:
            print(json.dumps(row, ensure_ascii=False))
    else:
        json.dump(out, sys.stdout, ensure_ascii=False, indent=2)
        print()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
