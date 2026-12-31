#!/usr/bin/env python3
"""Optional local converter for externally obtained VAMC datasets
(`vamc20180422/demo/InforceValuationSoS`) into RIPS-compatible CSV/SQL files.

Licensing Notice:
    This repository ships ONLY clean-room MIT synthetic VA fixtures generated
    by `scripts/generate_clean_va_fixtures.py` (`data/inforce/va_benchmark_*`,
    `data/scenarios/va-rw-sample/`, `data/scenarios/va_{rn,rw}_benchmark.toml`).
    Zero third-party VAMC data files are committed to this repository.

    Users who separately obtain Gan & Valdez (2017) / VAMC data under its
    upstream terms (CC BY-NC-ND 4.0 / GPL-2) may run this script locally to
    convert their own copy into an out-of-tree directory (`--out-dir`, default
    `/tmp/vamc-rips-local`). Do not commit converted third-party outputs into
    this MIT-licensed repository.

Usage:
    python3 scripts/vamc_to_rips.py \
        --vamc-dir /path/to/vamc20180422/demo/InforceValuationSoS \
        --out-dir /tmp/vamc-rips-local \
        --sql-out /tmp/vamc_load_38k.sql
"""

import argparse
import csv
import datetime
import math
import os
from collections import defaultdict
from decimal import Decimal, ROUND_HALF_UP

EXCEL_EPOCH = datetime.date(1899, 12, 30)

# Map VAMC 5 index numbers (from RW/indexMap.csv) to RIPS AssetClass names:
#   1 LargeCapEquity -> Equity
#   2 SmallCapEquity -> Equity
#   3 IntlEquity     -> InternationalEquity
#   4 FixedIncome    -> FixedIncome
#   5 Money          -> MoneyMarket
INDEX_TO_ASSET_CLASS = {
    1: "Equity",
    2: "Equity",
    3: "InternationalEquity",
    4: "FixedIncome",
    5: "MoneyMarket",
}

ASSET_CLASS_ORDER = ["Equity", "InternationalEquity", "FixedIncome", "MoneyMarket"]


def excel_to_date(serial_str: str) -> datetime.date:
    return EXCEL_EPOCH + datetime.timedelta(days=int(round(float(serial_str))))


def load_fund_map(path: str) -> dict[int, dict[str, float]]:
    """Return {fund_num (1..10): {asset_class: weight}}."""
    fund_weights: dict[int, dict[str, float]] = {}
    with open(path, newline="") as f:
        reader = csv.reader(f)
        header = next(reader)
        index_nums = [int(x) for x in header[1:]]
        for row in reader:
            if not row:
                continue
            fund_num = int(row[0])
            weights: dict[str, float] = defaultdict(float)
            for idx_num, w_str in zip(index_nums, row[1:]):
                w = float(w_str)
                if w > 0.0:
                    weights[INDEX_TO_ASSET_CLASS[idx_num]] += w
            fund_weights[fund_num] = dict(weights)
    return fund_weights


def decompose_funds(row: dict[str, str], fund_map: dict[int, dict[str, float]]) -> tuple[Decimal, list[tuple[str, Decimal]]]:
    """Decompose FundValue1..10 via FundMap weights into exact cent-reconciled
    RIPS AssetClass balances summing to `contract_value`."""
    raw_by_class: dict[str, float] = defaultdict(float)
    raw_total = 0.0
    for i in range(1, 11):
        val = float(row[f"FundValue{i}"])
        if val <= 0.0:
            continue
        fnum = int(row[f"FundNum{i}"])
        raw_total += val
        for ac, w in fund_map[fnum].items():
            raw_by_class[ac] += val * w

    contract_cents = Decimal(str(raw_total)).quantize(Decimal("0.01"), rounding=ROUND_HALF_UP)
    buckets: list[tuple[str, Decimal]] = []
    for ac in ASSET_CLASS_ORDER:
        v = raw_by_class.get(ac, 0.0)
        if v > 0.0:
            c = Decimal(str(v)).quantize(Decimal("0.01"), rounding=ROUND_HALF_UP)
            if c > Decimal("0.00"):
                buckets.append((ac, c))

    # Reconcile rounding residual (at most 1-2 cents) onto the largest bucket.
    if buckets:
        bucket_sum = sum(c for _, c in buckets)
        diff = contract_cents - bucket_sum
        if diff != Decimal("0.00"):
            max_idx = max(range(len(buckets)), key=lambda idx: buckets[idx][1])
            ac, c = buckets[max_idx]
            buckets[max_idx] = (ac, c + diff)

    return contract_cents, buckets


def rider_bases(
    product_type: str, gb_amt: Decimal, gmwb_bal: Decimal
) -> tuple[Decimal, Decimal, Decimal, Decimal, Decimal, Decimal]:
    """Map VAMC `gbAmt` and `gmwbBalance` to Postgres
    `(gmdb_base, gmwb_base, gmab_base, gmmb_base, gmib_base, gmwb_balance)`.
    """
    pt = product_type.upper()
    zero = Decimal("0.00")
    gmdb = zero
    gmwb = zero
    gmab = zero
    gmmb = zero
    gmib = zero
    wb_bal = zero

    if pt.startswith("DB"):
        gmdb = gb_amt
        if pt == "DBWB":
            gmwb = gb_amt
            wb_bal = gmwb_bal
        elif pt == "DBAB":
            gmab = gb_amt
        elif pt == "DBMB":
            gmmb = gb_amt
        elif pt == "DBIB":
            gmib = gb_amt
    elif pt.startswith("WB"):
        gmwb = gb_amt
        wb_bal = gmwb_bal
    elif pt.startswith("AB"):
        gmab = gb_amt
    elif pt.startswith("MB"):
        gmmb = gb_amt
    elif pt.startswith("IB"):
        gmib = gb_amt
    return gmdb, gmwb, gmab, gmmb, gmib, wb_bal


def write_lapse_zero(out_path: str) -> None:
    os.makedirs(os.path.dirname(out_path), exist_ok=True)
    with open(out_path, "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(["Issue_Age", "Policy_Year", "Rate"])
        for age in range(18, 81):
            for yr in range(1, 31):
                w.writerow([age, yr, 0])
    print(f"Wrote {out_path}")


def convert_rw_to_airg(vamc_dir: str, out_dir: str, max_scenarios: int = 20, months: int = 360) -> None:
    """Convert VAMC RW/ monthly return factors + RN/base/ForwardCurve.csv into
    RIPS AIRG-compatible CSV directory (cumulative total-return index + UST curves)."""
    os.makedirs(out_dir, exist_ok=True)

    # Read 360 monthly forward rates (annualized continuous -> simple annualized)
    fwd_path = os.path.join(vamc_dir, "RN", "base", "ForwardCurve.csv")
    fwds: list[float] = []
    with open(fwd_path) as f:
        lines = [ln.strip() for ln in f if ln.strip()]
        for ln in lines[2:]:
            fwds.append(float(ln))
    while len(fwds) < months:
        fwds.append(fwds[-1])

    # Load Money (index 5) and LargeCapEquity (index 1) from RW/
    def load_rw_factors(filename: str) -> list[list[float]]:
        rows: list[list[float]] = []
        with open(os.path.join(vamc_dir, "RW", filename)) as f:
            for i, row in enumerate(csv.reader(f)):
                if i >= max_scenarios:
                    break
                # Column 0 is t=0 factor (=1); columns 1..=months are monthly gross factors.
                vals = [float(x) for x in row[1 : months + 1]]
                rows.append(vals)
        return rows

    eq_factors = load_rw_factors("LargeCapEquity.csv")
    money_factors = load_rw_factors("Money.csv")

    header = ["Scenario"] + [f"Period{m}" for m in range(1, months + 1)]

    # Equity cumulative total-return index (US.csv & AGGR.csv, starting from 1.0)
    for eq_name in ("US.csv", "AGGR.csv"):
        with open(os.path.join(out_dir, eq_name), "w", newline="") as f:
            w = csv.writer(f)
            w.writerow(header)
            for s_idx, facs in enumerate(eq_factors, start=1):
                cum = 1.0
                out_row = [s_idx]
                for r in facs:
                    cum *= r
                    out_row.append(f"{cum:.6f}")
                w.writerow(out_row)

    # Treasury tenors derived from Money monthly factor + ForwardCurve term spread
    tenors = [
        ("UST_3m.csv", 0.0000),
        ("UST_1y.csv", 0.0020),
        ("UST_2y.csv", 0.0045),
        ("UST_5y.csv", 0.0110),
        ("UST_10y.csv", 0.0185),
        ("UST_30y.csv", 0.0265),
    ]
    base_short = fwds[0]
    for fname, spread in tenors:
        with open(os.path.join(out_dir, fname), "w", newline="") as f:
            w = csv.writer(f)
            w.writerow(header)
            for s_idx, m_facs in enumerate(money_factors, start=1):
                out_row = [s_idx]
                for m_idx, fac in enumerate(m_facs):
                    # Convert monthly accumulation factor to annualized short rate
                    short_r = max(0.0005, (fac ** 12) - 1.0)
                    fwd_shift = fwds[m_idx] - base_short
                    y = max(0.0005, short_r + spread + 0.25 * fwd_shift)
                    out_row.append(f"{y:.5f}")
                w.writerow(out_row)

    print(f"Wrote {out_dir} ({len(eq_factors)} scenarios x {months} months)")


def process_inforce(
    vamc_dir: str,
    sample_policies_out: str,
    sample_buckets_out: str,
    sql_out: str | None,
    backfill_sql_out: str | None,
    load_name: str,
    write_samples: bool = True,
) -> None:
    fund_map = load_fund_map(os.path.join(vamc_dir, "FundMap.csv"))
    inforce_path = os.path.join(vamc_dir, "inforce38k.csv")

    # Stratified offline CI sample: 180 VAMC_DBRP + 160 VAMC_WBRP + 160 VAMC_DBWB = 500 contracts
    sample_targets = {"DBRP": 180, "WBRP": 160, "DBWB": 160}
    sample_counts: dict[str, int] = defaultdict(int)
    sample_pol_rows: list[list[object]] = []
    sample_bucket_rows: list[list[object]] = []

    sql_pol_lines: list[str] = []
    sql_va_lines: list[str] = []
    sql_backfill_lines: list[str] = []
    sql_bucket_lines: list[str] = []

    val_date_seen: datetime.date | None = None
    total_rows = 0
    total_buckets = 0
    by_product: dict[str, int] = defaultdict(int)

    with open(inforce_path, newline="") as f:
        for row in csv.DictReader(f):
            total_rows += 1
            rec_id = int(row["recordID"])
            pt = row["productType"].strip()
            prod_id = f"VAMC_{pt}"
            by_product[prod_id] += 1

            gender = row["gender"].strip().upper()
            iss_date = excel_to_date(row["issueDate"])
            mat_date = excel_to_date(row["matDate"])
            dob = excel_to_date(row["birthDate"])
            cur_date = excel_to_date(row["currentDate"])
            val_date_seen = cur_date
            issue_age = max(18, min(80, int(round((iss_date - dob).days / 365.25))))

            contract_val, buckets = decompose_funds(row, fund_map)
            total_buckets += len(buckets)

            gb_amt = Decimal(row["gbAmt"]).quantize(Decimal("0.01"), rounding=ROUND_HALF_UP)
            gmwb_bal = Decimal(row["gmwbBalance"]).quantize(Decimal("0.01"), rounding=ROUND_HALF_UP)
            wb_rate = Decimal(row["wbWithdrawalRate"]).quantize(Decimal("0.000001"), rounding=ROUND_HALF_UP)
            ru_rate = Decimal(row["rollUpRate"]).quantize(Decimal("0.000001"), rounding=ROUND_HALF_UP)
            cum_wd = Decimal(row["withdrawal"]).quantize(Decimal("0.01"), rounding=ROUND_HALF_UP)
            gmdb_base, gmwb_base, gmab_base, gmmb_base, gmib_base, gmwb_balance = rider_bases(
                pt, gb_amt, gmwb_bal
            )
            wb_rate_sql = f"{wb_rate:.6f}::numeric(10,6)" if wb_rate > 0 else "NULL::numeric(10,6)"
            ru_rate_sql = f"{ru_rate:.6f}::numeric(10,6)" if ru_rate > 0 else "NULL::numeric(10,6)"

            if write_samples and pt in sample_targets and sample_counts[pt] < sample_targets[pt]:
                sample_counts[pt] += 1
                sample_pol_rows.append([
                    rec_id,
                    prod_id,
                    issue_age,
                    gender,
                    "NS",
                    0,
                    f"{contract_val:.2f}",
                    "Annual",
                    iss_date.isoformat(),
                ])
                for seq, (ac, bal) in enumerate(buckets, start=1):
                    sample_bucket_rows.append([
                        rec_id,
                        seq,
                        "SeparateAccount",
                        f"{bal:.2f}",
                        "", "", "", "", "", "", "", "", "", "",
                        ac,
                    ])

            if sql_out is not None:
                pol_num = f"VAMC-{rec_id:06d}"
                sql_pol_lines.append(
                    f"({rec_id}::bigint,'{pol_num}','{prod_id}','VA',DATE '{cur_date.isoformat()}',"
                    f"'{gender}','NS',{issue_age},DATE '{iss_date.isoformat()}','Inforce',"
                    f"0.00,{contract_val:.2f},1,0.00)"
                )
                sql_va_lines.append(
                    f"({rec_id}::bigint,{contract_val:.2f},{gmdb_base:.2f},{gmwb_base:.2f},"
                    f"{gmab_base:.2f},DATE '{mat_date.isoformat()}',{gmmb_base:.2f},{gmib_base:.2f},"
                    f"{gmwb_balance:.2f},{wb_rate_sql},{ru_rate_sql},{cum_wd:.2f})"
                )
                for ac, bal in buckets:
                    sql_bucket_lines.append(
                        f"({rec_id}::bigint,'{ac}','SeparateAccount',{bal:.2f},NULL::numeric(10,8),NULL::date)"
                    )

            if backfill_sql_out is not None:
                sql_backfill_lines.append(
                    f"({rec_id}::bigint,{gmdb_base:.2f},{gmwb_base:.2f},{gmab_base:.2f},"
                    f"DATE '{mat_date.isoformat()}',{gmmb_base:.2f},{gmib_base:.2f},"
                    f"{gmwb_balance:.2f},{wb_rate_sql},{ru_rate_sql},{cum_wd:.2f})"
                )

    if write_samples:
        # Write 500-contract sample CSVs
        os.makedirs(os.path.dirname(sample_policies_out), exist_ok=True)
        with open(sample_policies_out, "w", newline="") as f:
            w = csv.writer(f)
            w.writerow([
                "policy_id", "product_id", "issue_age", "gender", "risk_class",
                "face_amount", "annual_premium", "premium_mode", "issue_date",
            ])
            w.writerows(sample_pol_rows)

        with open(sample_buckets_out, "w", newline="") as f:
            w = csv.writer(f)
            w.writerow([
                "policy_id", "bucket_seq", "bucket_kind", "value",
                "credited_rate_annual", "segment_id", "deposit_value",
                "deposit_month", "term_months", "cap", "par_rate", "floor",
                "index_id", "settled", "asset_class",
            ])
            w.writerows(sample_bucket_rows)

        print(
            f"Wrote sample CSVs: {len(sample_pol_rows)} policies ({dict(sample_counts)}), "
            f"{len(sample_bucket_rows)} buckets"
        )

    if sql_out is not None:
        assert val_date_seen is not None
        os.makedirs(os.path.dirname(os.path.abspath(sql_out)), exist_ok=True)
        with open(sql_out, "w") as f:
            f.write("-- Auto-generated by scripts/vamc_to_rips.py\n")
            f.write("-- Atomic load of VAMC 38,000-contract VA synthetic inforce dataset.\n\n")
            f.write("CREATE TEMP TABLE _vamc_load_id (load_id BIGINT) ON COMMIT DROP;\n")
            f.write(
                f"WITH ins AS (\n"
                f"    INSERT INTO inforce_loads (name, valuation_date, source_system, description)\n"
                f"    VALUES (\n"
                f"        '{load_name}',\n"
                f"        '{val_date_seen.isoformat()}',\n"
                f"        'vamc20180422',\n"
                f"        'Guojun Gan VAMC synthetic VA inforce (38,000 contracts across 19 rider types; Fund6-10 decomposed via FundMap.csv into pure AssetClasses)'\n"
                f"    )\n"
                f"    RETURNING load_id\n"
                f")\n"
                f"INSERT INTO _vamc_load_id SELECT load_id FROM ins;\n\n"
            )

            # Batch inserts in chunks of 2000 rows for fast, clean Postgres execution.
            chunk_size = 2000
            for start in range(0, len(sql_pol_lines), chunk_size):
                chunk = sql_pol_lines[start : start + chunk_size]
                f.write(
                    "INSERT INTO inforce_policies (\n"
                    "    load_id, policy_id, policy_number, product_id, product_type,\n"
                    "    valuation_date, gender, risk_class, issue_age, issue_date,\n"
                    "    status, face_amount, annual_premium, premium_mode, loan_balance\n"
                    ")\n"
                    "SELECT l.load_id, v.*\n"
                    "FROM _vamc_load_id l\n"
                    "CROSS JOIN (VALUES\n"
                )
                f.write(",\n".join(chunk))
                f.write(
                    "\n) AS v(policy_id, policy_number, product_id, product_type,\n"
                    "       valuation_date, gender, risk_class, issue_age, issue_date,\n"
                    "       status, face_amount, annual_premium, premium_mode, loan_balance);\n\n"
                )

            for start in range(0, len(sql_va_lines), chunk_size):
                chunk = sql_va_lines[start : start + chunk_size]
                f.write(
                    "INSERT INTO inforce_va (\n"
                    "    load_id, policy_id, contract_value, gmdb_base, gmwb_base, gmab_base,\n"
                    "    maturity_date, gmmb_base, gmib_base, gmwb_balance,\n"
                    "    gmwb_withdrawal_rate, rollup_rate, cumulative_withdrawals\n"
                    ")\n"
                    "SELECT l.load_id, v.*\n"
                    "FROM _vamc_load_id l\n"
                    "CROSS JOIN (VALUES\n"
                )
                f.write(",\n".join(chunk))
                f.write(
                    "\n) AS v(policy_id, contract_value, gmdb_base, gmwb_base, gmab_base,\n"
                    "       maturity_date, gmmb_base, gmib_base, gmwb_balance,\n"
                    "       gmwb_withdrawal_rate, rollup_rate, cumulative_withdrawals);\n\n"
                )

            for start in range(0, len(sql_bucket_lines), chunk_size):
                chunk = sql_bucket_lines[start : start + chunk_size]
                f.write(
                    "INSERT INTO inforce_fund_buckets (\n"
                    "    load_id, policy_id, bucket_id, bucket_type, balance, declared_rate, expires_on\n"
                    ")\n"
                    "SELECT l.load_id, v.*\n"
                    "FROM _vamc_load_id l\n"
                    "CROSS JOIN (VALUES\n"
                )
                f.write(",\n".join(chunk))
                f.write(
                    "\n) AS v(policy_id, bucket_id, bucket_type, balance, declared_rate, expires_on);\n\n"
                )

        print(
            f"Wrote SQL loader {sql_out}: {total_rows} policies across {len(by_product)} "
            f"products, {total_buckets} fund buckets"
        )

    if backfill_sql_out is not None:
        os.makedirs(os.path.dirname(os.path.abspath(backfill_sql_out)), exist_ok=True)
        chunk_size = 2000
        with open(backfill_sql_out, "w") as f:
            f.write("-- Auto-generated by scripts/vamc_to_rips.py\n")
            f.write(
                f"-- Atomic backfill of migration 015 inforce_va rider columns for '{load_name}'.\n\n"
            )
            f.write("CREATE TEMP TABLE _vamc_target_load (load_id BIGINT) ON COMMIT DROP;\n")
            f.write(
                f"INSERT INTO _vamc_target_load\n"
                f"SELECT load_id FROM inforce_loads WHERE name = '{load_name}' ORDER BY load_id DESC LIMIT 1;\n\n"
            )
            for start in range(0, len(sql_backfill_lines), chunk_size):
                chunk = sql_backfill_lines[start : start + chunk_size]
                f.write(
                    "UPDATE inforce_va AS t\n"
                    "SET gmdb_base = v.gmdb_base,\n"
                    "    gmwb_base = v.gmwb_base,\n"
                    "    gmab_base = v.gmab_base,\n"
                    "    maturity_date = v.maturity_date,\n"
                    "    gmmb_base = v.gmmb_base,\n"
                    "    gmib_base = v.gmib_base,\n"
                    "    gmwb_balance = v.gmwb_balance,\n"
                    "    gmwb_withdrawal_rate = v.gmwb_withdrawal_rate,\n"
                    "    rollup_rate = v.rollup_rate,\n"
                    "    cumulative_withdrawals = v.cumulative_withdrawals\n"
                    "FROM _vamc_target_load l\n"
                    "CROSS JOIN (VALUES\n"
                )
                f.write(",\n".join(chunk))
                f.write(
                    "\n) AS v(policy_id, gmdb_base, gmwb_base, gmab_base, maturity_date,\n"
                    "       gmmb_base, gmib_base, gmwb_balance, gmwb_withdrawal_rate,\n"
                    "       rollup_rate, cumulative_withdrawals)\n"
                    "WHERE t.load_id = l.load_id AND t.policy_id = v.policy_id;\n\n"
                )
        print(f"Wrote backfill SQL {backfill_sql_out}: {total_rows} rows for '{load_name}'")


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument(
        "--vamc-dir",
        required=True,
        help="Path to vamc20180422/demo/InforceValuationSoS",
    )
    ap.add_argument(
        "--out-dir",
        default="/tmp/vamc-rips-local",
        help="Out-of-tree directory for locally converted CSVs/scenarios (default: /tmp/vamc-rips-local)",
    )
    ap.add_argument(
        "--sql-out",
        default=None,
        help="Optional output path for atomic Postgres SQL loader file",
    )
    ap.add_argument(
        "--backfill-sql",
        default=None,
        help="Optional output path for atomic migration-015 inforce_va backfill SQL",
    )
    ap.add_argument(
        "--backfill-only",
        action="store_true",
        help="Only generate --backfill-sql without rewriting sample CSVs or scenarios",
    )
    ap.add_argument(
        "--load-name",
        default="VAMC 2014 Inforce (38k)",
        help="Name for the inforce_loads snapshot row",
    )
    ap.add_argument(
        "--rw-scenarios",
        type=int,
        default=20,
        help="Number of RW scenarios to convert into AIRG CSV sample (default: 20)",
    )
    args = ap.parse_args()

    if not args.backfill_only:
        os.makedirs(args.out_dir, exist_ok=True)
        write_lapse_zero(os.path.join(args.out_dir, "lapse_zero.csv"))
        convert_rw_to_airg(
            args.vamc_dir,
            os.path.join(args.out_dir, "rw-sample"),
            max_scenarios=args.rw_scenarios,
        )
    process_inforce(
        args.vamc_dir,
        os.path.join(args.out_dir, "sample_policies.csv"),
        os.path.join(args.out_dir, "sample_buckets.csv"),
        args.sql_out,
        args.backfill_sql,
        args.load_name,
        write_samples=not args.backfill_only,
    )


if __name__ == "__main__":
    main()
