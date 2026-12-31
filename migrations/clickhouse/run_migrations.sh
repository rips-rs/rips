#!/bin/bash
# ClickHouse Migration Runner (idempotent, with schema_migrations tracking)
#
# Usage:
#   ./run_migrations.sh            # Apply any unapplied NN_*.sql migrations in order
#   ./run_migrations.sh --baseline # Record all existing NN_*.sql files as applied without running them
#
# Manual operator scripts (e.g. 30_projection_transactions_by_run.sh,
# 38_backfill_goes_sert_scenarios.sh) are intentionally excluded from this
# runner and must be invoked explicitly when needed.
#
# Connection settings should live in ~/.clickhouse-client/config.xml (or
# config.yaml) per AGENTS.md §6 so credentials are never passed as CLI flags.
# Falls back to CLICKHOUSE_URL / CLICKHOUSE_USERNAME / CLICKHOUSE_DATABASE from
# ../../.env for host/port/user/database when no client config file is present.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
NC='\033[0m'

BASELINE_ONLY=false
if [ "${1:-}" = "--baseline" ]; then
    BASELINE_ONLY=true
elif [ -n "${1:-}" ]; then
    echo -e "${RED}Unknown argument: $1${NC}"
    echo "Usage: $0 [--baseline]"
    exit 1
fi

# Load non-secret defaults from ../../.env when present
if [ -f "../../.env" ]; then
    while IFS='=' read -r key val; do
        case "$key" in
            CLICKHOUSE_URL|CLICKHOUSE_NATIVE_PORT|CLICKHOUSE_USERNAME|CLICKHOUSE_DATABASE)
                export "$key=${val%\"}"
                export "$key=${!key#\"}"
                ;;
        esac
    done < <(grep -E '^CLICKHOUSE_(URL|NATIVE_PORT|USERNAME|DATABASE)=' ../../.env || true)
fi

CLICKHOUSE_DATABASE=${CLICKHOUSE_DATABASE:-"projections"}
if [[ ! "$CLICKHOUSE_DATABASE" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]]; then
    echo -e "${RED}Invalid CLICKHOUSE_DATABASE: ${CLICKHOUSE_DATABASE}${NC}" >&2
    exit 1
fi

# Locate the ClickHouse native client binary
if command -v clickhouse-client &> /dev/null; then
    CH_CLIENT=(clickhouse-client)
elif command -v clickhouse &> /dev/null; then
    CH_CLIENT=(clickhouse client)
else
    echo -e "${RED}Error: ClickHouse client binary not found.${NC}"
    echo "Install via Homebrew (brew install clickhouse) or https://clickhouse.com/docs/install"
    exit 1
fi

# Prefer ~/.clickhouse-client/config.{xml,yaml} so credentials stay out of argv.
CH_ARGS=(--database "$CLICKHOUSE_DATABASE")
if [ ! -f "$HOME/.clickhouse-client/config.xml" ] && [ ! -f "$HOME/.clickhouse-client/config.yaml" ]; then
    CLICKHOUSE_URL=${CLICKHOUSE_URL:-"http://localhost:8123"}
    CLICKHOUSE_USERNAME=${CLICKHOUSE_USERNAME:-"default"}
    url_no_scheme="${CLICKHOUSE_URL#http://}"
    url_no_scheme="${url_no_scheme#https://}"
    CH_HOST="${url_no_scheme%%:*}"
    CH_PORT="${CLICKHOUSE_NATIVE_PORT:-9000}"
    CH_ARGS+=(--host "$CH_HOST" --port "$CH_PORT" --user "$CLICKHOUSE_USERNAME")
fi

echo -e "${YELLOW}ClickHouse Migration Runner${NC}"
echo "================================"
echo "Database: $CLICKHOUSE_DATABASE"
echo "Mode:     $([ "$BASELINE_ONLY" = true ] && echo "baseline (record only)" || echo "apply pending")"
echo "================================"
echo ""

# Ensure applied-state tracking table exists
"${CH_CLIENT[@]}" "${CH_ARGS[@]}" --query "
CREATE TABLE IF NOT EXISTS schema_migrations (
    filename   String,
    checksum   String,
    applied_at DateTime DEFAULT now()
) ENGINE = ReplacingMergeTree(applied_at)
ORDER BY filename
"

sha256_file() {
    local file=$1
    if command -v shasum &> /dev/null; then
        shasum -a 256 "$file" | awk '{print $1}'
    elif command -v sha256sum &> /dev/null; then
        sha256sum "$file" | awk '{print $1}'
    else
        echo "unavailable"
    fi
}

is_applied() {
    local file=$1
    local count
    count=$("${CH_CLIENT[@]}" "${CH_ARGS[@]}" --query \
        "SELECT count() FROM schema_migrations FINAL WHERE filename = '${file}'" | tr -d '[:space:]')
    [ "${count:-0}" -gt 0 ]
}

stored_checksum() {
    local file=$1
    "${CH_CLIENT[@]}" "${CH_ARGS[@]}" --query \
        "SELECT checksum FROM schema_migrations FINAL WHERE filename = '${file}' LIMIT 1" | tr -d '[:space:]'
}

record_applied() {
    local file=$1
    local checksum=$2
    "${CH_CLIENT[@]}" "${CH_ARGS[@]}" --query \
        "INSERT INTO schema_migrations (filename, checksum) VALUES ('${file}', '${checksum}')"
}

applied_count=0
skipped_count=0

# Track numbered SQL migrations (NN_*.sql) in deterministic sorted order.
# Manual operator shell scripts (30_projection_transactions_by_run.sh,
# 38_backfill_goes_sert_scenarios.sh, copy_from_m2.sh) are intentionally
# excluded so dry-run defaults or same-prefix backfills never run out of order
# or get silently marked applied.
migrations=()
while IFS= read -r m; do
    [ -n "$m" ] && migrations+=("$m")
done < <(ls -1 [0-9][0-9]_*.sql 2>/dev/null | sort)

for migration in "${migrations[@]}"; do
    checksum=$(sha256_file "$migration")

    if is_applied "$migration"; then
        recorded=$(stored_checksum "$migration")
        if [ -n "$recorded" ] && [ "$recorded" != "unavailable" ] && [ "$checksum" != "unavailable" ] && [ "$recorded" != "$checksum" ]; then
            echo -e "${RED}✗ Checksum mismatch for already-applied migration: $migration${NC}"
            echo -e "${RED}  recorded: $recorded${NC}"
            echo -e "${RED}  on disk:  $checksum${NC}"
            echo -e "${RED}  Refusing to continue — never edit an already-applied migration in place.${NC}"
            exit 1
        fi
        echo -e "${GREEN}✓ Skipping (already applied, checksum verified): $migration${NC}"
        skipped_count=$((skipped_count + 1))
        continue
    fi

    if [ "$BASELINE_ONLY" = true ]; then
        echo -e "${YELLOW}• Recording baseline: $migration${NC}"
        record_applied "$migration" "$checksum"
        applied_count=$((applied_count + 1))
        continue
    fi

    echo -e "${YELLOW}Running migration: $migration${NC}"
    if "${CH_CLIENT[@]}" "${CH_ARGS[@]}" --queries-file "$migration"; then
        record_applied "$migration" "$checksum"
        echo -e "${GREEN}✓ Migration applied and recorded: $migration${NC}"
        applied_count=$((applied_count + 1))
    else
        echo -e "${RED}✗ Migration failed: $migration${NC}"
        exit 1
    fi
done

echo ""
echo -e "${GREEN}Done: ${applied_count} processed, ${skipped_count} skipped.${NC}"
