#!/usr/bin/env python3
"""Generate the VA speed workload's contracts (spec/va-driver T-103, REQ-102).

100,000 VA_GROWTH single-premium contracts, new business on the projection
date, issue ages 45-75 and considerations of $25K-$500K, M/F, NS. Seeded, so
the file is reproducible; it is committed beside contracts_100k.csv, and this
script is how it was made.

Usage: python3 scripts/gen_va_contracts.py > data/contracts/va_contracts_100k.csv
"""
import random

rng = random.Random(20261109)
print("policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date")
for i in range(1, 100_001):
    age = rng.randint(45, 75)
    premium = round(rng.uniform(25_000, 500_000), -2)
    gender = "M" if rng.random() < 0.5 else "F"
    print(f"{i},VA_GROWTH,{age},{gender},NS,0,{premium:.0f},Annual,2026-01-01")
