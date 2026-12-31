#!/usr/bin/env python3
"""Export lifelib's VA_US_S model point 8 month by month, for the RIPS test.

The account-value arithmetic is the part both engines share: the month's fund
growth, net of the fund's own expense, then the base contract charge. lifelib
holds all three inside its unit value (`unit_growth`), reads the result at the
timing it calls `BEF_FEE`, and only then cancels units for the GLWB and GMDB
rider fees — which RIPS does not model. `BEF_FEE` is therefore the point in
lifelib's month where the two are comparable, and the row below pairs each
month's opening value and returns with it.

Needs lifelib and modelx. Run it with lifelib's own interpreter:

    /path/to/lifelib/.venv/bin/python scripts/lifelib_va_us_s_export.py \
        --lifelib /path/to/lifelib --months 120 \
        --out data/reference/lifelib/va_us_s_point8_path.csv
"""
import argparse
import csv
from pathlib import Path


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--lifelib", required=True, help="the lifelib checkout")
    ap.add_argument("--point", type=int, default=8, help="model point id")
    ap.add_argument("--months", type=int, default=120)
    ap.add_argument("--out", required=True)
    a = ap.parse_args()

    import modelx as mx

    model_dir = (
        Path(a.lifelib).expanduser()
        / "lifelib/libraries/uslib/products/variable_annuity/VA_US_S"
    )
    model = mx.read_model(model_dir)
    proj = model.Projection[a.point]

    rows = []
    for t in range(1, a.months + 1):
        rows.append(
            {
                "month": t,
                "av_bom": f"{proj.av_pp(t - 1):.10f}",
                # The split at the start of the month. lifelib grows each
                # subaccount on its own return, so the value weights drift off
                # the 60/40 allocation; the RIPS chassis takes the weights as
                # an argument, so the test hands it these.
                "sa_bom_equity": f"{proj.sa_pp(t - 1, 1):.10f}",
                "sa_bom_fixed_income": f"{proj.sa_pp(t - 1, 2):.10f}",
                "return_equity": f"{proj.inv_return_mth(t, 1):.12f}",
                "return_fixed_income": f"{proj.inv_return_mth(t, 2):.12f}",
                "av_before_rider_fees": f"{proj.av_pp_at(t, 'BEF_FEE'):.10f}",
            }
        )
    model.close()

    out = Path(a.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    with out.open("w", newline="") as f:
        w = csv.DictWriter(f, fieldnames=list(rows[0]))
        w.writeheader()
        w.writerows(rows)
    print(f"{out}: model point {a.point}, months 1-{a.months}")


if __name__ == "__main__":
    main()
