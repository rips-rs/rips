package web

import (
	"encoding/csv"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"os"
	"path/filepath"
	"sort"
	"strings"

	"github.com/go-chi/chi/v5"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
)

// catalogData is the template payload for the standalone /catalog page.
// Single field today — kept as a struct so future additions (filters,
// per-source breakdowns) don't churn the handler signature.
type catalogData struct {
	Catalog *catalog.InspectCatalog
}

// catalogPage renders GET /catalog. The data catalog used to live as a
// section on the dashboard; it was moved out so the dashboard stays
// focused on live cluster state and recent runs. Data still comes from
// the same `currentCatalog()` snapshot the dashboard previously read.
func (p *pageHandlers) catalogPage(w http.ResponseWriter, r *http.Request) {
	// Refresh on every visit so files added to data/ since startup
	// surface without a server restart. Inspect is cheap (~30 ms on the
	// sample dataset) and this page is low-traffic.
	p.refreshCatalog(r.Context())
	data := catalogData{Catalog: p.currentCatalog()}
	renderTemplate(w, p.errWriter, r, catalogTmpl, "layout", "catalog.html", data)
}

// ── Catalog detail pages ────────────────────────────────────────

type productDetailData struct {
	Product  *catalog.Product
	Lineages []catalog.Lineage
}

// productDetail renders GET /products/{id}.
func (p *pageHandlers) productDetail(w http.ResponseWriter, r *http.Request) {
	id := chi.URLParam(r, "id")
	cat := p.currentCatalog()
	if cat == nil {
		http.Error(w, "Data catalog not available", http.StatusServiceUnavailable)
		return
	}

	var product *catalog.Product
	for i := range cat.Products {
		if cat.Products[i].ID == id {
			product = &cat.Products[i]
			break
		}
	}
	if product == nil {
		http.Error(w, "Product not found", http.StatusNotFound)
		return
	}

	// Find lineages for this product. Post-Step-6 the assumption/lineage
	// group key is the product_id (ValuationGroup was removed).
	var lineages []catalog.Lineage
	for _, l := range cat.Lineages {
		if l.Group == product.ID {
			lineages = append(lineages, l)
		}
	}

	data := productDetailData{Product: product, Lineages: lineages}
	renderTemplate(w, p.errWriter, r, productDetailTmpl, "layout", "product_detail.html", data)
}

// assumptionDetailData backs the Recipes master-detail view. The left
// rail iterates AllGroups (optionally filtered by ?q=); the right
// pane renders the single selected group with its bases, lineages,
// and bound products — all joined from the same catalog snapshot so
// there's one consistent view of truth per page load.
type assumptionDetailData struct {
	Assumption    *catalog.AssumptionGroup
	Lineages      []catalog.Lineage
	AllGroups     []catalog.AssumptionGroup
	BoundProducts []catalog.Product // products where ID == Assumption.Group (product_id)
	Query         string            // search box pass-through
}

// assumptionDetail renders GET /assumptions/{group}.
func (p *pageHandlers) assumptionDetail(w http.ResponseWriter, r *http.Request) {
	group := chi.URLParam(r, "group")
	cat := p.currentCatalog()
	if cat == nil {
		http.Error(w, "Data catalog not available", http.StatusServiceUnavailable)
		return
	}

	var assumption *catalog.AssumptionGroup
	for i := range cat.Assumptions {
		if cat.Assumptions[i].Group == group {
			assumption = &cat.Assumptions[i]
			break
		}
	}
	if assumption == nil {
		http.Error(w, "Assumption group not found", http.StatusNotFound)
		return
	}

	var lineages []catalog.Lineage
	for _, l := range cat.Lineages {
		if l.Group == group {
			lineages = append(lineages, l)
		}
	}

	bound := make([]catalog.Product, 0)
	for i := range cat.Products {
		// Step 6: the assumption group key is the product_id (= Product.ID),
		// not the legacy valuation_group.
		if cat.Products[i].ID == group {
			bound = append(bound, cat.Products[i])
		}
	}

	// AllGroups is the left-rail list. We copy the slice (cheap — it's
	// a handful of structs) so we can sort without mutating the
	// shared catalog snapshot.
	all := make([]catalog.AssumptionGroup, len(cat.Assumptions))
	copy(all, cat.Assumptions)
	sort.SliceStable(all, func(i, j int) bool { return all[i].Group < all[j].Group })

	data := assumptionDetailData{
		Assumption:    assumption,
		Lineages:      lineages,
		AllGroups:     all,
		BoundProducts: bound,
		Query:         r.URL.Query().Get("q"),
	}
	renderTemplate(w, p.errWriter, r, assumptionDetailTmpl, "layout", "assumption_detail.html", data)
}

// bundleDetailData backs the /bundles/{id} inspection page. AllBundles is the
// left-rail navigation list (sorted); SectionStatus drives the CONSUMED /
// SCHEMA-ONLY chips and comes from the engine.
//
// This file used to carry its own `bundleConsumedSections` table restating the
// engine's answer. It drifted, in both directions: it called consumed expenses
// schema-only while the engine log called consumed earned rates schema-only,
// for the same run. The engine now publishes the answer per bundle on
// `BundleView.section_status` — from the same call that drives its warning —
// and this package renders it. Do not reintroduce a table here.
type bundleDetailData struct {
	Bundle        *catalog.BundleView
	AllBundles    []catalog.BundleView
	SectionStatus map[string]catalog.SectionStatus
	Query         string
}

// bundleDetail renders GET /bundles/{id}.
func (p *pageHandlers) bundleDetail(w http.ResponseWriter, r *http.Request) {
	id := chi.URLParam(r, "id")
	cat := p.currentCatalog()
	if cat == nil {
		http.Error(w, "Data catalog not available", http.StatusServiceUnavailable)
		return
	}

	var bundle *catalog.BundleView
	for i := range cat.Bundles {
		if cat.Bundles[i].BundleID == id {
			bundle = &cat.Bundles[i]
			break
		}
	}
	if bundle == nil {
		http.Error(w, "Bundle not found", http.StatusNotFound)
		return
	}

	// Left-rail list — copy before sorting so the shared catalog snapshot
	// stays untouched.
	all := make([]catalog.BundleView, len(cat.Bundles))
	copy(all, cat.Bundles)
	sort.SliceStable(all, func(i, j int) bool { return all[i].BundleID < all[j].BundleID })

	data := bundleDetailData{
		Bundle:        bundle,
		AllBundles:    all,
		SectionStatus: bundle.SectionStatus,
		Query:         r.URL.Query().Get("q"),
	}
	renderTemplate(w, p.errWriter, r, bundleDetailTmpl, "layout", "bundle_detail.html", data)
}

type tableDetailData struct {
	Table    *catalog.RateTable
	Lineages []catalog.Lineage
}

// tableDetail renders GET /tables/{name}.
func (p *pageHandlers) tableDetail(w http.ResponseWriter, r *http.Request) {
	name := chi.URLParam(r, "name")
	cat := p.currentCatalog()
	if cat == nil {
		http.Error(w, "Data catalog not available", http.StatusServiceUnavailable)
		return
	}

	var table *catalog.RateTable
	for i := range cat.RateTables {
		if cat.RateTables[i].Name == name {
			table = &cat.RateTables[i]
			break
		}
	}
	if table == nil {
		http.Error(w, "Rate table not found", http.StatusNotFound)
		return
	}

	// Find lineages that use this table as the base
	var lineages []catalog.Lineage
	for _, l := range cat.Lineages {
		if l.BaseTableName == name {
			lineages = append(lineages, l)
		}
	}

	data := tableDetailData{Table: table, Lineages: lineages}
	renderTemplate(w, p.errWriter, r, tableDetailTmpl, "layout", "table_detail.html", data)
}

// ── File viewer (TOML / CSV preview) ────────────────────────────

// catalogFileLimit caps the on-disk size we read into memory to render
// inline. Anything larger renders the metadata header + a download link
// only — for audit reproducibility, byte-identical retrieval matters
// more than browser display, and the SHA-256 is right there to verify.
const catalogFileLimit = 1 << 20 // 1 MiB

// catalogCSVPreviewRows is how many CSV rows we render as <table>. The
// header row + this many data rows; anything above it is summarized as
// "showing first N · M rows total".
const catalogCSVPreviewRows = 50

// fileViewerData is the payload for the catalog file viewer template.
// Exactly one of TOMLContent / CSVPreview / TooLarge is meaningful per
// render; the template branches on Kind to pick the right body.
type fileViewerData struct {
	Path        string
	Kind        string // "toml" | "csv" | "other"
	Hash        string
	HashShort   string
	SizeBytes   int64
	DownloadURL string
	TooLarge    bool

	// TOML / other text body. Pre-formatted lines so the template
	// renders line numbers without doing arithmetic.
	TextLines []fileLine

	// CSV preview body. Header row + first catalogCSVPreviewRows data
	// rows. RowCountTotal counts every data row in the file (sans header)
	// — populated even when truncated, so the footer can say "showing
	// first 50 of 7,431 rows".
	CSVHeader     []string
	CSVRows       [][]string
	RowCountTotal int
	Truncated     bool
}

type fileLine struct {
	Num  int
	Text string
}

// catalogFileView renders GET /catalog/file?path=<relative-path>. The
// path must be present in the catalog's FileHashes map; anything else
// is rejected with 404 — that allowlist is what keeps this handler
// from becoming a path-traversal vector. The path comes from a URL
// parameter, but FileHashes is built by rips-engine inspect from the
// data dir at startup, so an attacker can't trick the catalog into
// indexing arbitrary paths.
func (p *pageHandlers) catalogFileView(w http.ResponseWriter, r *http.Request) {
	rel := r.URL.Query().Get("path")
	if rel == "" {
		http.Error(w, "Missing path parameter", http.StatusBadRequest)
		return
	}
	cat := p.currentCatalog()
	if cat == nil {
		http.Error(w, "Data catalog not available", http.StatusServiceUnavailable)
		return
	}
	hash, ok := cat.FileHashes[rel]
	if !ok {
		http.Error(w, "File not in catalog", http.StatusNotFound)
		return
	}

	abs := filepath.Join(p.dataDir, rel)
	info, err := os.Stat(abs)
	if err != nil {
		slog.Warn("catalog file stat", "path", rel, "error", err)
		http.Error(w, "File not readable", http.StatusNotFound)
		return
	}

	short := hash
	if len(short) > 12 {
		short = short[:12]
	}
	data := fileViewerData{
		Path:        rel,
		Hash:        hash,
		HashShort:   short,
		SizeBytes:   info.Size(),
		DownloadURL: "/catalog/file/raw?path=" + rel,
		Kind:        kindFromExt(rel),
	}

	if info.Size() > catalogFileLimit {
		data.TooLarge = true
		renderTemplate(w, p.errWriter, r, fileViewerTmpl, "layout", "file_viewer.html", data)
		return
	}

	switch data.Kind {
	case "csv":
		if err := loadCSVPreview(abs, &data); err != nil {
			slog.Warn("csv preview", "path", rel, "error", err)
			http.Error(w, "File could not be parsed as CSV", http.StatusInternalServerError)
			return
		}
	default:
		// TOML and any other text format share the same renderer.
		// Identifying TOML specifically only matters for syntax tinting,
		// which we deliberately skip in this first slice.
		if err := loadTextLines(abs, &data); err != nil {
			slog.Warn("text load", "path", rel, "error", err)
			http.Error(w, "File could not be read", http.StatusInternalServerError)
			return
		}
	}

	renderTemplate(w, p.errWriter, r, fileViewerTmpl, "layout", "file_viewer.html", data)
}

// catalogFileRaw serves the raw bytes for download. Same allowlist
// check as catalogFileView; size cap doesn't apply because download is
// the fallback when display can't render the file inline.
func (p *pageHandlers) catalogFileRaw(w http.ResponseWriter, r *http.Request) {
	rel := r.URL.Query().Get("path")
	if rel == "" {
		http.Error(w, "Missing path parameter", http.StatusBadRequest)
		return
	}
	cat := p.currentCatalog()
	if cat == nil {
		http.Error(w, "Data catalog not available", http.StatusServiceUnavailable)
		return
	}
	if _, ok := cat.FileHashes[rel]; !ok {
		http.Error(w, "File not in catalog", http.StatusNotFound)
		return
	}
	abs := filepath.Join(p.dataDir, rel)
	f, err := os.Open(abs)
	if err != nil {
		slog.Warn("catalog file open", "path", rel, "error", err)
		http.Error(w, "File not readable", http.StatusNotFound)
		return
	}
	defer f.Close()
	w.Header().Set("Content-Type", "application/octet-stream")
	w.Header().Set("Content-Disposition", `attachment; filename="`+filepath.Base(rel)+`"`)
	if _, err := io.Copy(w, f); err != nil {
		slog.Warn("catalog file stream", "path", rel, "error", err)
	}
}

func kindFromExt(rel string) string {
	switch strings.ToLower(filepath.Ext(rel)) {
	case ".toml":
		return "toml"
	case ".csv":
		return "csv"
	default:
		return "other"
	}
}

func loadTextLines(abs string, data *fileViewerData) error {
	b, err := os.ReadFile(abs)
	if err != nil {
		return err
	}
	// Single allocation: split once, build numbered lines.
	raw := strings.Split(string(b), "\n")
	// Trim a trailing empty line that comes from a final newline so the
	// rendered count matches what an editor reports.
	if len(raw) > 0 && raw[len(raw)-1] == "" {
		raw = raw[:len(raw)-1]
	}
	out := make([]fileLine, len(raw))
	for i, line := range raw {
		out[i] = fileLine{Num: i + 1, Text: line}
	}
	data.TextLines = out
	return nil
}

func loadCSVPreview(abs string, data *fileViewerData) error {
	f, err := os.Open(abs)
	if err != nil {
		return err
	}
	defer f.Close()

	r := csv.NewReader(f)
	// Lenient: variable field counts across rows happen in real-world
	// data (some carriers' Schedule D exports have ragged trailing
	// columns). encoding/csv defaults to FieldsPerRecord=0 which
	// auto-pins the first row's count and rejects mismatches; -1
	// disables that check.
	r.FieldsPerRecord = -1
	r.ReuseRecord = false

	header, err := r.Read()
	if err == io.EOF {
		// Empty file. Render as a CSV with no header and no rows.
		data.CSVHeader = nil
		data.CSVRows = nil
		return nil
	}
	if err != nil {
		return err
	}
	data.CSVHeader = header

	for i := 0; ; i++ {
		row, err := r.Read()
		if err == io.EOF {
			break
		}
		if err != nil {
			return err
		}
		data.RowCountTotal++
		if len(data.CSVRows) < catalogCSVPreviewRows {
			data.CSVRows = append(data.CSVRows, row)
		} else {
			data.Truncated = true
		}
	}
	return nil
}

// ── Lineage and comparison pages ────────────────────────────────

type lineageDetailData struct {
	Lineage *catalog.Lineage
}

// lineageDetail renders GET /lineage/{group}/{basis}.
func (p *pageHandlers) lineageDetail(w http.ResponseWriter, r *http.Request) {
	group := chi.URLParam(r, "group")
	basis := chi.URLParam(r, "basis")
	cat := p.currentCatalog()
	if cat == nil {
		http.Error(w, "Data catalog not available", http.StatusServiceUnavailable)
		return
	}

	var lineage *catalog.Lineage
	for i := range cat.Lineages {
		if cat.Lineages[i].Group == group && cat.Lineages[i].Basis == basis {
			lineage = &cat.Lineages[i]
			break
		}
	}
	if lineage == nil {
		http.Error(w, "Lineage not found", http.StatusNotFound)
		return
	}

	data := lineageDetailData{Lineage: lineage}
	renderTemplate(w, p.errWriter, r, lineageDetailTmpl, "layout", "lineage_detail.html", data)
}

type comparisonData struct {
	Groups             []catalog.AssumptionGroup
	SelectedGroup      string
	SelectedAssumption *catalog.AssumptionGroup
}

// compare renders GET /compare.
func (p *pageHandlers) compare(w http.ResponseWriter, r *http.Request) {
	cat := p.currentCatalog()
	if cat == nil {
		http.Error(w, "Data catalog not available", http.StatusServiceUnavailable)
		return
	}

	selectedGroup := r.URL.Query().Get("group")

	var selected *catalog.AssumptionGroup
	if selectedGroup != "" {
		for i := range cat.Assumptions {
			if cat.Assumptions[i].Group == selectedGroup {
				selected = &cat.Assumptions[i]
				break
			}
		}
	}

	data := comparisonData{
		Groups:             cat.Assumptions,
		SelectedGroup:      selectedGroup,
		SelectedAssumption: selected,
	}
	renderTemplate(w, p.errWriter, r, comparisonTmpl, "layout", "comparison.html", data)
}

type basisPanelData struct {
	Basis   *catalog.Basis
	Lineage *catalog.Lineage
}

// comparePartial renders GET /compare/partial/{group}/{basis} — HTMX partial (no layout).
func (p *pageHandlers) comparePartial(w http.ResponseWriter, r *http.Request) {
	group := chi.URLParam(r, "group")
	basisName := chi.URLParam(r, "basis")
	cat := p.currentCatalog()
	if cat == nil {
		http.Error(w, "Data catalog not available", http.StatusServiceUnavailable)
		return
	}

	// Find the basis
	var basis *catalog.Basis
	for i := range cat.Assumptions {
		if cat.Assumptions[i].Group == group {
			for j := range cat.Assumptions[i].Bases {
				if cat.Assumptions[i].Bases[j].Name == basisName {
					basis = &cat.Assumptions[i].Bases[j]
					break
				}
			}
			break
		}
	}
	if basis == nil {
		http.Error(w, "Basis not found", http.StatusNotFound)
		return
	}

	// Find matching lineage
	var lineage *catalog.Lineage
	for i := range cat.Lineages {
		if cat.Lineages[i].Group == group && cat.Lineages[i].Basis == basisName {
			lineage = &cat.Lineages[i]
			break
		}
	}

	data := basisPanelData{Basis: basis, Lineage: lineage}
	renderTemplate(w, p.errWriter, r, basisPanelTmpl, "basis_panel", "basis_panel.html", data)
}

// ── Cmd-K dynamic search endpoint ───────────────────────────────

// cmdkResult mirrors the shape the client-side palette expects:
// same field names as the static ROUTES array so the client can
// concat fetch results onto the static list without reshaping.
type cmdkResult struct {
	Code  string `json:"code"`
	Label string `json:"label"`
	Href  string `json:"href"`
	Hint  string `json:"hint"`
}

// cmdkSearch handles GET /api/cmdk/search?q=…
//
// Returns a capped list of matches across jobs (by run_name + short-id
// + uuid prefix) and completed runs (by run_name from the catalog).
// Empty q returns an empty array — the palette already has the static
// ROUTES for the no-query case, so we only pay to search when the user
// is actively typing.
func (p *pageHandlers) cmdkSearch(w http.ResponseWriter, r *http.Request) {
	w.Header().Set("Content-Type", "application/json")
	q := strings.TrimSpace(r.URL.Query().Get("q"))
	if q == "" {
		w.Write([]byte("[]"))
		return
	}

	const cap = 12
	out := make([]cmdkResult, 0, cap)
	ql := strings.ToLower(q)

	// Lightweight job search: only fetches id, run_name, owner, status
	// (omitting the large run_config JSONB column).
	if p.store != nil {
		hits, err := p.store.SearchJobs(r.Context(), q, cap)
		if err != nil {
			slog.Warn("cmdk: search jobs", "error", err)
		}
		for i := range hits {
			if len(out) >= cap {
				break
			}
			h := &hits[i]
			name := derefString(h.RunName, "")
			uuidStr := h.ID.String()
			short := jobShortCode(&jobs.Job{ID: h.ID, RunName: h.RunName, Status: h.Status})
			label := name
			if label == "" {
				label = uuidStr
			}
			hint := fmt.Sprintf("%s · %s", h.Owner, h.Status)
			out = append(out, cmdkResult{Code: short, Label: label, Href: "/jobs/" + uuidStr, Hint: hint})
		}
	}

	// Runs match: catalog runs by run_name or run_id prefix. Link directly to
	// /runs/<run_id> (the audit portal trail/verify/audit entry point) rather
	// than /jobs/<run_id> which 404s because run_id != job_id.
	seen := map[string]struct{}{}
	for _, r := range out {
		seen[r.Href] = struct{}{}
	}
	if p.catalogRefreshedAt.Load() == 0 {
		p.refreshCatalog(r.Context())
	}
	if cat := p.currentCatalog(); cat != nil {
		for i := range cat.Runs {
			if len(out) >= cap {
				break
			}
			run := &cat.Runs[i]
			hay := strings.ToLower(run.RunName + " " + run.RunID)
			if !strings.Contains(hay, ql) {
				continue
			}
			href := "/runs/" + run.RunID
			if _, dup := seen[href]; dup {
				continue
			}
			seen[href] = struct{}{}
			label := run.RunName
			if label == "" {
				label = run.RunID
			}
			out = append(out, cmdkResult{Code: "RUN", Label: label, Href: href, Hint: "trail · verify · audit"})
		}
	}

	if err := json.NewEncoder(w).Encode(out); err != nil {
		slog.Error("cmdk encode", "error", err)
	}
}
