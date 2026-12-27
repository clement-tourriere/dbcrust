#!/usr/bin/env bash
# Single source of truth for DBCrust's Cargo feature check matrix.
# Used both locally (`mise run check:features`) and in CI (3 sequential shards).
# DuckDB is intentionally excluded here: its C++ amalgamation has its own
# workflow (`.github/workflows/duckdb.yml`). Oracle is included; its live tests
# run in `.github/workflows/oracle.yml`.
#
# Usage:
#   check_features.sh                 run all 25 feature sets
#   check_features.sh --shard 1|2|3   run one shard (8 or 9 sets sharing one target dir)
#   check_features.sh --list [--shard N]
set -euo pipefail

# Grouped so each shard shares heavy dependencies (sqlx in 1, reqwest in 2,
# AWS SDK crates in 3) inside one target directory.
SHARD_1=(
  ""
  "standard"
  "standard,python"
  "postgres"
  "mysql"
  "sqlite"
  "redshift"
  "mssql"
  "oracle"
)

SHARD_2=(
  "mongodb"
  "clickhouse"
  "elasticsearch"
  "white-dragon"
  "redis"
  "libsql"
  "influxdb"
  "docker"
)

SHARD_3=(
  "s3"
  "dynamodb"
  "cloudwatch"
  "aws"
  "files"
  "ai"
  "explain-tui"
  "clipboard"
)

shard=""
list_only=0

while [ $# -gt 0 ]; do
  case "$1" in
    --shard)
      if [ $# -lt 2 ]; then
        echo "error: --shard requires 1, 2, or 3" >&2
        exit 2
      fi
      shard="$2"
      shift 2
      ;;
    --list)
      list_only=1
      shift
      ;;
    -h|--help)
      echo "usage: check_features.sh [--shard 1|2|3] [--list]"
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

case "$shard" in
  "")
    selected=("${SHARD_1[@]}" "${SHARD_2[@]}" "${SHARD_3[@]}")
    ;;
  1) selected=("${SHARD_1[@]}") ;;
  2) selected=("${SHARD_2[@]}") ;;
  3) selected=("${SHARD_3[@]}") ;;
  *)
    echo "error: invalid shard '$shard' (expected 1, 2, or 3)" >&2
    exit 2
    ;;
esac

if [ "$list_only" -eq 1 ]; then
  for features in "${selected[@]}"; do
    printf '%s\n' "$features"
  done
  exit 0
fi

cargo_bin="${CARGO:-cargo}"
failed=()

for features in "${selected[@]}"; do
  label="${features:-none}"
  echo "== --no-default-features --features '$features' ($label)"
  # abi3-py310 supplies the ABI for the `python` entry; no interpreter needed.
  if ! PYO3_NO_PYTHON=1 "$cargo_bin" check --locked -p dbcrust --no-default-features --features "$features"; then
    echo "::error::feature check failed for '$label'"
    failed+=("$label")
  fi
done

if [ "${#failed[@]}" -gt 0 ]; then
  echo "Feature checks failed (${#failed[@]}/${#selected[@]}): ${failed[*]}" >&2
  exit 1
fi

echo "All ${#selected[@]} feature checks passed."
