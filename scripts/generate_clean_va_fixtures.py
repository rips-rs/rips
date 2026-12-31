#!/usr/bin/env python3
"""Generate clean-room MIT synthetic Variable Annuity inforce & AIRG-format
real-world scenario fixtures for RIPS CI and offline benchmarking.

Zero third-party datasets are read or derived from; all policies, separate-
account balances, and stochastic market paths are synthesized deterministically
from textbook actuarial distributions and SDEs under the repository's MIT
license.

Outputs:
  - data/inforce/va_benchmark_all19_policies.csv (190 policies, 10 per archetype)
  - data/inforce/va_benchmark_all19_buckets.csv  (cent-reconciled SA buckets)
  - data/scenarios/va-rw-sample/{US,AGGR,UST_3m,UST_1y,UST_2y,UST_5y,UST_10y,UST_30y}.csv
    (20 clean-room synthetic real-world paths x 360 months)
"""

import csv
import datetime
import math
import os
import random
from decimal import Decimal, ROUND_HALF_UP

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

ALL_19_ARCHETYPES = [
    # (product_id, rider_kind, rollup_rate, wb_rate)
    ("VAMC_DBRP", "DB", "", ""),
    ("VAMC_DBRU", "DB", "0.050000", ""),
    ("VAMC_DBSU", "DB", "", ""),
    ("VAMC_WBRP", "WB", "", "0.050000"),
    ("VAMC_WBRU", "WB", "0.050000", "0.050000"),
    ("VAMC_WBSU", "WB", "", "0.050000"),
    ("VAMC_DBWB", "DBWB", "", "0.050000"),
    ("VAMC_ABRP", "AB", "", ""),
    ("VAMC_ABRU", "AB", "0.050000", ""),
    ("VAMC_ABSU", "AB", "", ""),
    ("VAMC_DBAB", "DBAB", "", ""),
    ("VAMC_MBRP", "MB", "", ""),
    ("VAMC_MBRU", "MB", "0.050000", ""),
    ("VAMC_MBSU", "MB", "", ""),
    ("VAMC_DBMB", "DBMB", "", ""),
    ("VAMC_IBRP", "IB", "", ""),
    ("VAMC_IBRU", "IB", "0.050000", ""),
    ("VAMC_IBSU", "IB", "", ""),
    ("VAMC_DBIB", "DBIB", "", ""),
]

ASSET_CLASSES = ["Equity", "InternationalEquity", "FixedIncome", "MoneyMarket"]
ALLOC_PROFILES = [
    (0.60, 0.20, 0.15, 0.05),
    (0.45, 0.25, 0.20, 0.10),
    (0.35, 0.15, 0.35, 0.15),
    (0.70, 0.15, 0.10, 0.05),
    (0.25, 0.15, 0.40, 0.20),
]


def cents(val: float) -> Decimal:
    return Decimal(f"{val:.4f}").quantize(Decimal("0.01"), rounding=ROUND_HALF_UP)


def generate_inforce() -> None:
    rng = random.Random(20250101)
    pol_path = os.path.join(REPO_ROOT, "data/inforce/va_benchmark_all19_policies.csv")
    bkt_path = os.path.join(REPO_ROOT, "data/inforce/va_benchmark_all19_buckets.csv")

    pol_headers = [
        "policy_id",
        "product_id",
        "issue_age",
        "gender",
        "risk_class",
        "face_amount",
        "annual_premium",
        "premium_mode",
        "issue_date",
        "va_maturity_date",
        "va_gmdb_base",
        "va_gmwb_base",
        "va_gmwb_balance",
        "va_gmab_base",
        "va_gmmb_base",
        "va_gmib_base",
        "va_rollup_rate",
        "va_wb_rate",
    ]
    bkt_headers = [
        "policy_id",
        "bucket_seq",
        "bucket_kind",
        "value",
        "credited_rate_annual",
        "segment_id",
        "deposit_value",
        "deposit_month",
        "term_months",
        "cap",
        "par_rate",
        "floor",
        "index_id",
        "settled",
        "asset_class",
    ]

    pol_rows = []
    bkt_rows = []
    next_id = 10001

    for prod_id, kind, rollup, wb in ALL_19_ARCHETYPES:
        for j in range(10):
            pid = str(next_id)
            next_id += 1

            issue_age = 35 + ((j * 4 + len(prod_id)) % 36)
            gender = "F" if (j % 2 == 0) else "M"
            risk_class = "NS"

            issue_year = 2005 + (j % 9)
            issue_month = 1 + ((j * 3) % 12)
            term_years = 10 if j < 3 else (15 if j < 7 else 20)
            issue_date = datetime.date(issue_year, issue_month, 1)
            mat_date = datetime.date(issue_year + term_years, issue_month, 1)

            premium = cents(80_000.0 + rng.uniform(0.0, 270_000.0))
            # Synthetic AV around 0.78x .. 1.32x premium so mix includes ITM and OTM riders
            av_ratio = 0.78 + rng.uniform(0.0, 0.54)
            av_total = cents(float(premium) * av_ratio)

            # Benefit base reflects elapsed duration for roll-up/step-up variants
            elapsed_yrs = max(1, 2014 - issue_year)
            if rollup:
                base_mult = (1.05 ** min(elapsed_yrs, 10))
            elif prod_id.endswith("SU") or kind.startswith("DB") and len(kind) == 4:
                base_mult = max(1.0, av_ratio * rng.uniform(0.95, 1.15))
            else:
                base_mult = 1.0
            base_val = cents(float(premium) * base_mult)

            gmdb = f"{base_val:.2f}" if kind in ("DB", "DBWB", "DBAB", "DBMB", "DBIB") else "0.00"
            gmwb = f"{base_val:.2f}" if kind in ("WB", "DBWB") else "0.00"
            gmwb_bal = f"{cents(float(base_val) * rng.uniform(0.75, 1.0)):.2f}" if kind in ("WB", "DBWB") else "0.00"
            gmab = f"{base_val:.2f}" if kind in ("AB", "DBAB") else "0.00"
            gmmb = f"{base_val:.2f}" if kind in ("MB", "DBMB") else "0.00"
            gmib = f"{base_val:.2f}" if kind in ("IB", "DBIB") else "0.00"

            pol_rows.append([
                pid,
                prod_id,
                str(issue_age),
                gender,
                risk_class,
                "0",
                f"{premium:.2f}",
                "Annual",
                issue_date.isoformat(),
                mat_date.isoformat(),
                gmdb,
                gmwb,
                gmwb_bal,
                gmab,
                gmmb,
                gmib,
                rollup,
                wb,
            ])

            weights = ALLOC_PROFILES[(j + next_id) % len(ALLOC_PROFILES)]
            alloc_cents = [cents(float(av_total) * w) for w in weights]
            residual = av_total - sum(alloc_cents)
            alloc_cents[0] += residual
            for seq, (ac, val) in enumerate(zip(ASSET_CLASSES, alloc_cents), start=1):
                bkt_rows.append([
                    pid,
                    str(seq),
                    "SeparateAccount",
                    f"{val:.2f}",
                    "", "", "", "", "", "", "", "", "", "",
                    ac,
                ])

    with open(pol_path, "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(pol_headers)
        w.writerows(pol_rows)

    with open(bkt_path, "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(bkt_headers)
        w.writerows(bkt_rows)


def generate_rw_scenarios() -> None:
    rng = random.Random(20250101)
    out_dir = os.path.join(REPO_ROOT, "data/scenarios/va-rw-sample")
    os.makedirs(out_dir, exist_ok=True)

    num_scenarios = 20
    months = 360
    dt = 1.0 / 12.0
    sqrt_dt = math.sqrt(dt)

    # Clean-room textbook Vasicek short-rate + upward-sloping term spreads + correlated GBM equity/bond
    kappa = 0.20
    theta = 0.035
    sigma_r = 0.012
    mu_eq, sigma_eq = 0.08, 0.16
    mu_bd, sigma_bd = 0.04, 0.04
    rho_eq_bd = -0.15

    tenors = [
        ("UST_3m.csv", 0.000),
        ("UST_1y.csv", 0.002),
        ("UST_2y.csv", 0.004),
        ("UST_5y.csv", 0.008),
        ("UST_10y.csv", 0.012),
        ("UST_30y.csv", 0.016),
    ]

    us_rows = []
    aggr_rows = []
    ust_rows = {name: [] for name, _ in tenors}

    for s in range(1, num_scenarios + 1):
        r = 0.025
        eq_wealth = 1.0
        bd_wealth = 1.0
        us_row = [str(s)]
        aggr_row = [str(s)]
        s_ust = {name: [str(s)] for name, _ in tenors}

        for _ in range(months):
            z_r = rng.gauss(0.0, 1.0)
            z_eq = rng.gauss(0.0, 1.0)
            z_bd = rho_eq_bd * z_eq + math.sqrt(1.0 - rho_eq_bd ** 2) * rng.gauss(0.0, 1.0)

            r = max(0.0025, r + kappa * (theta - r) * dt + sigma_r * sqrt_dt * z_r)
            eq_wealth *= math.exp((mu_eq - 0.5 * sigma_eq ** 2) * dt + sigma_eq * sqrt_dt * z_eq)
            bd_wealth *= math.exp((mu_bd - 0.5 * sigma_bd ** 2) * dt + sigma_bd * sqrt_dt * z_bd)

            us_row.append(f"{eq_wealth:.6f}")
            aggr_row.append(f"{bd_wealth:.6f}")
            for name, spread in tenors:
                # Dampen short-rate variation slightly at longer tenors
                yld = max(0.0025, 0.70 * r + 0.30 * theta + spread)
                s_ust[name].append(f"{yld:.5f}")

        us_rows.append(us_row)
        aggr_rows.append(aggr_row)
        for name, _ in tenors:
            ust_rows[name].append(s_ust[name])

    header = ["Scenario"] + [f"Period{m}" for m in range(1, months + 1)]
    for filename, rows in [("US.csv", us_rows), ("AGGR.csv", aggr_rows)] + [
        (name, ust_rows[name]) for name, _ in tenors
    ]:
        with open(os.path.join(out_dir, filename), "w", newline="") as f:
            w = csv.writer(f)
            w.writerow(header)
            w.writerows(rows)


if __name__ == "__main__":
    generate_inforce()
    generate_rw_scenarios()
    print("Generated clean-room MIT VA inforce and scenario fixtures.")
