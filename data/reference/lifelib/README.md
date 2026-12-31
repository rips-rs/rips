# lifelib reference data

Exported from [lifelib](https://lifelib.io)'s `uslib` variable-annuity model
(MIT-licensed, compatible with RIPS's MIT license) so the RIPS test suite can
compare against it without lifelib or modelx installed. Nothing here is read
by the engine; it is test data and documentation.

| File | What |
|---|---|
| `va_us_s_point8_path.csv` | `VA_US_S` model point 8, months 1–120: each month's opening account value and subaccount split, that month's gross returns per subaccount, and the account value after growth and the base contract charge (lifelib's `BEF_FEE` timing) |

`av_before_rider_fees` is the column that matters: it is lifelib's value read
**after** the month's fund growth and the base contract charge and **before**
the GLWB and roll-up GMDB rider fees, which RIPS does not model. That is the
same point in the month a RIPS step ends at, which is what makes the two
comparable.

Regenerate with lifelib's own interpreter — the export needs modelx, RIPS does
not:

```bash
/path/to/lifelib/.venv/bin/python scripts/lifelib_va_us_s_export.py \
    --lifelib /path/to/lifelib --months 120 \
    --out data/reference/lifelib/va_us_s_point8_path.csv
```

Consumed by `actuarial-math/tests/lifelib_va_us_s.rs`; the comparison and its
findings are written up in
[docs/products/lifelib_va_us_s.md](../../../docs/products/lifelib_va_us_s.md).
