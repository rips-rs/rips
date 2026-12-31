#!/usr/bin/env bash
# One-off: copy all MergeTree tables in a ClickHouse database from a source
# host into a destination host using binary Native streaming.
# Materialized views and plain views are skipped during copy — MVs
# auto-populate from inserts into their source tables.
#
# Credentials stay out of argv and ClickHouse query_log: configure client
# connection files (mode 0600) matching ~/.clickhouse-client/config.xml and
# pass SOURCE_CONFIG / DEST_CONFIG, or omit DEST_CONFIG to use the default
# ~/.clickhouse-client/config.{xml,yaml}.
#
# Example:
#   SOURCE_CONFIG=~/.clickhouse-client/m2.xml \
#   DEST_CONFIG=~/.clickhouse-client/config.xml \
#   ./copy_from_m2.sh
set -euo pipefail

DATABASE="${DATABASE:-projections}"
if [[ ! "$DATABASE" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]]; then
    echo "ERROR: invalid DATABASE identifier: $DATABASE" >&2
    exit 1
fi

SOURCE_CONFIG="${SOURCE_CONFIG:-}"
DEST_CONFIG="${DEST_CONFIG:-}"

if command -v clickhouse-client &>/dev/null; then
    CH=(clickhouse-client)
elif command -v clickhouse &>/dev/null; then
    CH=(clickhouse client)
else
    echo "ERROR: clickhouse client binary not found" >&2
    exit 1
fi

build_client_args() {
    local cfg="$1"
    local host="$2"
    local port="$3"
    local user="$4"
    local -n out_arr="$5"
    out_arr=(--database "$DATABASE")
    if [[ -n "$cfg" ]]; then
        if [[ ! -f "$cfg" ]]; then
            echo "ERROR: ClickHouse client config file not found: $cfg" >&2
            exit 1
        fi
        out_arr+=(--config-file "$cfg")
    else
        [[ -n "$host" ]] && out_arr+=(--host "$host")
        [[ -n "$port" ]] && out_arr+=(--port "$port")
        [[ -n "$user" ]] && out_arr+=(--user "$user")
    fi
}

SOURCE_ARGS=()
DEST_ARGS=()
if [[ -z "$SOURCE_CONFIG" && -z "${SOURCE_HOST:-}" ]]; then
    echo "ERROR: set SOURCE_CONFIG (preferred, ~/.clickhouse-client/<src>.xml) or SOURCE_HOST" >&2
    exit 1
fi
build_client_args "$SOURCE_CONFIG" "${SOURCE_HOST:-}" "${SOURCE_PORT:-9000}" "${SOURCE_USER:-}" SOURCE_ARGS
build_client_args "$DEST_CONFIG" "${DEST_HOST:-}" "${DEST_PORT:-}" "${DEST_USER:-}" DEST_ARGS

src_query() {
    "${CH[@]}" "${SOURCE_ARGS[@]}" --query "$1"
}

dest_query() {
    "${CH[@]}" "${DEST_ARGS[@]}" --query "$1"
}

# Pre-flight: confirm both endpoints respond.
echo "Pre-flight: source connectivity..."
src_query "SELECT 1" >/dev/null
echo "  OK"
echo "Pre-flight: dest connectivity..."
dest_query "SELECT 1" >/dev/null
echo "  OK"

# Dynamically discover all MergeTree-family base tables (including
# schema_migrations and all newer tables), excluding materialized view inner
# tables (`.inner_id.*`) and plain views. Put metadata tables first.
TABLES=()
while IFS= read -r tbl; do
    [[ -z "$tbl" ]] && continue
    if [[ ! "$tbl" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]]; then
        echo "  skipping unexpected table name: $tbl" >&2
        continue
    fi
    TABLES+=("$tbl")
done < <(src_query "
    SELECT name
    FROM system.tables
    WHERE database = '${DATABASE}'
      AND engine LIKE '%MergeTree%'
      AND name NOT LIKE '.inner%'
    ORDER BY
      if(name = 'schema_migrations', 0,
      if(name = 'projection_runs_metadata', 1, 2)),
      name
")

if [[ "${#TABLES[@]}" -eq 0 ]]; then
    echo "No MergeTree tables found in source database '${DATABASE}'."
    exit 0
fi

echo "Pre-flight: discovered ${#TABLES[@]} MergeTree tables (dest row counts):"
for t in "${TABLES[@]}"; do
    n=$(dest_query "SELECT count() FROM \`${t}\`" 2>/dev/null || echo "MISSING")
    printf "  %-36s %s\n" "$t" "$n"
done
echo

read -r -p "Proceed with copy? Any non-empty dest tables will receive duplicate rows. [y/N] " ans
[[ "$ans" =~ ^[Yy]$ ]] || { echo "Aborted."; exit 0; }

for t in "${TABLES[@]}"; do
    echo
    echo "=== $t ==="
    src_rows=$(src_query "SELECT count() FROM \`${t}\`" | tr -d '[:space:]')
    echo "  source rows: $src_rows"
    if [[ "$src_rows" == "0" ]]; then
        echo "  (empty — skipping)"
        continue
    fi
    echo "  streaming FORMAT Native..."
    # max_partitions_per_insert_block=0 disables the >100-partitions-per-block
    # guardrail so multi-run tables replicate in one stream.
    "${CH[@]}" "${SOURCE_ARGS[@]}" --receive_timeout 3600 \
        --query "SELECT * FROM \`${t}\` FORMAT Native" \
    | "${CH[@]}" "${DEST_ARGS[@]}" --send_timeout 3600 --receive_timeout 3600 \
        --query "INSERT INTO \`${t}\` SETTINGS max_partitions_per_insert_block = 0 FORMAT Native"
    dst_rows=$(dest_query "SELECT count() FROM \`${t}\`" | tr -d '[:space:]')
    echo "  dest rows:   $dst_rows"
    if [[ "$src_rows" != "$dst_rows" ]]; then
        echo "  WARNING: row count mismatch (source $src_rows, dest $dst_rows)" >&2
    fi
done

echo
echo "=== MV verification (auto-populated from inserts above) ==="
while IFS= read -r mv; do
    [[ -z "$mv" ]] && continue
    [[ "$mv" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]] || continue
    n=$(dest_query "SELECT count() FROM \`${mv}\`" 2>/dev/null || echo "MISSING")
    printf "  %-36s %s\n" "$mv" "$n"
done < <(dest_query "
    SELECT name
    FROM system.tables
    WHERE database = '${DATABASE}'
      AND engine = 'MaterializedView'
    ORDER BY name
")

echo
echo "Done."
