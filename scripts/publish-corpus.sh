#!/usr/bin/env bash
# publish-corpus.sh — walk a git checkout and publish every tracked text file
# to a codesearch-server over per-file HTTP (todo #355 stage 3).
#
# The server never reads caller-supplied paths; publication is explicit
# per-file HTTP input (server/README.md). Tracked files only (git ls-files):
# binary files and files over the 1 MiB source limit are skipped.
#
# Usage: publish-corpus.sh [--url URL] [--name NAME] [--quiet] <repo-path>
#   --url   server base URL   (default http://home.lan:39726)
#   --name  repository name   (default: basename of <repo-path>)
#   --quiet suppress per-file progress lines
#
# Prints a throughput summary: files published, bytes, wall time, files/s,
# MB/s, 409-republishes. Exits non-zero on the first failed publication.
set -euo pipefail

url="http://home.lan:39726"
name=""
quiet=0
repo=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --url) url="$2"; shift 2 ;;
    --name) name="$2"; shift 2 ;;
    --quiet) quiet=1; shift ;;
    *) repo="$1"; shift ;;
  esac
done
repo="${repo:?usage: publish-corpus.sh [--url URL] [--name NAME] [--quiet] <repo-path>}"
[[ -d "$repo/.git" || -f "$repo/.git" ]] || { echo "not a git checkout: $repo" >&2; exit 2; }
name="${name:-$(basename "$repo")}"
source_revision="$(git -C "$repo" rev-parse --short HEAD)"

api_json() { # method path json-body -> body on stdout, status on stderr-free var
  curl -sS -o "$scratch/last.json" -w '%{http_code}' -X "$1" "$url$2" \
    -H 'Content-Type: application/json' -d "$3"
}
put_file() { # relpath expected_revision
  local rel="$1" rev="$2" status
  # --rawfile + curl -d @file: large sources must never travel as argv
  # (E2BIG far below the 1 MiB contract limit).
  jq -n --arg p "$rel" --argjson r "$rev" --arg s "$source_revision" \
    --rawfile c "$repo/$rel" \
    '{path:$p, expected_revision:$r, source_revision:$s, content:$c}' \
    >"$scratch/body.json"
  status=$(curl -sS -o "$scratch/last.json" -w '%{http_code}' -X PUT \
    "$url/repositories/$name/files" -H 'Content-Type: application/json' \
    -d @"$scratch/body.json")
  echo "$status"
}
scratch="$(mktemp -d /tmp/opencode/publish-corpus.XXXXXX)"
trap 'rm -rf "$scratch"' EXIT

# Register; identical replay is allowed (HTTP contract).
status=$(api_json POST /repositories \
  "$(jq -n --arg n "$name" '{name:$n, description:"publisher corpus walk"}')")
[[ "$status" == 200 || "$status" == 201 ]] || { cat "$scratch/last.json" >&2; exit 1; }

count=0 bytes=0 republished=0
start=$(date +%s.%N)
# -z / read -d '': paths arrive verbatim — git's default core.quotePath
# C-quoting would make non-ASCII paths unresolvable and silently skipped.
while IFS= read -r -d '' rel; do
  [[ -f "$repo/$rel" ]] || continue
  size=$(stat -c %s "$repo/$rel")
  (( size > 1048576 )) && { echo "skip (>1MiB): $rel" >&2; continue; }
  if (( size > 0 )) && ! grep -Iq . "$repo/$rel"; then
    echo "skip (binary): $rel" >&2; continue
  fi
  # grep -I only rejects NUL-bearing files; Latin-1/CP1252 text passes it but
  # JSON cannot carry invalid UTF-8 (jq would substitute U+FFFD silently).
  if (( size > 0 )) && ! iconv -f UTF-8 -t UTF-8 "$repo/$rel" >/dev/null 2>&1; then
    echo "skip (non-UTF-8): $rel" >&2; continue
  fi
  status=$(put_file "$rel" 0)
  if [[ "$status" == 409 ]]; then
    # Already published by an earlier walk: read current revision, retry once
    # (HTTP contract: read state and retry deliberately after 409).
    rel_enc=$(jq -rn --arg p "$rel" '$p|@uri')
    rev=$(curl -fsS "$url/repositories/$name/file?path=$rel_enc" \
      | jq -r '.revision // 0')
    status=$(put_file "$rel" "$rev")
    republished=$((republished + 1))
  fi
  if [[ "$status" != 200 && "$status" != 201 ]]; then
    echo "FAIL ($status): $rel" >&2; cat "$scratch/last.json" >&2; exit 1
  fi
  count=$((count + 1)); bytes=$((bytes + size))
  if (( ! quiet )); then echo "published: $rel ($size B)"; fi
done < <(git -C "$repo" ls-files -z)
end=$(date +%s.%N)

elapsed=$(jq -n --argjson s "$start" --argjson e "$end" '$e - $s')
jq -n --arg name "$name" --arg source_revision "$source_revision" \
  --argjson files "$count" --argjson bytes "$bytes" \
  --argjson seconds "$elapsed" --argjson republished "$republished" \
  '{repository:$name, source_revision:$source_revision, files:$files,
    bytes:$bytes, seconds:$seconds, republished:$republished,
    files_per_second:($files / $seconds),
    mb_per_second:(($bytes / 1048576) / $seconds)}'
