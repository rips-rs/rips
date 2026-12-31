# Migration: block reserve rows carry provenance and the movement split (2026-09-16)

## What changed

Migration `migrations/clickhouse/27_block_reserve_monthly_movements.sql` adds
four columns to `block_reserve_monthly`:

| Column | Meaning |
|---|---|
| `source` | `fired`, `carried`, `carried_flat`; `struck` (migration 28) for a basis the carry does not cover — computed this month outside it, movement columns 0; empty only on rows written before migration 27 |
| `release` | last month's per-unit reserve × the change in actual in force |
| `accrual` | the change in per-unit reserve (path or firing) × in force |
| `true_up` | fired value less the path's value for the month, × in force; firing months only |

`release + accrual + true_up` equals the change in `reserve` from the previous
month. The engine (`spec/reserve-carry-path` PR-3 and PR-4) writes every
column; rows written before the migration read as `source = ''` with zero
movement.

## Why

Until PR-3 a block-month had a reserve only when the inner loop fired for it,
and the table comment warned every reader that an absent row is not a zero.
The carry reports a reserve in every month a policy is in force, so the rows
are now dense for every basis the carry covers, and each row says whether it
was struck by a firing or carried from the last firing's path, and how it
moved.

## Applying

```bash
clickhouse-client --queries-file migrations/clickhouse/27_block_reserve_monthly_movements.sql
```

Additive; safe on a live table. The engine must not write the new columns
before the migration is applied (the `clickhouse` crate names columns on
insert, so an engine built after PR-4 fails to insert into the old table).

## Still sparse

A basis the carry does not cover — scenario fan-out (`aggregation` other
than `Single`), remote-dispatched stochastic batches — keeps its firing-only
rows with `source = ''`. For those an absent row is still not a zero.

## Follow-up: every row names its source (migration 28, 2026-09-16)

`migrations/clickhouse/28_block_reserve_monthly_struck.sql` changes no
column. A basis the carry does not cover — a reported max (`vm20_reported`)
and its `_npr` / `_dr` / `_sr` parts, a block stochastic reserve, a fixed
product's schedule, a block adjustment, a remote or fan-out dispatch, a derived
basis reading more than one parent — was written with `source = ''` and zero
movement, the same as a row from before migration 27. The engine now writes
`struck` for those, and a derived basis with one parent (the tax multiple)
takes its parent's movement scaled to its own total, with the parent's
source. The run page's reserves table gains a **Struck** column.

The per-policy table gains the same provenance without a schema change:
for each audit policy, month and basis, `policy_reserve_breakdown` carries
eight component rows — `reserve`, `release`, `accrual`, `true_up`, and the
indicator rows `source_fired`, `source_carried`, `source_carried_flat`,
`source_released` (exactly one is 1) — written every month the carry touched
the policy, fired or carried, and on the month it left the block. The audit
workbook's reserve readers see them through `ReadReserveComponents` like any
other component.

Apply with:

```
clickhouse-client --queries-file migrations/clickhouse/28_block_reserve_monthly_struck.sql
```
