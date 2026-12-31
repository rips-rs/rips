#!/usr/bin/env bash
# Manual operator script (not auto-executed by run_migrations.sh):
# Backfill `goes_sert_scenarios` from legacy per-date SERT tables
# (e.g. `goes_sert_scenarios_20260331` -> `as_of_date = '2026-03-31'`).
# Run AFTER `38_goes_sert_scenarios.sql` has created `goes_sert_scenarios`.
# Idempotent: skips any `as_of_date` already populated in `goes_sert_scenarios`.
#
# Connection settings should live in ~/.clickhouse-client/config.{xml,yaml}
# per AGENTS.md §6 so credentials stay out of argv and HTTP headers.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# Load non-secret defaults from ../../.env when present
if [[ -f "${SCRIPT_DIR}/../../.env" ]]; then
    while IFS='=' read -r key val; do
        case "$key" in
            CLICKHOUSE_URL|CLICKHOUSE_NATIVE_PORT|CLICKHOUSE_USERNAME|CLICKHOUSE_DATABASE)
                val="${val%\"}"
                val="${val#\"}"
                export "$key=$val"
                ;;
        esac
    done < <(grep -E '^CLICKHOUSE_(URL|NATIVE_PORT|USERNAME|DATABASE)=' "${SCRIPT_DIR}/../../.env" || true)
fi

CLICKHOUSE_DATABASE="${CLICKHOUSE_DATABASE:-projections}"
if [[ ! "$CLICKHOUSE_DATABASE" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]]; then
    echo "ERROR: invalid CLICKHOUSE_DATABASE: ${CLICKHOUSE_DATABASE}" >&2
    exit 1
fi

if command -v clickhouse-client &>/dev/null; then
    CH_CLIENT=(clickhouse-client)
elif command -v clickhouse &>/dev/null; then
    CH_CLIENT=(clickhouse client)
else
    echo "ERROR: ClickHouse client binary not found." >&2
    exit 1
fi

CH_ARGS=(--database "$CLICKHOUSE_DATABASE")
if [[ ! -f "$HOME/.clickhouse-client/config.xml" ]] && [[ ! -f "$HOME/.clickhouse-client/config.yaml" ]]; then
    CLICKHOUSE_URL="${CLICKHOUSE_URL:-http://localhost:8123}"
    CLICKHOUSE_USERNAME="${CLICKHOUSE_USERNAME:-default}"
    url_no_scheme="${CLICKHOUSE_URL#http://}"
    url_no_scheme="${url_no_scheme#https://}"
    CH_HOST="${url_no_scheme%%:*}"
    CH_PORT="${CLICKHOUSE_NATIVE_PORT:-9000}"
    CH_ARGS+=(--host "$CH_HOST" --port "$CH_PORT" --user "$CLICKHOUSE_USERNAME")
fi

ch_query() {
    "${CH_CLIENT[@]}" "${CH_ARGS[@]}" --query "$1"
}

exists_legacy="$(ch_query "SELECT count() FROM system.tables WHERE database = '${CLICKHOUSE_DATABASE}' AND name = 'goes_sert_scenarios_20260331'" | tr -d '[:space:]')"
if [[ "${exists_legacy}" == "1" ]]; then
    exists_target="$(ch_query "SELECT count() FROM system.tables WHERE database = '${CLICKHOUSE_DATABASE}' AND name = 'goes_sert_scenarios'" | tr -d '[:space:]')"
    if [[ "${exists_target}" != "1" ]]; then
        echo "ERROR: target table goes_sert_scenarios does not exist in ${CLICKHOUSE_DATABASE}; apply 38_goes_sert_scenarios.sql first." >&2
        exit 1
    fi
    already="$(ch_query "SELECT count() FROM goes_sert_scenarios WHERE as_of_date = toDate('2026-03-31')" | tr -d '[:space:]')"
    if [[ "${already}" == "0" ]]; then
        echo "Backfilling as_of_date=2026-03-31 from goes_sert_scenarios_20260331..."
        ch_query "INSERT INTO goes_sert_scenarios SELECT toDate('2026-03-31') AS as_of_date, * FROM goes_sert_scenarios_20260331"
        echo "Done."
    else
        echo "as_of_date=2026-03-31 already present (${already} rows); skipping."
    fi
else
    echo "Legacy table goes_sert_scenarios_20260331 not present; nothing to backfill."
fi
