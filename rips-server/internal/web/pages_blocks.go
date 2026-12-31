package web

import (
	"context"
	"log/slog"
	"net/http"
	"strconv"
	"strings"
	"time"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
)

// ── Blocks + Extracts (catalogs synthesized from inforce data) ──

// blocksData backs the /blocks master-detail page. Blocks are a
// read-only view over the distinct product_type values present in
// inforce_policies — the v1 shape while a persistent block catalog
// is deferred. Selected is the currently-focused product_type; the
// template iterates Blocks for the left rail and fills in the right
// pane with the Detail fields (non-nil only when Selected is set).
type blocksData struct {
	Blocks   []blockCardRow
	Selected string
	Query    string

	// Detail is populated only when Selected matches a real
	// product_type. Kept flat so the template doesn't dereference a
	// possibly-nil pointer on every field.
	DetailProduct    *catalog.Product
	DetailAssumption *catalog.AssumptionGroup
	DetailLoads      []jobs.InforceLoadRef
	DetailRuns       []runDetailLink
}

// runDetailLink wraps a catalog.Run with the resolved jobs.id so templates
// can link to the job detail page. Manifests carry an engine-generated
// run_id that's distinct from the worker's job UUID; the linkage lives on
// the jobs.run_id column. JobID is empty when no jobs row references this
// run_id (orphan manifest) — templates render the run name as plain text in
// that case rather than a broken /jobs/{run_id} link.
type runDetailLink struct {
	Run   catalog.Run
	JobID string
}

// resolveRunDetailLinks turns a slice of catalog.Run into a slice of
// runDetailLink, populating each entry's JobID via a single bulk query
// against jobs.run_id. Cards whose run_id has no matching jobs row keep an
// empty JobID. Query failures degrade gracefully: every entry gets an empty
// JobID and the warning is logged.
func (p *pageHandlers) resolveRunDetailLinks(ctx context.Context, runs []catalog.Run) []runDetailLink {
	out := make([]runDetailLink, len(runs))
	for i := range runs {
		out[i].Run = runs[i]
	}
	runIDs := make([]uuid.UUID, 0, len(runs))
	idx := make(map[uuid.UUID]int, len(runs))
	for i := range runs {
		rid, err := uuid.Parse(runs[i].RunID)
		if err != nil {
			continue
		}
		runIDs = append(runIDs, rid)
		idx[rid] = i
	}
	if len(runIDs) == 0 {
		return out
	}
	jobByRun, err := p.store.JobIDsByRunID(ctx, runIDs)
	if err != nil {
		slog.Warn("resolve run detail links: lookup failed; rendering without job links", "error", err)
		return out
	}
	for rid, i := range idx {
		if jid, ok := jobByRun[rid]; ok {
			out[i].JobID = jid.String()
		}
	}
	return out
}

// blockCardRow is one row in the left-rail list. Family is a coarse
// product-family bucket ("Life" / "Annuity" / other) derived purely
// from product_type so the list can group itself without any extra
// configuration.
type blockCardRow struct {
	ProductType string
	Family      string
	TotalCount  int
	LoadCount   int
}

// extractsData backs the /extracts master-detail page. Extracts map
// 1:1 to inforce_loads rows — that's the canonical "named snapshot"
// concept in our system.
type extractsData struct {
	Extracts []extractCardRow
	Selected string
	Query    string

	// Detail fields — populated when Selected matches a load id.
	DetailLoad *jobs.InforceLoad
	DetailRuns []runDetailLink
}

// extractCardRow is one row in the left-rail list. Period is the
// YYYY-Qn key derived from valuation_date so the template can group
// by calendar quarter without a second query.
type extractCardRow struct {
	LoadID        int64
	Name          string
	ValuationDate time.Time
	RecordCount   int
	Period        string // e.g. "2026 Q1"
	PeriodID      string // e.g. "2026Q1"
}

// productFamilyFromType maps a raw inforce_policies.product_type
// string into a broad family label. Keeps the grouping logic in one
// place so both pages read consistently.
func productFamilyFromType(pt string) string {
	switch strings.ToUpper(strings.TrimSpace(pt)) {
	case "UL", "GUL", "SUL", "VUL", "IUL", "TERM", "WL", "ISWL", "PAR_WL":
		return "Life"
	case "VA", "FA", "MYGA", "FIA", "RILA":
		return "Annuity"
	case "EXTERNAL":
		return "External"
	default:
		return "Other"
	}
}

// blocks renders GET /blocks?id=<product_type>.
func (p *pageHandlers) blocks(w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	summaries, err := p.store.ListBlocks(ctx)
	if err != nil {
		slog.Error("list blocks", "error", err)
		http.Error(w, "Block catalog unavailable", http.StatusServiceUnavailable)
		return
	}

	rows := make([]blockCardRow, 0, len(summaries))
	for _, b := range summaries {
		rows = append(rows, blockCardRow{
			ProductType: b.ProductType,
			Family:      productFamilyFromType(b.ProductType),
			TotalCount:  b.TotalCount,
			LoadCount:   b.LoadCount,
		})
	}

	selected := r.URL.Query().Get("id")
	data := blocksData{
		Blocks:   rows,
		Selected: selected,
		Query:    r.URL.Query().Get("q"),
	}

	if selected != "" {
		// Fill in detail. Any of these can fail silently — the
		// template shows an empty state rather than 500ing the
		// whole page. Missing catalog links are a common outcome
		// when product_type doesn't match a configured product id.
		cat := p.currentCatalog()
		if cat != nil {
			for i := range cat.Products {
				if strings.EqualFold(cat.Products[i].ID, selected) {
					data.DetailProduct = &cat.Products[i]
					if data.DetailProduct.ID != "" {
						for j := range cat.Assumptions {
							if cat.Assumptions[j].Group == data.DetailProduct.ID {
								data.DetailAssumption = &cat.Assumptions[j]
								break
							}
						}
					}
					break
				}
			}
			// Recent runs that carry a ProductHash for this product id.
			matched := make([]catalog.Run, 0)
			for i := range cat.Runs {
				if _, ok := cat.Runs[i].ProductHashes[selected]; ok {
					matched = append(matched, cat.Runs[i])
					if len(matched) >= 10 {
						break
					}
				}
			}
			data.DetailRuns = p.resolveRunDetailLinks(ctx, matched)
		}
		if loads, err := p.store.GetBlockLoads(ctx, selected); err != nil {
			slog.Warn("get block loads", "product_type", selected, "error", err)
		} else {
			data.DetailLoads = loads
		}
	}

	renderTemplate(w, p.errWriter, r, blocksTmpl, "layout", "blocks.html", data)
}

// extracts renders GET /extracts?id=<load_id>.
func (p *pageHandlers) extracts(w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	loads, err := p.store.ListInforceLoads(ctx)
	if err != nil {
		slog.Error("list inforce loads", "error", err)
		http.Error(w, "Extract catalog unavailable", http.StatusServiceUnavailable)
		return
	}

	rows := make([]extractCardRow, 0, len(loads))
	for _, l := range loads {
		pid, plabel := filingPeriodFromDate(l.ValuationDate.Format("2006-01-02"))
		rows = append(rows, extractCardRow{
			LoadID:        l.LoadID,
			Name:          l.Name,
			ValuationDate: l.ValuationDate,
			RecordCount:   l.RecordCount,
			Period:        plabel,
			PeriodID:      pid,
		})
	}

	selected := r.URL.Query().Get("id")
	data := extractsData{
		Extracts: rows,
		Selected: selected,
		Query:    r.URL.Query().Get("q"),
	}

	if selected != "" {
		if id, err := parseInt64(selected); err == nil {
			if ld, err := p.store.GetInforceLoad(ctx, id); err != nil {
				slog.Warn("get inforce load", "load_id", selected, "error", err)
			} else {
				data.DetailLoad = ld
			}
			// Match runs strictly by exact run_config contract_snapshot (load_id),
			// never by substring matching numeric load_id against run_name.
			matchedJobs, err := p.store.ListJobsByContractSnapshot(ctx, strconv.FormatInt(id, 10), 10)
			if err != nil {
				slog.Warn("list jobs by contract snapshot", "load_id", id, "error", err)
			} else {
				data.DetailRuns = buildExtractDetailRuns(matchedJobs, p.currentCatalog())
			}
		}
	}

	renderTemplate(w, p.errWriter, r, extractsTmpl, "layout", "extracts.html", data)
}

func buildExtractDetailRuns(matchedJobs []jobs.Job, cat *catalog.InspectCatalog) []runDetailLink {
	if len(matchedJobs) == 0 {
		return nil
	}
	byRunID := make(map[string]catalog.Run)
	if cat != nil {
		for i := range cat.Runs {
			byRunID[cat.Runs[i].RunID] = cat.Runs[i]
		}
	}
	out := make([]runDetailLink, 0, len(matchedJobs))
	for i := range matchedJobs {
		j := &matchedJobs[i]
		var run catalog.Run
		if j.RunID != nil {
			if cr, ok := byRunID[j.RunID.String()]; ok {
				run = cr
			} else {
				run.RunID = j.RunID.String()
			}
		}
		if run.RunName == "" {
			run.RunName = derefString(j.RunName, "")
		}
		if run.ProjectionStartDate == "" {
			run.ProjectionStartDate = j.ProjectionDate
		}
		if run.Status == "" {
			run.Status = string(j.Status)
		}
		if run.TotalPolicies == 0 && j.PoliciesTotal != nil {
			run.TotalPolicies = *j.PoliciesTotal
		}
		if run.ElapsedMs == 0 && j.ElapsedMs != nil && *j.ElapsedMs > 0 {
			run.ElapsedMs = *j.ElapsedMs
		}
		out = append(out, runDetailLink{
			Run:   run,
			JobID: j.ID.String(),
		})
	}
	return out
}

// parseInt64 parses a strict base-10 int64 identifier (rejecting trailing garbage).
func parseInt64(s string) (int64, error) {
	return strconv.ParseInt(strings.TrimSpace(s), 10, 64)
}
