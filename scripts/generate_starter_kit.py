#!/usr/bin/env python3
"""Generate the tiny clean-room synthetic starter kit rate tables under starter/data/tables/.

License: MIT OR Apache-2.0. Zero third-party actuarial datasets are read or
derived from; every rate is computed deterministically from a documented
closed-form formula.

Usage:
    python3 -B scripts/generate_starter_kit.py --write
    python3 -B scripts/generate_starter_kit.py --check
    python3 -B scripts/generate_starter_kit.py --write --min-age 35 --max-age 36
"""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
DEFAULT_OUT_DIR = REPO_ROOT / "starter/data/tables"

MORT_SET_TOML = """\
# Synthetic closed-form mortality table (MIT OR Apache-2.0 clean-room).
# Formula: q(x) = 1.0 for x >= 120, else min(0.0005 + 0.00003 * x^2 / 10, 1.0).

name = "synth_mort"
categorical = ["Gender", "Risk_Class"]

[[table]]
file = "table.csv"
Gender = ["M", "F"]
Risk_Class = ["SPF", "PF", "NS", "PSM", "SM"]
"""

COI_SET_TOML = """\
# Synthetic closed-form annual COI table per $1,000 NAAR (MIT OR Apache-2.0 clean-room).
# Formula: min(0.60 + 0.002 * x^2 / 10, 500.0).

name = "coi"
categorical = ["Gender", "Risk_Class"]

[[table]]
file = "table.csv"
Gender = ["M", "F"]
Risk_Class = ["SPF", "PF", "NS", "PSM", "SM"]
"""


def synth_mortality_rate(issue_age: int, duration: int) -> float:
    attained = issue_age + duration - 1
    if attained >= 120:
        return 1.0
    x = float(attained)
    return min(0.0005 + 0.00003 * (x * x) / 10.0, 1.0)


def synth_coi_rate(issue_age: int, policy_year: int) -> float:
    x = float(issue_age + policy_year - 1)
    return min(0.60 + 0.002 * (x * x) / 10.0, 500.0)


def synth_lapse_rate(_issue_age: int, policy_year: int) -> float:
    # Annual lapse rate per 1,000 (10% yr 1 grading down to 1% yr 10, held at 2% yr 11+).
    if policy_year <= 10:
        return float((11 - policy_year) * 10)
    return 20.0


def synth_corridor_factor(attained_age: int) -> float:
    # Illustrative monotone corridor schedule (2.50 through age 40, linear decline to 1.05 floor).
    if attained_age <= 40:
        return 2.5
    return max(2.5 - 0.04 * float(attained_age - 40), 1.05)


def build_expected_files(out_dir: Path, min_age: int, max_age: int) -> dict[Path, str]:
    files: dict[Path, str] = {}

    mort_lines = ["Issue_Age,Duration,Rate"]
    for age in range(min_age, max_age + 1):
        for duration in range(1, 122 - age):
            mort_lines.append(f"{age},{duration},{synth_mortality_rate(age, duration):.6f}")
    files[out_dir / "mortality/synth_mort/table.csv"] = "\n".join(mort_lines) + "\n"
    files[out_dir / "mortality/synth_mort/set.toml"] = MORT_SET_TOML

    coi_lines = ["Issue_Age,Policy_Year,Rate"]
    for age in range(min_age, max_age + 1):
        for year in range(1, 122 - age):
            coi_lines.append(f"{age},{year},{synth_coi_rate(age, year):.6f}")
    files[out_dir / "coi/table.csv"] = "\n".join(coi_lines) + "\n"
    files[out_dir / "coi/set.toml"] = COI_SET_TOML

    lapse_lines = ["Issue_Age,Policy_Year,Rate"]
    for age in range(min_age, max_age + 1):
        for year in range(1, 12):
            lapse_lines.append(f"{age},{year},{synth_lapse_rate(age, year):.6f}")
    files[out_dir / "lapse/lapse_starter.csv"] = "\n".join(lapse_lines) + "\n"

    expense_lines = ["Issue_Age,Policy_Year,Rate"]
    for age in range(min_age, max_age + 1):
        for year in range(1, 6):
            expense_lines.append(f"{age},{year},1.200000")
    files[out_dir / "expense/unit_load.csv"] = "\n".join(expense_lines) + "\n"

    corridor_lines = ["Attained_Age,Rate"]
    for age in range(0, 121):
        corridor_lines.append(f"{age},{synth_corridor_factor(age):.6f}")
    files[out_dir / "corridor/corridor_factors.csv"] = "\n".join(corridor_lines) + "\n"

    return files


def main() -> int:
    parser = argparse.ArgumentParser(description="Generate or verify RIPS synthetic starter-kit tables.")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--write", action="store_true", help="Write generated files to disk (default).")
    mode.add_argument("--check", action="store_true", help="Verify files on disk match generated output byte-for-byte.")
    parser.add_argument("--out-dir", type=Path, default=DEFAULT_OUT_DIR, help="Output directory for generated tables.")
    parser.add_argument("--min-age", type=int, default=35, help="Minimum issue age (default: 35).")
    parser.add_argument("--max-age", type=int, default=36, help="Maximum issue age (default: 36).")
    args = parser.parse_args()

    if args.min_age < 0 or args.max_age < args.min_age or args.max_age > 119:
        print(f"error: invalid age bounds min_age={args.min_age} max_age={args.max_age}", file=sys.stderr)
        return 2

    expected = build_expected_files(args.out_dir, args.min_age, args.max_age)

    if args.check:
        drifted: list[str] = []
        for path, content in sorted(expected.items()):
            if not path.is_file():
                drifted.append(f"missing: {path}")
                continue
            actual = path.read_text(encoding="utf-8")
            if actual != content:
                drifted.append(f"modified: {path}")
        if drifted:
            print("starter-kit tables are out of sync:", file=sys.stderr)
            for item in drifted:
                print(f"  {item}", file=sys.stderr)
            print("Run: python3 -B scripts/generate_starter_kit.py --write", file=sys.stderr)
            return 1
        print(f"OK: {len(expected)} starter-kit table files match generator output.")
        return 0

    for path, content in sorted(expected.items()):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
    print(f"Wrote {len(expected)} starter-kit table files to {args.out_dir}.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
