#!/bin/bash
# ALM ledger tie-out gate (tests/golden/README-alm-mappings.md).
#
# Runs the full-portfolio config and diffs the per-account ledger breakdown
# against tests/golden/alm_ledger_baseline.tsv.
#
# WHAT THIS CATCHES THAT THE OTHER GATES DO NOT. A cash-flow category silently
# changing which account it posts to. A swap between two accounts leaves the
# transaction count and the debit/credit totals identical, so `cargo test` —
# which checks unit invariants, policy counts, and balanced postings — stays
# green through it. Only the per-account rows move.
#
# It is not in CI and cannot be: it needs a full engine run writing to the
# remote ClickHouse, which a hosted runner cannot reach. Run it once per line
# of work that touches the ALM engine or the account mappings. It had gone
# unrun across roughly ten PRs of engine changes before 2026-09-11, which is why
# it is a make target now instead of a recipe in a README.
#
# The run is ADDITIVE: a new run_id, nothing existing touched.
#
# Requirements: .env with ClickHouse credentials, and network reachability.
#
# Usage: make ledger-gate    (or scripts/alm_ledger_gate.sh)

set -euo pipefail
cd "$(dirname "$0")/.."

# TWO configs, covering both implicit default and explicit `product_mappings`
# resolution (they share identical data inputs and only differ in that field):
#
#   full_portfolio_test    — omits `product_mappings`; since PR #332 (2682428c)
#                            retired FALLBACK_ALM_ACCOUNTS, the engine defaults
#                            to config/product_mappings.toml when present.
#   full_portfolio_mapped  — names config/product_mappings.toml explicitly, so
#                            accounts resolve through each product's own
#                            [products.<CODE>.accounts] section.
#
# The mapped config was added 2026-09-14 after per-product resolution shipped
# green while `full_portfolio_test` still used FALLBACK_ALM_ACCOUNTS. Keeping both
# cases verifies that implicit default discovery and explicit `product_mappings`
# produce identical per-account postings.
CASES=(
    "data/configs/full_portfolio_test.json:tests/golden/alm_ledger_baseline.tsv"
    "data/configs/full_portfolio_mapped.json:tests/golden/alm_ledger_baseline_mapped.tsv"
    # A DECLARED MULTI-PRODUCT BLOCK (issue #101 phase 3b): ul_standard and
    # iul_accumulation pooled into `retail_life`. Two cases, not one, because
    # the composition can be stated inline in the run config or in a TOML file
    # and the two must agree — a second surface that quietly disagreed with the
    # first is worse than not having it.
    "data/configs/full_portfolio_blocks.json:tests/golden/alm_ledger_baseline_blocks.tsv"
    "data/configs/full_portfolio_blocks_toml.json:tests/golden/alm_ledger_baseline_blocks.tsv"
    # FIXED PRODUCTS IN BLOCKS (issue #133, spec/fixed-products-in-blocks PR-2):
    # a term block and a whole-life block, each through its own
    # [products.<CODE>.accounts] section. These are the first postings the
    # term and whole-life accounts have ever received — 10411001/10411002 and
    # 20411001/20411002 were mapped and chart-verified for a year with no run
    # able to reach them. Suspense (00110190) must be absent from both.
    "data/configs/term_block.json:tests/golden/alm_ledger_baseline_term.tsv"
    "data/configs/whole_life_block.json:tests/golden/alm_ledger_baseline_whole_life.tsv"
    # INTEREST-SENSITIVE WHOLE LIFE (spec/iswl T-303, REQ-504): both load
    # designs, new business, an inforce fund, an elected premium offset and a
    # substandard policy. The statutory reserve on 20214000, the side fund on
    # 20214010, the GCV in force as memo on 20616530. Suspense must be absent,
    # and the COI the fund cannot pay posts to no income account.
    "data/configs/iswl_block.json:tests/golden/alm_ledger_baseline_iswl.tsv"
    # PARTICIPATING WHOLE LIFE (spec/par-wl T-303, REQ-704): new business, an
    # inforce policy on each dividend option, a split election, and one whose
    # first projected month is an anniversary. Dividends on 20518000 tagged by
    # option, the dividend liability on 20218000, the deposits on 20218010;
    # the expected expense, components and face bought on memo accounts only.
    # Suspense must be absent.
    "data/configs/par_wl_block.json:tests/golden/alm_ledger_baseline_par_wl.tsv"
    # WHOLE-LIFE POLICY LOANS (spec/policy-loans T-303, REQ-703): a loan
    # variant of each family. WL and ISWL reset to the bundle's utilization
    # (new business borrowing, a loan above and one below its target, accrued
    # interest, policy-level terms); par WL's loans accrue untouched and one
    # overloans. The loans on 20112500 open at 53,050 against 20412500 and run
    # beside the memo on 20612500; interest on 20412540. Suspense, and UL's
    # 30112500 / 30612500, must be absent.
    "data/configs/policy_loans_block.json:tests/golden/alm_ledger_baseline_policy_loans.tsv"
    # UL POLICY LOANS (spec/ul-loans T-206, REQ-604): two loan variants of
    # ul_standard, arrears and advance, at 25% utilization. New business
    # borrows from month 1, an inforce arrears loan opens with accrued
    # interest, and policy 9703 overloans in month 1 past its CSV, the excess
    # a loss on 30512500. The loans on 30112500 open at 16,800 against
    # 30412500 and run beside the memo on 30612500; interest on 30412540. No
    # loan entry may reach suspense.
    "data/configs/ul_loans_block.json:tests/golden/alm_ledger_baseline_ul_loans.tsv"
    # THE VARIABLE ANNUITY (spec/va-driver T-101, REQ-101, Q-4): it had no case
    # before its month moved onto the policy-month driver. golden_va_run is
    # two VA_GROWTH contracts over 36 months, one with the GMDB, with free
    # withdrawals; glwb_depletion_run is the GLWB contract whose account runs
    # out and the insurer pays on (180 months), so the rider fee, the
    # guaranteed withdrawals and the insurer's payment (40517000) all post.
    # The configs live in data/sample_runs, which resolve against
    # --data-dir data like the rest. Suspense must be absent.
    "data/sample_runs/golden_va_run.json:tests/golden/alm_ledger_baseline_va.tsv"
    "data/sample_runs/glwb_depletion_run.json:tests/golden/alm_ledger_baseline_glwb.tsv"
    # THE FIXED ANNUITY (spec/fixed-annuity T-307, REQ-404): MYGA_US_S over 72
    # months, so new business crosses the guarantee period's end, with two
    # new-business contracts (one on MYGA_FLOOR_DEMO, whose 40% first-year
    # charge makes the MGSV bind) and two in force from FixedAccount buckets
    # and dated withdrawals, one renewing in month 4. Every fund item on the
    # nine FA codes (40214011 … 40614011), none on the VA's; suspense absent.
    "data/sample_runs/golden_fa_run.json:tests/golden/alm_ledger_baseline_fa.tsv"
)

set -a; . ./.env; set +a

echo "== build =="
cargo build --release --bin rips-engine

run_case() {
  local CONFIG="$1" BASELINE="$2"
  local RUN_LINE RUN_ID QUERY ACTUAL
  echo "== engine run ($CONFIG) =="
  # Note: run_case is invoked inside `|| FAILED=1`, which disables `set -e`
  # inside the function body in bash; check every command's status explicitly.
  if ! RUN_LINE=$(./target/release/rips-engine run \
      --config "$CONFIG" \
      --data-dir data --output-dir output | grep '"type":"run_completed"' | tail -1); then
      echo "FATAL: rips-engine run failed for $CONFIG" >&2
      return 1
  fi
  RUN_ID=$(echo "$RUN_LINE" | sed -E 's/.*"run_id":"([^"]+)".*/\1/')
  if [[ -z "$RUN_ID" ]]; then
      echo "FATAL: no run_completed event / run_id" >&2
      return 1
  fi
  echo "   run_id: $RUN_ID"
  echo "   $(echo "$RUN_LINE" | sed -E 's/.*("total_policies":[0-9]+).*("blocks_processed":[0-9]+).*/\1 \2/')"

  QUERY="SELECT account_code, account_type, count() AS entries,
      round(sum(debit),4) AS dr, round(sum(credit),4) AS cr
    FROM projection_transactions WHERE projection_run_id='$RUN_ID'
    GROUP BY account_code, account_type ORDER BY account_code FORMAT TabSeparated"

  # Removed on every exit path below rather than by a trap: the trap would be
  # re-registered on the second case and leak the first case's file.
  ACTUAL=$(mktemp) || return 1

  echo "== per-account breakdown =="
  if command -v clickhouse-client >/dev/null 2>&1; then
      # Preferred: native protocol, credentials from ~/.clickhouse-client/config.xml
      # rather than from this process at all.
      if ! clickhouse-client --database "$CLICKHOUSE_DATABASE" --query "$QUERY" > "$ACTUAL"; then
          rm -f "$ACTUAL"
          echo "FATAL: clickhouse-client query failed for run $RUN_ID" >&2
          return 1
      fi
  else
      # Fallback: HTTP read. AGENTS.md's no-curl rule covers writes, DDL and
      # sample data, not reads. Credentials go in through `--config -` on stdin —
      # NOT `--user`, which would put them in argv where `ps` can read them.
      if ! printf 'user = "%s:%s"\n' "$CLICKHOUSE_USERNAME" "$CLICKHOUSE_PASSWORD" | \
          curl -sS --fail --config - \
              "${CLICKHOUSE_URL}/?database=${CLICKHOUSE_DATABASE}" \
              --data-binary "$QUERY" > "$ACTUAL"; then
          rm -f "$ACTUAL"
          echo "FATAL: ClickHouse HTTP query failed for run $RUN_ID" >&2
          return 1
      fi
  fi

  if [[ ! -s "$ACTUAL" ]]; then
      rm -f "$ACTUAL"
      echo "FATAL: query returned no rows for run $RUN_ID" >&2
      return 1
  fi

  echo "== diff vs $BASELINE =="
  if diff "$ACTUAL" "$BASELINE"; then
      rm -f "$ACTUAL"
      echo "   PASS ($CONFIG) — per-account breakdown identical"
      return 0
  fi
  rm -f "$ACTUAL"

  echo
  echo "FAIL ($CONFIG) — an account's postings moved." >&2
  echo "Left column = this run, right = baseline. A category posting to a different" >&2
  echo "account is the failure this gate exists for; confirm the change is" >&2
  echo "intended before re-baselining." >&2
  return 1
}

FAILED=0
for case in "${CASES[@]}"; do
    run_case "${case%%:*}" "${case##*:}" || FAILED=1
    echo
done

if [[ $FAILED -eq 0 ]]; then
    echo "LEDGER GATE PASS — fallback, per-product, a declared multi-product block (inline + TOML), a term block, a whole-life block, an ISWL block, a par WL block, a policy-loans block, a UL-loans block, two variable annuities (GMDB, GLWB to depletion) and a fixed annuity"
    echo "  record the date and run_ids in tests/golden/README-alm-mappings.md"
    exit 0
fi
exit 1
