#!/usr/bin/env python3
"""Generate the fixed annuity's speed workload (spec/fixed-annuity T-308, REQ-405).

100,000 MYGA_US_S single-premium contracts, new business on the projection
date, issue ages 45-75 and premiums of $25K-$500K, M/F, NS: the VA workload's
shape on the fixed annuity. Seeded, so the file is reproducible; it is
committed beside va_contracts_100k.csv, and this script is how it was made.

Usage: python3 scripts/gen_fa_contracts.py > data/contracts/fa_contracts_100k.csv
"""
import random

rng = random.Random(20261110)
print("policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date")
for i in range(1, 100_001):
    age = rng.randint(45, 75)
    premium = round(rng.uniform(25_000, 500_000), -2)
    gender = "M" if rng.random() < 0.5 else "F"
    print(f"{i},MYGA_US_S,{age},{gender},NS,0,{premium:.0f},Annual,2026-01-01")
