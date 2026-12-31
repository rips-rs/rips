#!/bin/bash
# Audit-workbook tie-out gate (spec/audit-workbook T-034 +
# spec/workbook-solve-for T-132).
#
# End-to-end, four legs (Audit, Solve, Reserve, Maturity):
#   Audit leg: (1) run the RIPS engine on the golden audit policy with
#   calculation-trace capture, (2) build the Excel workbook from the run's
#   ClickHouse output, (3) recalculate every formula with headless
#   LibreOffice and diff against the engine values.
#   Solve leg: the same on the golden SOLVE run (SolveToMaturity endowment
#   premium) — the 6-sheet workbook plus the gate's solve phase (two-pass
#   minimality through LibreOffice + the Go re-solve vs the engine, DEC-105).
#   Reserve leg (workbook-reserve-validation T-234): the golden RESERVE run
#   (ul_crvm_basic + vm20 trio firing monthly) — the reserve sheets plus the
#   gate's reserve phase (at-issue invariant + demonstration-month ties +
#   SolveSpec Beta re-solve, DEC-206) and the VM20 sheet gate (NPR/DR/SR/
#   reported ties).
#   Maturity legs (2026-09-06): the golden MATURITY run (ul_maturity_demo,
#   maturity 95 reached inside the horizon — the maturity_benefit quantity,
#   the GMF-Projection endowment column and the Reserve sheet's terminal
#   cross-check are live) and the GMF DEMO run (overfunded; the Model Reg
#   commutation's EndowPv is live).
#
# --sampled by default; pass --full for all periods. Non-zero exit on any
# gate failure.
#
# Requirements: .env with ClickHouse credentials; LibreOffice installed
# (soffice on PATH or the standard macOS app bundle).
#
# Usage: scripts/audit_workbook_gate.sh [--full]

set -euo pipefail
cd "$(dirname "$0")/.."

SAMPLED_ARGS=("-sampled")
if [[ $# -gt 1 ]]; then
    echo "Usage: scripts/audit_workbook_gate.sh [--full]" >&2
    exit 2
fi
case "${1:-}" in
    "") ;;
    --full) SAMPLED_ARGS=() ;;
    *)
        echo "ERROR: unknown argument '${1}' (expected --full or no arguments)" >&2
        echo "Usage: scripts/audit_workbook_gate.sh [--full]" >&2
        exit 2
        ;;
esac

set -a; . ./.env; set +a

echo "== build =="
cargo build --release --bin rips-engine
(cd rips-server && go build -o ../target/audit-workbook ./cmd/audit-workbook/)

run_engine() {
    local config="$1"
    local line
    line=$(./target/release/rips-engine run \
        --config "$config" \
        --data-dir data --output-dir output | grep '"type":"run_completed"' | tail -1)
    echo "$line" | sed -E 's/.*"run_id":"([^"]+)".*/\1/'
}

echo "== engine run (golden audit policy, trace capture on) =="
RUN_ID=$(run_engine data/sample_runs/golden_audit_run.json)
if [[ -z "$RUN_ID" ]]; then
    echo "FATAL: no run_completed event / run_id" >&2
    exit 1
fi
echo "run_id: $RUN_ID"

echo "== workbook build + tie-out gate =="
./target/audit-workbook -run "$RUN_ID" -gate "${SAMPLED_ARGS[@]}" \
    -out "output/audit_workbook_${RUN_ID}.xlsx"

echo "== engine run (golden SOLVE policy — endowment premium pre-solve) =="
SOLVE_RUN_ID=$(run_engine data/sample_runs/golden_solve_run.json)
if [[ -z "$SOLVE_RUN_ID" ]]; then
    echo "FATAL: no run_completed event / run_id for the solve run" >&2
    exit 1
fi
echo "solve run_id: $SOLVE_RUN_ID"

echo "== solve workbook build + tie-out gate + solve phase =="
./target/audit-workbook -run "$SOLVE_RUN_ID" -gate -solve "${SAMPLED_ARGS[@]}" \
    -run-config data/sample_runs/golden_solve_run.json \
    -out "output/solve_workbook_${SOLVE_RUN_ID}.xlsx"

echo "== engine run (golden RESERVE policy — CRVM + VM-20 bases, monthly inner loops) =="
RESERVE_RUN_ID=$(run_engine data/sample_runs/golden_reserve_run.json)
if [[ -z "$RESERVE_RUN_ID" ]]; then
    echo "FATAL: no run_completed event / run_id for the reserve run" >&2
    exit 1
fi
echo "reserve run_id: $RESERVE_RUN_ID"

echo "== reserve workbook build + tie-out gate + reserve/vm20 phases =="
./target/audit-workbook -run "$RESERVE_RUN_ID" -gate -reserve "${SAMPLED_ARGS[@]}" \
    -run-config data/sample_runs/golden_reserve_run.json \
    -out "output/reserve_workbook_${RESERVE_RUN_ID}.xlsx"

echo "== engine run (golden MATURITY policy — ul_maturity_demo, endows at month 360) =="
MATURITY_RUN_ID=$(run_engine data/sample_runs/golden_maturity_run.json)
if [[ -z "$MATURITY_RUN_ID" ]]; then
    echo "FATAL: no run_completed event / run_id for the maturity run" >&2
    exit 1
fi
echo "maturity run_id: $MATURITY_RUN_ID"

echo "== maturity workbook build + tie-out gate + reserve/vm20 phases (maturity legs) =="
./target/audit-workbook -run "$MATURITY_RUN_ID" -gate -reserve "${SAMPLED_ARGS[@]}" \
    -run-config data/sample_runs/golden_maturity_run.json \
    -out "output/maturity_workbook_${MATURITY_RUN_ID}.xlsx"

echo "== engine run (GMF DEMO policy — overfunded, guaranteed track endows above face) =="
GMF_RUN_ID=$(run_engine data/sample_runs/golden_gmf_demo_run.json)
if [[ -z "$GMF_RUN_ID" ]]; then
    echo "FATAL: no run_completed event / run_id for the GMF demo run" >&2
    exit 1
fi
echo "gmf demo run_id: $GMF_RUN_ID"

echo "== GMF demo workbook build + tie-out gate + reserve/vm20 phases =="
./target/audit-workbook -run "$GMF_RUN_ID" -gate -reserve "${SAMPLED_ARGS[@]}" \
    -run-config data/sample_runs/golden_gmf_demo_run.json \
    -out "output/gmf_demo_workbook_${GMF_RUN_ID}.xlsx"

