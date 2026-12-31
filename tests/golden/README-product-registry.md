# Product-registry migration baselines

Fixtures for `spec/config-driven-product-registry`, captured at Task 0 before
any behavior change. Both must still hold after `ProductLibrary::default()` is
replaced by `ProductLibrary::from_config`.

## G1 — the registry itself

`actuarial-math/src/product/mod.rs::default_library_is_the_pinned_built_in_set`

Pins all six built-in products with their **parameters**, not just their codes.
`TERM_20` and `TERM_10` differ only in a constructor argument, so a code-only
snapshot would pass while silently swapping them. Parameters are asserted
through `product_name` and `description`, which embed them.

Verified to fail on a parameter swap: changing `TermLifeDefinition::new("TERM_20", 20)`
to `10` while leaving the code list untouched makes the test fail, showing
`("TERM_20", "10-Year Term Life", …)`.

## G5 — an end-to-end run (historical; `projection_demo` retired)

> **Historical note:** The `projection_demo` binary referenced below has been
> retired from `rips-demo`. `projection_demo_baseline.txt`,
> `projection_demo_digest.txt`, and `projection_demo_digest.sh` are retained as
> Task 0 migration evidence; live end-to-end parity is now covered by
> `cargo test --test engine_integration` and `make ledger-gate`.

```bash
cargo run -q -p rips-demo --bin projection_demo 2>&1 \
  | sh tests/golden/projection_demo_digest.sh \
  | diff - tests/golden/projection_demo_digest.txt
```

`projection_demo` is the vehicle because **no deployed binary uses the product
registry.** `rips-engine` — the only Rust projection binary `make` builds and the one
the Go server runs — never touches `ProductLibrary`. Its consumers are this demo
and tests (the legacy `rips` default binary formerly at `src/main.rs` has been
deleted). So there is no production run to diff, and the demo is the closest
real exercise of the path: `ProductLibrary::default()` →
`ProjectionEngine::with_product_library` → projection → transactions.

The demo is self-contained ("sync, no DB").

### Why a digest and not the transcript

The raw transcript is **not** reproducible. Two sections vary between runs on
identical code:

- the per-block summary follows `HashMap` iteration order;
- "Sample Transactions (first 3 of 110)" selects different transactions each
  run, so the printed amounts differ outright — sorting would not fix it.

Task 0 originally pinned a UUID-masked transcript and validated it with two
consecutive runs, which happened to agree. A three-run check did not. That
fixture was replaced rather than patched: masking more fields would have kept a
gate whose passing depended on luck.

`projection_demo_digest.sh` keeps only the arithmetic — policy counts, block
count, transaction and journal-entry totals, the per-block split — and sorts it,
so iteration order cannot matter. Verified stable across five consecutive runs.

`projection_demo_baseline.txt` is retained as the Task 0 raw capture. It is
**evidence, not a gate**: the pre-change digest was derived from it, which is
what proves Tasks 1–3 changed no numbers.

What the digest pins: 5 policies / 5 succeeded / 0 failed, 2 blocks, 110
transactions, 400 journal entries, and the per-block split (TERM 3/50/200,
WL 2/60/200).
