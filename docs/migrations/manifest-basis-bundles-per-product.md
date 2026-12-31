# RunManifest `basis_bundles` / `outer_loop_bundle`: per-product re-keying

**When:** per-product-assumptions Phase 1 (spec/per-product-assumptions, PR A).

## What changed

`RunManifest.basis_bundles` was a flat map keyed by basis name:

```json
"basis_bundles": { "statutory": { "bundle_id": "...", ... } }
```

It is now keyed product id → basis name:

```json
"basis_bundles": {
  "gul_lifetime":  { "statutory": { "bundle_id": "gul_lifetime_statutory_2025Q1", ... } },
  "ul_standard":   { "statutory": { "bundle_id": "ul_standard_statutory_2025Q1", ... } }
}
```

Rationale: the flat map could only record one product's bundles. In multi-product
runs the engine now resolves every product's own `[[valuation_bases]]` /
`assumption_set` declarations (REQ-040), so provenance is per (product, basis).
Single-product runs carry exactly one outer entry.

## Reading old manifests

`RunManifest`'s deserializer (`de_basis_bundles`,
`actuarial-math/src/common/manifest.rs`) accepts both shapes: a flat map is
normalized under the `"(anchor)"` outer key
(`LEGACY_ANCHOR_PRODUCT_KEY`) — those manifests recorded one anchor product's
bundles without saying which product it was. `rips-engine inspect` therefore
emits the nested shape for every run, old or new, and the Go portal
(`catalog.InspectRun.BasisBundles`, `run_detail.html`) renders only the nested
shape with a Product column.

## Writer compatibility

Old readers (pre-Phase-1 binaries) cannot parse new manifests' `basis_bundles`.
Manifests are per-run artifacts, not a migrated store — regenerate by re-running,
or read with a current binary.

## Phase 2: `outer_loop_bundle` single ref → per-product map

`RunManifest.outer_loop_bundle` was a single optional `ResolvedBundleRef`; it is
now keyed by product id (one entry per product, each carrying that product's
`outer_loop_source` selection provenance):

```json
"outer_loop_bundle": {
  "gul_lifetime": { "bundle_id": "gul_lifetime_best_estimate_2025Q1", ... },
  "vul_custom":   { "bundle_id": "vul_custom_best_estimate_2025Q1", ... }
}
```

The deserializer (`de_outer_loop_bundle`) accepts the old single-ref (or null)
shape, normalizing a bare ref under `"(anchor)"`. The Go portal renders the
outer loop as a per-product table.
