#!/usr/bin/env bash
# Ephemeral DB integration test runner.
#
# Creates `rips_test` (Postgres) and `projections_test` (ClickHouse) on the
# servers pointed at by .env, runs migrations, executes the #[ignore]'d
# integration tests, then drops both databases.
#
# Uses --user/auth forms that tolerate password special characters, so
# DB_PASSWORD and CLICKHOUSE_PASSWORD may contain #, +, etc.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"

if [[ ! -f .env ]]; then
  echo "ERROR: .env not found" >&2
  exit 1
fi

set -a; . ./.env; set +a

TEST_PG_DB="rips_test"
TEST_CH_DB="projections_test"

pg_exec() {
  local db="$1"
  shift
  PGPASSWORD="$DB_PASSWORD" psql \
    "host=$DB_HOST port=$DB_PORT user=$DB_USERNAME dbname=$db sslmode=disable" "$@"
}

ch() { curl -fsS -u "${CLICKHOUSE_USERNAME}:${CLICKHOUSE_PASSWORD}" \
  "$CLICKHOUSE_URL/" "$@"; }

CH_TMPDIR=""

cleanup() {
  echo "--- Cleanup ---"
  if [[ -n "${CH_TMPDIR:-}" ]]; then
    rm -rf "$CH_TMPDIR"
  fi
  pg_exec postgres -c "DROP DATABASE IF EXISTS $TEST_PG_DB;" || true
  ch --data "DROP DATABASE IF EXISTS $TEST_CH_DB" >/dev/null || true
}
trap cleanup EXIT

echo "--- Creating test databases ---"
pg_exec postgres \
  -c "DROP DATABASE IF EXISTS $TEST_PG_DB;" \
  -c "CREATE DATABASE $TEST_PG_DB;"

ch --data "DROP DATABASE IF EXISTS $TEST_CH_DB" >/dev/null
ch --data "CREATE DATABASE $TEST_CH_DB" >/dev/null

echo "--- PostgreSQL migrations ---"
for f in migrations/*.sql; do
  echo "  apply: $(basename "$f")"
  pg_exec "$TEST_PG_DB" -v ON_ERROR_STOP=1 -f "$f" >/dev/null
done

echo "--- ClickHouse migrations ---"
# Migrations hardcode `projections`; rewrite to test DB. ClickHouse 26
# rejects multi-statement requests over HTTP, so split and send one by one.
CH_TMPDIR="$(mktemp -d)"
for f in migrations/clickhouse/*.sql; do
  echo "  apply: $(basename "$f")"
  rm -f "$CH_TMPDIR"/stmt-*.sql
  # Strip line comments first (semicolons inside comments break `;` splitting),
  # then split on `;` and substitute the hardcoded db name.
  sed -e 's|--.*$||' "$f" | \
  awk -v db="$TEST_CH_DB" -v dir="$CH_TMPDIR" '
    BEGIN { RS = ";"; ORS = ""; idx = 0 }
    {
      s = $0
      gsub(/CREATE DATABASE IF NOT EXISTS projections/, "CREATE DATABASE IF NOT EXISTS " db, s)
      gsub(/USE projections/, "", s)
      gsub(/ projections\./, " " db ".", s)
      stripped = s
      gsub(/[[:space:]]/, "", stripped)
      if (stripped != "") {
        fn = sprintf("%s/stmt-%04d.sql", dir, idx++)
        print s > fn
        close(fn)
      }
    }
  '
  for stmt in "$CH_TMPDIR"/stmt-*.sql; do
    [[ -f "$stmt" ]] || continue
    resp=$(curl -fsS -u "${CLICKHOUSE_USERNAME}:${CLICKHOUSE_PASSWORD}" \
      "$CLICKHOUSE_URL/?database=$TEST_CH_DB" --data-binary "@$stmt")
    if [[ -n "$resp" ]]; then
      echo "    ClickHouse response ($(basename "$stmt")): $resp" >&2
    fi
  done
done
rm -rf "$CH_TMPDIR"
CH_TMPDIR=""

echo "--- Running integration tests ---"
export DB_NAME="$TEST_PG_DB"
export CLICKHOUSE_DATABASE="$TEST_CH_DB"
cargo test --workspace --tests -- --ignored "$@"
