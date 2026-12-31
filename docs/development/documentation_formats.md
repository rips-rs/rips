# Documentation & Storage Formats (Markdown vs. HTML)

Policy for choosing between **Markdown**, **HTML**, and **structured data** across RIPS documentation, generated reports, UI artifacts, and database/disk storage.

## 1. Core Principle

Separate **authoring (source of truth)**, **data storage**, and **presentation (rendering)**:

| Layer | Default Format | Why |
| :--- | :--- | :--- |
| **Authored documentation** (repo docs, specs, ADRs, runbooks, agent guides) | **Markdown (`.md`)** | Clean line-level `git diff`, native GitHub/IDE rendering, minimal token overhead for coding agents, and easy human editing. |
| **Queryable / computable storage** (runs, traces, benchmarks, configs, formulas) | **Structured data** (`TOML`, `JSON`, `CSV`, ClickHouse, PostgreSQL) | Schema-checked, queryable, machine-verifiable, and re-renderable into any output format later. |
| **Rich interactive / visual presentation** (dashboards, interactive charts, dense comparative reports, UI mockups, print-ready deliverables) | **HTML (`.html`)** | Supports interactive filtering/sorting, SVG/Canvas plots, multi-axis layouts, responsive CSS, and offline single-file viewing (`file://`) where Markdown breaks down. |

**Rule of thumb:** Author and version knowledge in **Markdown**; store facts and metrics in **structured data**; **generate** HTML as a presentation/output layer (or store frozen HTML only when visual layout and interactivity *are* the artifact).

---

## 2. Decision Matrix

| Artifact Category | Format | Stored In | Editable Source? | Rationale |
| :--- | :--- | :--- | :--- | :--- |
| Architecture docs, ADRs, product specs, runbooks, `AGENTS.md`, `docs/planning/` | **Markdown (`.md`)** | Git (`docs/`, `spec/`) | Yes | Line-level PR diffs, native GitHub rendering, concise for humans and agents. |
| Verification / benchmark logs & baselines (`docs/performance/`, `docs/verification/`) | **Markdown (`.md`)** (+ optional `.json` raw data) | Git (`docs/`) | Yes | Append-only tables diff cleanly; generate an `.html` view only when interactive charting is needed. |
| Interactive run summaries, executive reports, visual benchmark dashboards | **Generated HTML (`.html`)** | `output/` (gitignored) or artifact store; or rendered on demand | No (generated from JSON/ClickHouse/MD) | Needs charts, sortable tables, collapsible trees, or print-to-PDF layout beyond GitHub-flavored Markdown. |
| UI prototypes & design handoffs (e.g. `docs/design/ripsui/`) | **HTML / JSX / CSS** | Git (`docs/design/`) | Yes (design artifact) | Layout, styling, and interaction *are* the specification. |
| Live web portal pages (`rips-server/internal/web/templates/`) | **Go `html/template`** | Git (`rips-server/`) | Yes (template) | Rendered dynamically from Postgres/ClickHouse/manifest JSON; never persist rendered HTML back into DB tables. |
| Audit workbooks & regulator deliverables | **Excel (`.xlsx`)** or **Frozen HTML / PDF** | `output/` or object storage | No (signed output) | Excel when live formulas must be auditable (`auditworkbook`); self-contained HTML/PDF for read-only visual review. |
| Database / ClickHouse text fields (notes, descriptions, error messages, formula descriptions) | **Plain text or Markdown** (never raw HTML) | PostgreSQL / ClickHouse | Yes | Avoids stored XSS, decouples content from UI styling, and remains legible in SQL, CLI, and JSON exports. |

---

## 3. When to Choose HTML Over Markdown

Use **HTML** only when at least one of the following holds:

1. **Interactivity is required:** Sortable or filterable tables (e.g., 100+ policy rows or multi-basis comparisons), collapsible calculation trace trees, tab-switched panels, or hover tooltips on charts.
2. **Visual precision or layout matters:** Multi-column KPI strips, side-by-side fan charts or flamegraphs, exact print/PDF pagination, or UI design handoffs.
3. **Self-contained offline sharing:** A reviewer needs to open a single `.html` file (`file://`) with rich charts/tables and zero local server, database, or external CDN dependencies.
4. **Frozen visual snapshot archival:** An immutable, visually faithful rendering of a run or verification report is needed at a specific point in time (paired with its underlying `manifest.json` / SHA-256 lineage).

Stick with **Markdown** whenever:
- The document will be reviewed in GitHub PRs or edited iteratively over time.
- Coding agents need to read, search, or update it regularly (HTML uses 2×–5× more tokens and invites brittle partial edits).
- Headings, lists, code blocks, GFM tables, Mermaid diagrams, and linked static SVGs/images (as in `docs/performance/assets/`) are sufficient.

---

## 4. Storage & Maintenance Guardrails

### Markdown sources
- Keep one canonical source of truth in `docs/` or `spec/` — never maintain duplicate hand-edited prose in both `.md` and `.html`.
- Store heavy visual assets (e.g., flamegraph `.svg`s) alongside in an `assets/` subdirectory and link them from Markdown.
- Keep append-only benchmark/verification tables concise so `git diff` stays readable.

### Generated or stored HTML
- **Prefer generated over hand-authored:** Treat `.html` reports as build or export outputs derived from structured data (`JSON`/`TOML`/ClickHouse) or Markdown.
- **Self-contained single-file convention:** Exported `.html` reports should inline their CSS, SVG, and JS (no external CDN fetches or broken relative links) so offline and air-gapped review works reliably.
- **Keep generated HTML out of git by default:** Write exported HTML reports to `output/` (gitignored) or an external artifact store. Commit `.html` to git only for UI design handoffs (`docs/design/`) or rare, intentionally frozen artifacts.
- **No raw HTML in PostgreSQL or ClickHouse:** Persist structured columns or plain text/Markdown and render via auto-escaping templates at display time.
- **XSS / escaping hygiene:** Any HTML produced from dynamic or user-supplied values (run names, notes, policy IDs, error strings) must go through auto-escaping templates (`html/template` in Go or escaped serialization in Rust), never raw string interpolation.

---

## 5. Future Extensions (Trigger-Based)

- **Self-contained HTML report export:** Add a single-file `.html` export path (reusing `rips-server`'s CSS tokens, zero external CDNs) for run summaries or benchmark JSON only when stakeholders need offline interactive views beyond `rips-server` and `.xlsx` audit workbooks.
- **In-app docs rendering in `rips-server`:** If repo runbooks/docs ever need to appear inside the web UI, render canonical `.md` files on the fly with strict HTML sanitization rather than committing parallel `.html` copies.
