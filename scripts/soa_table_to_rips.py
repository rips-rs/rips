#!/usr/bin/env python3
"""Convert an SOA table-manager CSV (one rate per attained age) into the
engine's mortality grid (`Issue_Age,Duration,Rate`), optionally projected
with an improvement scale to a target year.

The SOA files (`/path/to/soa_csv/t<id>.csv`) carry a metadata
header and then a `Row\\Column,1` block with one `age,rate` row per attained
age. The engine's grid is by issue age and policy duration; an attained-age
table becomes `q(issue_age, d) = q_x` with `x = issue_age + d - 1`, held at
the last published age beyond it, on the shape the CSO sets already use
(durations to attained age 121, and at least fifty).

A static projection applies a scale `s_x` for `target - base` years:
`q_x(target) = q_x(base) * (1 - s_x) ** (target - base)`. A generational
table (the year varying with the calendar) cannot be expressed on this grid;
that needs an engine feature, and until then the target year is a stated
choice.

A scale set (`--scale-set`) is the other half: the scale itself as an engine
rate table, `Age,Rate` for a one-dimensional scale (G2, AA, BB) and
`Age,Year,Rate` for a published grid (MP-2014), which the engine applies
generationally at lookup rather than baking into the table.

    scripts/soa_table_to_rips.py --table t2581.csv --out m.csv
    scripts/soa_table_to_rips.py --table t2581.csv --scale t2583.csv \\
        --base-year 2012 --target-year 2026 --out m.csv
    scripts/soa_table_to_rips.py --table t2583.csv --raw --out scale_g2_m.csv
    scripts/soa_table_to_rips.py --table t3135.csv --scale-set --out mp_2014/m.csv
"""
import argparse
import csv
import sys

TERMINAL_AGE = 121
MIN_DURATIONS = 50


def read_soa(path):
    """The (age -> rate) block of an SOA CSV, plus its table name."""
    name = ""
    rates = {}
    in_block = False
    with open(path, encoding="latin-1", newline="") as f:
        for row in csv.reader(f):
            if not row:
                continue
            if row[0].startswith("Table Name:") and not name:
                name = row[1].strip() if len(row) > 1 else ""
            if row[0].startswith("Row\\Column"):
                in_block = True
                continue
            if in_block:
                try:
                    age = int(row[0])
                    rate = float(row[1])
                except (ValueError, IndexError):
                    continue
                rates[age] = rate
    if not rates:
        sys.exit(f"{path}: no age/rate block found")
    return name, rates


def read_soa_grid(path):
    """The rate block of an SOA CSV as `(name, years, {age: {year: rate}})`.

    A one-dimensional scale's block header is `Row\\Column,1` and carries one
    rate per age; a two-dimensional one names its calendar years across the
    header row. `years` is None for the first shape.
    """
    name = ""
    years = None
    grid = {}
    in_block = False
    with open(path, encoding="latin-1", newline="") as f:
        for row in csv.reader(f):
            if not row:
                continue
            if row[0].startswith("Table Name:") and not name:
                name = row[1].strip() if len(row) > 1 else ""
            if row[0].startswith("Row\\Column"):
                cols = [c for c in row[1:] if c.strip()]
                if cols != ["1"]:
                    years = [int(c) for c in cols]
                in_block = True
                continue
            if in_block:
                try:
                    age = int(row[0])
                except (ValueError, IndexError):
                    continue
                cells = row[1:]
                if years is None:
                    try:
                        grid[age] = {None: float(cells[0])}
                    except (ValueError, IndexError):
                        continue
                else:
                    grid[age] = {
                        y: float(v)
                        for y, v in zip(years, cells)
                        if v.strip() != ""
                    }
    if not grid:
        sys.exit(f"{path}: no age/rate block found")
    return name, years, grid


def write_scale_set(out, name, years, grid):
    """Emit a scale as the engine's rate table: `Age,Rate` or `Age,Year,Rate`."""
    ages = sorted(grid)
    rows = 0
    with open(out, "w", newline="") as f:
        w = csv.writer(f)
        if years is None:
            w.writerow(["Age", "Rate"])
            for age in ages:
                w.writerow([age, f"{grid[age][None]:.6f}"])
                rows += 1
        else:
            w.writerow(["Age", "Year", "Rate"])
            for age in ages:
                for year in years:
                    w.writerow([age, year, f"{grid[age].get(year, 0.0):.6f}"])
                    rows += 1
    span = "" if years is None else f", years {years[0]}-{years[-1]}"
    print(f"{out}: {name}, ages {ages[0]}-{ages[-1]}{span}, {rows} rows")


def held(rates, x):
    """The rate at attained age x, held at the last published age beyond it."""
    if x in rates:
        return rates[x]
    if x < min(rates):
        return rates[min(rates)]
    return rates[max(rates)]


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--table", required=True, help="SOA CSV of the mortality table (or the scale, with --raw)")
    ap.add_argument("--scale", help="SOA CSV of an improvement scale for a static projection")
    ap.add_argument("--base-year", type=int, help="the table's base year (e.g. 2012)")
    ap.add_argument("--target-year", type=int, help="the year to project to")
    ap.add_argument("--min-issue-age", type=int, default=0)
    ap.add_argument("--max-issue-age", type=int, default=120)
    ap.add_argument("--raw", action="store_true", help="emit `Age,Rate` as published, no grid")
    ap.add_argument(
        "--scale-set",
        action="store_true",
        help="emit the scale as an engine rate table: `Age,Rate` or `Age,Year,Rate`",
    )
    ap.add_argument("--out", required=True)
    a = ap.parse_args()

    if a.scale_set:
        name, years, grid = read_soa_grid(a.table)
        write_scale_set(a.out, name, years, grid)
        return

    name, rates = read_soa(a.table)
    if a.raw:
        with open(a.out, "w", newline="") as f:
            w = csv.writer(f)
            w.writerow(["Age", "Rate"])
            for age in sorted(rates):
                w.writerow([age, f"{rates[age]:.6f}"])
        print(f"{a.out}: {name}, ages {min(rates)}-{max(rates)}, as published")
        return

    scale = None
    years = 0
    if a.scale:
        if a.base_year is None or a.target_year is None:
            sys.exit("--scale needs --base-year and --target-year")
        _, scale = read_soa(a.scale)
        years = a.target_year - a.base_year

    def q(x):
        base = held(rates, x)
        if scale is None:
            return base
        s = held(scale, x) if x <= max(scale) else 0.0
        return min(1.0, base * (1.0 - s) ** years)

    rows = 0
    with open(a.out, "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(["Issue_Age", "Duration", "Rate"])
        for issue_age in range(a.min_issue_age, a.max_issue_age + 1):
            durations = max(TERMINAL_AGE - issue_age + 1, MIN_DURATIONS)
            for d in range(1, durations + 1):
                w.writerow([issue_age, d, f"{q(issue_age + d - 1):.10f}"])
                rows += 1
    proj = f", projected {a.base_year}->{a.target_year} on {a.scale}" if scale else ""
    print(f"{a.out}: {name}{proj}; issue ages {a.min_issue_age}-{a.max_issue_age}, {rows} rows")


if __name__ == "__main__":
    main()
