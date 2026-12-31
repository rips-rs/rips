// Blocks — master-detail catalog of all in-force blocks across jobs.
// Left: filterable, grouped list by product family.
// Right: selected block detail — metrics, characteristics, assumption binding, drift timeline.

const BLOCKS = [
  // IUL
  { id: 'IUL-A',  family: 'IUL', name: 'IUL Accumulator',        policies: 88042,  face: 24_184_211_000, av: 3_412_988_000, premInf: 284_120_000, status: 'active', lastRun: '13:09:34', lastRunResult: 'ok',   drift: 'fresh',   bases: ['STAT','GAAP','US-CAP'], recipe: 'ASM-2026-Q1-v3', asOf: '2026-03-31', extract: 'EX-2026Q1-041' },
  { id: 'IUL-B',  family: 'IUL', name: 'IUL Protection',         policies: 42118,  face: 12_884_102_000, av: 1_884_220_000, premInf: 142_400_000, status: 'active', lastRun: '13:22:08', lastRunResult: 'ok',   drift: 'fresh',   bases: ['STAT','GAAP'],         recipe: 'ASM-2026-Q1-v3', asOf: '2026-03-31', extract: 'EX-2026Q1-041' },
  { id: 'IUL-C',  family: 'IUL', name: 'IUL Legacy · 2012–2017', policies: 31208,  face:  8_240_118_000, av: 1_012_440_000, premInf:  88_200_000, status: 'active', lastRun: 'yesterday', lastRunResult: 'warn', drift: 'stale-2d', bases: ['STAT','GAAP'],         recipe: 'ASM-2025-Q4-v2', asOf: '2026-01-31', extract: 'EX-2026Q1-018' },
  // VUL
  { id: 'VUL-A',  family: 'VUL', name: 'VUL Survivor',           policies: 31204,  face: 18_244_020_000, av: 2_104_700_000, premInf: 188_400_000, status: 'active', lastRun: 'running', lastRunResult: 'ok', drift: 'fresh',  bases: ['STAT','GAAP','IFRS17'], recipe: 'ASM-2026-Q1-v3', asOf: '2026-03-31', extract: 'EX-2026Q1-041' },
  { id: 'VUL-B',  family: 'VUL', name: 'VUL Legacy',             policies: 19872,  face:  9_912_020_000, av: 1_044_118_000, premInf: 102_220_000, status: 'active', lastRun: 'running', lastRunResult: 'ok', drift: 'fresh',  bases: ['STAT','GAAP'],         recipe: 'ASM-2026-Q1-v3', asOf: '2026-03-31', extract: 'EX-2026Q1-041' },
  // TERM
  { id: 'TERM-10', family: 'TERM', name: 'Term · 10yr level',     policies: 204018, face: 54_222_118_000, av: 0,             premInf: 384_000_000, status: 'active', lastRun: 'running', lastRunResult: 'warn', drift: 'fresh', bases: ['STAT','GAAP'],         recipe: 'ASM-2026-Q1-v3', asOf: '2026-03-31', extract: 'EX-2026Q1-041' },
  { id: 'TERM-20', family: 'TERM', name: 'Term · 20yr level',     policies: 142418, face: 48_184_200_000, av: 0,             premInf: 422_000_000, status: 'active', lastRun: 'running', lastRunResult: 'warn', drift: 'fresh', bases: ['STAT','GAAP'],         recipe: 'ASM-2026-Q1-v3', asOf: '2026-03-31', extract: 'EX-2026Q1-041' },
  { id: 'TERM-30', family: 'TERM', name: 'Term · 30yr level',     policies: 88020,  face: 34_420_100_000, av: 0,             premInf: 312_000_000, status: 'active', lastRun: '08:42:00', lastRunResult: 'ok',   drift: 'fresh', bases: ['STAT','GAAP'],         recipe: 'ASM-2026-Q1-v3', asOf: '2026-03-31', extract: 'EX-2026Q1-041' },
  // WL
  { id: 'WL-A',   family: 'WL',  name: 'Whole Life · Par',       policies: 68214,  face: 18_402_114_000, av: 2_844_200_000, premInf: 244_800_000, status: 'active', lastRun: 'yesterday', lastRunResult: 'ok', drift: 'fresh',  bases: ['STAT','GAAP'],         recipe: 'ASM-2026-Q1-v3', asOf: '2026-03-31', extract: 'EX-2026Q1-041' },
  { id: 'WL-B',   family: 'WL',  name: 'Whole Life · Non-Par',   policies: 22418,  face:  6_840_120_000, av:   844_100_000, premInf:  74_400_000, status: 'active', lastRun: '2d ago',  lastRunResult: 'ok', drift: 'fresh',  bases: ['STAT','GAAP'],         recipe: 'ASM-2026-Q1-v3', asOf: '2026-03-31', extract: 'EX-2026Q1-041' },
  // Annuity
  { id: 'ANN-FIX', family: 'ANN', name: 'Fixed Annuity · Deferred', policies: 22418, face: 0,             av: 4_184_200_000, premInf:  84_000_000, status: 'active', lastRun: 'yesterday', lastRunResult: 'ok', drift: 'fresh',  bases: ['STAT','GAAP','US-CAP'], recipe: 'ASM-2026-Q1-v3-ANN', asOf: '2026-03-31', extract: 'EX-2026Q1-041' },
  { id: 'ANN-VAR', family: 'ANN', name: 'Variable Annuity · GMxB', policies: 14820, face: 0,             av: 8_244_100_000, premInf:  42_000_000, status: 'active', lastRun: '3d ago',  lastRunResult: 'ok', drift: 'stale-3d', bases: ['STAT','GAAP','IFRS17'], recipe: 'ASM-2025-Q4-v2-ANN', asOf: '2026-01-31', extract: 'EX-2026Q1-018' },
  { id: 'ANN-FIA', family: 'ANN', name: 'Fixed Indexed Annuity',   policies: 18202, face: 0,             av: 5_884_100_000, premInf:  64_000_000, status: 'active', lastRun: 'yesterday', lastRunResult: 'ok', drift: 'fresh',  bases: ['STAT','GAAP'],         recipe: 'ASM-2026-Q1-v3-ANN', asOf: '2026-03-31', extract: 'EX-2026Q1-041' },
  // Archived
  { id: 'IUL-X',  family: 'IUL', name: 'IUL Pilot (closed 2019)', policies: 142,    face:     42_000_000, av:     3_800_000, premInf:    184_000, status: 'archived', lastRun: '2024-11-02', lastRunResult: 'ok', drift: 'archived', bases: ['STAT'], recipe: 'ASM-2024-Q4-v1', asOf: '2024-09-30', extract: 'EX-2024Q3-004' },
];

const FAMILY_META = {
  IUL:  { label: 'Indexed Universal Life', tone: 'cyan' },
  VUL:  { label: 'Variable Universal Life', tone: 'violet' },
  TERM: { label: 'Term Life',               tone: 'lime' },
  WL:   { label: 'Whole Life',              tone: 'amber' },
  ANN:  { label: 'Annuities',               tone: 'magenta' },
};

function fmtMoney(n) {
  if (n >= 1e9) return `$${(n / 1e9).toFixed(2)}B`;
  if (n >= 1e6) return `$${(n / 1e6).toFixed(1)}M`;
  if (n >= 1e3) return `$${(n / 1e3).toFixed(0)}K`;
  return `$${n}`;
}

function DriftBadge({ drift }) {
  if (drift === 'fresh')    return <Tag tone="pos">fresh</Tag>;
  if (drift === 'archived') return <Tag tone="slate">archived</Tag>;
  return <Tag tone="amber">{drift}</Tag>;
}

function RunStateBadge({ status, result }) {
  if (status === 'running')  return <span style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}><Dot tone="lime" pulse /><span className="tm-mono" style={{ fontSize: 10, color: 'var(--tm-cyan)' }}>running</span></span>;
  if (status === 'archived') return <span className="tm-faint tm-mono" style={{ fontSize: 10 }}>—</span>;
  if (result === 'warn')     return <Tag tone="amber">warn</Tag>;
  if (result === 'ok')       return <span className="tm-pos tm-mono" style={{ fontSize: 10 }}>✓</span>;
  return <span className="tm-faint tm-mono" style={{ fontSize: 10 }}>—</span>;
}

// ─── Left: filter + grouped list ─────────────────────────
function BlocksList({ selectedId, onSelect, filters, setFilters }) {
  // Group by family
  const filtered = BLOCKS.filter(b => {
    if (filters.family !== 'ALL' && b.family !== filters.family) return false;
    if (filters.status === 'ACTIVE' && b.status !== 'active') return false;
    if (filters.status === 'ARCHIVED' && b.status !== 'archived') return false;
    if (filters.drift === 'STALE' && b.drift === 'fresh') return false;
    if (filters.drift === 'FRESH' && b.drift !== 'fresh') return false;
    if (filters.q && !(`${b.id} ${b.name}`.toLowerCase().includes(filters.q.toLowerCase()))) return false;
    return true;
  });
  const byFam = {};
  filtered.forEach(b => { (byFam[b.family] = byFam[b.family] || []).push(b); });

  return (
    <Panel title="Blocks Catalog" code="BLK" pad={false}
      right={<span className="tm-faint">{filtered.length} of {BLOCKS.length} · grouped by product</span>}>
      {/* Filter bar */}
      <div style={{ padding: '8px 10px', borderBottom: '1px solid var(--tm-rule)', display: 'flex', flexDirection: 'column', gap: 8, background: 'rgba(255,255,255,0.015)' }}>
        <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
          <span className="tm-mono tm-faint" style={{ fontSize: 10 }}>▸</span>
          <input
            type="text"
            placeholder="filter by id, name…"
            value={filters.q}
            onChange={e => setFilters({ ...filters, q: e.target.value })}
            style={{
              flex: 1,
              background: 'transparent',
              border: '1px solid var(--tm-rule)',
              color: 'var(--tm-ink-2)',
              padding: '3px 8px',
              fontFamily: 'var(--tm-mono)',
              fontSize: 11,
              outline: 'none',
            }}
          />
        </div>
        <div style={{ display: 'flex', gap: 4, flexWrap: 'wrap' }}>
          {['ALL', 'IUL', 'VUL', 'TERM', 'WL', 'ANN'].map(f => (
            <button
              key={f}
              onClick={() => setFilters({ ...filters, family: f })}
              className="tm-btn"
              style={{
                padding: '2px 8px', fontSize: 9.5,
                color: filters.family === f ? 'var(--tm-cyan)' : 'var(--tm-ink-dim)',
                borderColor: filters.family === f ? 'var(--tm-cyan)' : 'var(--tm-rule)',
                background: filters.family === f ? 'rgba(76,201,240,0.08)' : 'transparent',
              }}
            >{f}</button>
          ))}
        </div>
        <div style={{ display: 'flex', gap: 4, flexWrap: 'wrap' }}>
          {[
            ['status', 'ACTIVE', 'active'],
            ['status', 'ARCHIVED', 'archived'],
            ['drift', 'STALE', 'stale'],
            ['drift', 'FRESH', 'fresh'],
          ].map(([key, val, label]) => (
            <button
              key={val}
              onClick={() => setFilters({ ...filters, [key]: filters[key] === val ? 'ALL' : val })}
              className="tm-btn"
              style={{
                padding: '2px 8px', fontSize: 9.5,
                color: filters[key] === val ? 'var(--tm-amber)' : 'var(--tm-ink-dim)',
                borderColor: filters[key] === val ? 'var(--tm-amber)' : 'var(--tm-rule)',
              }}
            >{label}</button>
          ))}
        </div>
      </div>

      {/* Grouped list */}
      <div style={{ overflow: 'auto', flex: 1 }}>
        {Object.entries(byFam).map(([fam, rows]) => (
          <div key={fam}>
            <div style={{
              display: 'flex', alignItems: 'center', gap: 8,
              padding: '5px 10px',
              background: '#0b0d11',
              borderBottom: '1px solid var(--tm-rule)',
              borderTop: '1px solid var(--tm-rule-2)',
              position: 'sticky', top: 0, zIndex: 1,
            }}>
              <span className={`tm-tag tm-tag-${FAMILY_META[fam].tone}`} style={{ fontSize: 9 }}>{fam}</span>
              <span style={{ fontSize: 10, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-dim)', fontWeight: 600 }}>{FAMILY_META[fam].label}</span>
              <span className="tm-mono tm-faint" style={{ marginLeft: 'auto', fontSize: 10 }}>{rows.length}</span>
            </div>
            {rows.map(b => {
              const sel = b.id === selectedId;
              return (
                <div
                  key={b.id}
                  onClick={() => onSelect(b.id)}
                  style={{
                    padding: '8px 10px',
                    borderBottom: '1px solid var(--tm-rule)',
                    cursor: 'pointer',
                    background: sel ? 'rgba(76,201,240,0.09)' : 'transparent',
                    borderLeft: sel ? '2px solid var(--tm-cyan)' : '2px solid transparent',
                  }}
                >
                  <div style={{ display: 'flex', alignItems: 'center', gap: 8, marginBottom: 3 }}>
                    <span className="tm-mono" style={{ fontSize: 11, color: sel ? '#fff' : 'var(--tm-cyan)' }}>{b.id}</span>
                    <RunStateBadge status={b.status} result={b.lastRunResult} />
                    <span style={{ marginLeft: 'auto' }}><DriftBadge drift={b.drift} /></span>
                  </div>
                  <div style={{ fontSize: 11.5, color: sel ? '#fff' : 'var(--tm-ink)', marginBottom: 3 }}>{b.name}</div>
                  <div style={{ display: 'flex', gap: 10, fontFamily: 'var(--tm-mono)', fontSize: 9.5, color: 'var(--tm-ink-faint)' }}>
                    <span>{b.policies.toLocaleString()} pols</span>
                    <span>·</span>
                    <span>{b.family === 'TERM' || b.family === 'WL' ? fmtMoney(b.face) : fmtMoney(b.av)}</span>
                    <span>·</span>
                    <span style={{ color: 'var(--tm-violet)' }}>{b.recipe.slice(4, 12)}</span>
                  </div>
                </div>
              );
            })}
          </div>
        ))}
      </div>
    </Panel>
  );
}

// ─── Right: block detail ─────────────────────────────────
function BlockDetail({ block }) {
  if (!block) return null;
  return (
    <div style={{ display: 'flex', flexDirection: 'column', height: '100%', background: 'var(--tm-panel)' }}>
      {/* Detail header */}
      <div style={{ padding: '12px 16px', borderBottom: '1px solid var(--tm-rule-2)', background: 'var(--tm-bg-2)' }}>
        <div style={{ display: 'flex', alignItems: 'center', gap: 10, marginBottom: 4 }}>
          <span className={`tm-tag tm-tag-${FAMILY_META[block.family].tone}`} style={{ fontSize: 9 }}>{block.family}</span>
          <span className="tm-mono" style={{ fontSize: 15, color: '#fff', letterSpacing: '0.04em' }}>{block.id}</span>
          <RunStateBadge status={block.status} result={block.lastRunResult} />
          <DriftBadge drift={block.drift} />
          <div style={{ marginLeft: 'auto', display: 'flex', gap: 6 }}>
            <button className="tm-btn">EDIT RECIPE</button>
            <button className="tm-btn" style={{ color: 'var(--tm-cyan)', borderColor: 'rgba(76,201,240,0.4)' }}>RUN</button>
            <button className="tm-btn tm-btn-ghost">LINEAGE</button>
          </div>
        </div>
        <div style={{ fontSize: 17, color: 'var(--tm-ink-2)', fontWeight: 600, marginBottom: 4 }}>{block.name}</div>
        <div className="tm-mono tm-faint" style={{ fontSize: 10 }}>
          {FAMILY_META[block.family].label} · as-of {block.asOf} · extract <span style={{ color: 'var(--tm-violet)' }}>{block.extract}</span>
        </div>
      </div>

      <div style={{ flex: 1, overflow: 'auto' }}>
        {/* Metrics strip */}
        <div className="tm-kpi-row" style={{ borderBottom: '1px solid var(--tm-rule)' }}>
          {[
            ['Policies', block.policies.toLocaleString(), '', 'ink-2'],
            ['Face Amount', block.face ? fmtMoney(block.face) : '—', '', block.face ? 'ink-2' : 'faint'],
            ['Account Value', block.av ? fmtMoney(block.av) : '—', '', block.av ? 'cyan' : 'faint'],
            ['Premium In-Force', block.premInf ? fmtMoney(block.premInf) : '—', '/ yr', 'lime'],
          ].map(([l, v, u, c], i) => (
            <div key={i} className="tm-kpi">
              <div className="tm-kpi-label">{l}</div>
              <div className="tm-kpi-val" style={{ color: c === 'faint' ? 'var(--tm-ink-faint)' : `var(--tm-${c})` }}>
                {v}{u && <span className="tm-kpi-unit">{u}</span>}
              </div>
            </div>
          ))}
        </div>

        {/* Characteristics */}
        <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', borderBottom: '1px solid var(--tm-rule)' }}>
          <div style={{ padding: '12px 16px', borderRight: '1px solid var(--tm-rule)' }}>
            <div style={{ fontSize: 9.5, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontWeight: 600, marginBottom: 8 }}>Product Characteristics</div>
            <table style={{ width: '100%', fontFamily: 'var(--tm-mono)', fontSize: 11 }}>
              <tbody>
                {[
                  ['Product type',        FAMILY_META[block.family].label],
                  ['Block ID',            block.id],
                  ['Issue era',           block.id === 'IUL-C' ? '2012–2017' : '2018–present'],
                  ['Min / Max issue age', '18 / 85'],
                  ['Guarantee structure', block.family === 'IUL' ? 'Floor 0% / Cap 11.5%' : block.family === 'VUL' ? 'Separate account' : block.family === 'ANN' ? 'Guaranteed minimum' : 'Level premium'],
                  ['Reinsurance',         'YRT 50% · Swiss Re'],
                  ['Currency',            'USD'],
                ].map(([k, v]) => (
                  <tr key={k}><td style={{ color: 'var(--tm-ink-faint)', padding: '3px 8px 3px 0', width: 150 }}>{k}</td><td style={{ color: 'var(--tm-ink)', padding: '3px 0' }}>{v}</td></tr>
                ))}
              </tbody>
            </table>
          </div>
          <div style={{ padding: '12px 16px' }}>
            <div style={{ fontSize: 9.5, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontWeight: 600, marginBottom: 8 }}>In-Force Data</div>
            <table style={{ width: '100%', fontFamily: 'var(--tm-mono)', fontSize: 11 }}>
              <tbody>
                {[
                  ['Extract ID',           <span style={{ color: 'var(--tm-violet)' }}>{block.extract}</span>],
                  ['As-of date',           block.asOf],
                  ['Loaded',               block.asOf === '2026-03-31' ? '2026-04-08 · 18:42 UTC' : '2026-02-08 · 14:12 UTC'],
                  ['Record count',         block.policies.toLocaleString()],
                  ['Checksum',             <span style={{ color: 'var(--tm-ink-dim)' }}>sha256:b44e8a921c…7f01</span>],
                  ['Upstream',             'Admin-Cyberlife · feed A'],
                  ['Validation',           <span className="tm-pos">✓ schema + range checks passed</span>],
                ].map(([k, v]) => (
                  <tr key={k}><td style={{ color: 'var(--tm-ink-faint)', padding: '3px 8px 3px 0', width: 120 }}>{k}</td><td style={{ color: 'var(--tm-ink)', padding: '3px 0' }}>{v}</td></tr>
                ))}
              </tbody>
            </table>
          </div>
        </div>

        {/* Attached options */}
        <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', borderBottom: '1px solid var(--tm-rule)' }}>
          <div style={{ padding: '12px 16px', borderRight: '1px solid var(--tm-rule)' }}>
            <div style={{ fontSize: 9.5, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontWeight: 600, marginBottom: 8, display: 'flex', alignItems: 'center', gap: 8 }}>
              Attached Valuation Options
              <span className="tm-faint tm-mono" style={{ fontSize: 9, letterSpacing: 0, textTransform: 'none' }}>({block.bases.length} bases)</span>
            </div>
            <div style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
              {block.bases.map(b => (
                <div key={b} style={{ display: 'grid', gridTemplateColumns: '80px 1fr auto', gap: 8, alignItems: 'center', padding: '4px 6px', background: 'rgba(255,255,255,0.015)', border: '1px solid var(--tm-rule)' }}>
                  <Tag tone={b === 'GAAP' ? 'violet' : b === 'STAT' ? 'cyan' : b === 'IFRS17' ? 'magenta' : 'amber'}>{b}</Tag>
                  <span className="tm-mono" style={{ fontSize: 10.5, color: 'var(--tm-ink-dim)' }}>
                    {b === 'STAT' ? 'VM-20 · CTE70 · deterministic + stochastic'
                      : b === 'GAAP' ? 'LDTI · net premium · quarterly unlock'
                      : b === 'IFRS17' ? 'GMM · CSM · quarterly unlock'
                      : 'Solvency UL · 1-yr VaR'}
                  </span>
                  <span className="tm-mono tm-faint" style={{ fontSize: 9.5 }}>active</span>
                </div>
              ))}
            </div>
          </div>

          <div style={{ padding: '12px 16px' }}>
            <div style={{ fontSize: 9.5, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontWeight: 600, marginBottom: 8 }}>Assumption Recipe Binding</div>
            <div style={{ border: '1px solid rgba(184,146,255,0.3)', background: 'rgba(184,146,255,0.05)', padding: '8px 10px' }}>
              <div style={{ display: 'flex', alignItems: 'center', gap: 8, marginBottom: 4 }}>
                <span className="tm-mono" style={{ color: 'var(--tm-violet)', fontSize: 12 }}>{block.recipe}</span>
                <span className="tm-faint tm-mono" style={{ fontSize: 9.5 }}>·</span>
                <span className="tm-mono" style={{ fontSize: 9.5, color: 'var(--tm-ink-dim)' }}>bound since 2026-02-15</span>
              </div>
              <div style={{ display: 'grid', gridTemplateColumns: 'auto 1fr', gap: '2px 10px', fontFamily: 'var(--tm-mono)', fontSize: 10.5 }}>
                <span style={{ color: 'var(--tm-ink-faint)' }}>mortality</span><span style={{ color: 'var(--tm-ink)' }}>2015 VBT · male/female · select-ultimate</span>
                <span style={{ color: 'var(--tm-ink-faint)' }}>lapse</span>      <span style={{ color: 'var(--tm-ink)' }}>Dynamic · base + rate-shock multiplier</span>
                <span style={{ color: 'var(--tm-ink-faint)' }}>interest</span>   <span style={{ color: 'var(--tm-ink)' }}>AIRG v2.0 · 1,024 paths · mean-reverting</span>
                <span style={{ color: 'var(--tm-ink-faint)' }}>expense</span>    <span style={{ color: 'var(--tm-ink)' }}>Unit cost · inflation-indexed @ 2.5%</span>
              </div>
            </div>
            <button className="tm-btn" style={{ marginTop: 6, width: '100%', color: 'var(--tm-violet)', borderColor: 'rgba(184,146,255,0.4)' }}>EDIT BINDING</button>
          </div>
        </div>

        {/* Extract / as-of drift timeline */}
        <DriftTimeline block={block} />

        {/* Recent runs */}
        <RecentRuns block={block} />
      </div>
    </div>
  );
}

function DriftTimeline({ block }) {
  // Historical extracts for this block; mark which are used vs unused
  const extracts = [
    { id: 'EX-2026Q1-041', asOf: '2026-03-31', loaded: '2026-04-08', recs: block.policies,       delta: null,        used: block.drift === 'fresh', status: 'current' },
    { id: 'EX-2026Q1-018', asOf: '2026-01-31', loaded: '2026-02-08', recs: block.policies - 412, delta: '−412 · +188 new · 600 terminated', used: block.drift === 'stale-2d' || block.drift === 'stale-3d', status: 'prior' },
    { id: 'EX-2025Q4-089', asOf: '2025-12-31', loaded: '2026-01-12', recs: block.policies - 1024, delta: '−1,024 · +312 new · 1,336 terminated', used: false, status: 'prior' },
    { id: 'EX-2025Q3-074', asOf: '2025-09-30', loaded: '2025-10-14', recs: block.policies - 2108, delta: '−2,108 · +488 new · 2,596 terminated', used: false, status: 'prior' },
    { id: 'EX-2025Q2-062', asOf: '2025-06-30', loaded: '2025-07-12', recs: block.policies - 3420, delta: '−3,420', used: false, status: 'prior' },
  ];
  return (
    <div style={{ padding: '12px 16px', borderBottom: '1px solid var(--tm-rule)' }}>
      <div style={{ display: 'flex', alignItems: 'center', gap: 8, marginBottom: 8 }}>
        <span style={{ fontSize: 9.5, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontWeight: 600 }}>Data Extract Drift</span>
        <span className="tm-faint tm-mono" style={{ fontSize: 9.5, textTransform: 'none', letterSpacing: 0 }}>
          · used vs unused per block+as-of
        </span>
      </div>
      <table className="tm-table">
        <thead>
          <tr>
            <th>Use</th>
            <th>Extract</th>
            <th>As-of</th>
            <th>Loaded</th>
            <th className="tm-num">Records</th>
            <th>Δ vs prior</th>
            <th>Status</th>
          </tr>
        </thead>
        <tbody>
          {extracts.map(e => (
            <tr key={e.id} style={{ background: e.used ? 'rgba(46,194,126,0.05)' : 'transparent' }}>
              <td style={{ width: 44 }}>
                {e.used
                  ? <span className="tm-pos tm-mono" style={{ fontSize: 10 }}>● used</span>
                  : <span className="tm-faint tm-mono" style={{ fontSize: 10 }}>○ unused</span>}
              </td>
              <td className="tm-mono" style={{ color: 'var(--tm-violet)', fontSize: 10.5 }}>{e.id}</td>
              <td className="tm-mono">{e.asOf}</td>
              <td className="tm-mono tm-dim">{e.loaded}</td>
              <td className="tm-num tm-mono">{e.recs.toLocaleString()}</td>
              <td className="tm-mono tm-dim" style={{ fontSize: 10.5 }}>{e.delta || <span className="tm-faint">—</span>}</td>
              <td>
                {e.status === 'current'
                  ? <Tag tone="pos">current</Tag>
                  : <span className="tm-faint tm-mono" style={{ fontSize: 10 }}>prior</span>}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function RecentRuns({ block }) {
  const runs = [
    { id: 'J-4821', t: '14:08 today',   basis: 'STAT',   result: 'running', asOf: block.asOf,     recipe: block.recipe,    cte70: '—',         direction: '—' },
    { id: 'J-4789', t: 'yesterday',     basis: 'GAAP',   result: 'ok',      asOf: block.asOf,     recipe: block.recipe,    cte70: '$412.8M',   direction: '+0.42%' },
    { id: 'J-4788', t: 'yesterday',     basis: 'STAT',   result: 'ok',      asOf: block.asOf,     recipe: block.recipe,    cte70: '$428.2M',   direction: '+0.38%' },
    { id: 'J-4622', t: '2 weeks ago',   basis: 'STAT',   result: 'warn',    asOf: '2026-01-31',   recipe: 'ASM-2025-Q4-v2', cte70: '$424.1M',   direction: '+1.12%' },
    { id: 'J-4501', t: 'last quarter',  basis: 'GAAP',   result: 'ok',      asOf: '2025-12-31',   recipe: 'ASM-2025-Q4-v2', cte70: '$408.4M',   direction: '−0.18%' },
  ];
  return (
    <div style={{ padding: '12px 16px' }}>
      <div style={{ display: 'flex', alignItems: 'center', gap: 8, marginBottom: 8 }}>
        <span style={{ fontSize: 9.5, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontWeight: 600 }}>Recent Runs</span>
        <span className="tm-faint tm-mono" style={{ fontSize: 9.5, textTransform: 'none', letterSpacing: 0 }}>· last 5 · across all bases</span>
      </div>
      <table className="tm-table">
        <thead>
          <tr>
            <th>Job</th>
            <th>When</th>
            <th>Basis</th>
            <th>Result</th>
            <th>As-of</th>
            <th>Recipe</th>
            <th className="tm-num">CTE70</th>
            <th className="tm-num">Δ direction</th>
          </tr>
        </thead>
        <tbody>
          {runs.map(r => (
            <tr key={r.id}>
              <td className="tm-mono" style={{ color: 'var(--tm-cyan)' }}>{r.id}</td>
              <td className="tm-mono tm-dim">{r.t}</td>
              <td><Tag tone={r.basis === 'GAAP' ? 'violet' : 'cyan'}>{r.basis}</Tag></td>
              <td>
                {r.result === 'running' ? <span style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}><Dot tone="lime" pulse /><span className="tm-mono" style={{ fontSize: 10, color: 'var(--tm-cyan)' }}>running</span></span>
                  : r.result === 'warn' ? <Tag tone="amber">warn</Tag>
                  : <span className="tm-pos tm-mono" style={{ fontSize: 10 }}>✓</span>}
              </td>
              <td className="tm-mono tm-dim">{r.asOf}</td>
              <td className="tm-mono" style={{ color: 'var(--tm-violet)', fontSize: 10.5 }}>{r.recipe}</td>
              <td className="tm-num tm-mono" style={{ color: 'var(--tm-ink-2)' }}>{r.cte70}</td>
              <td className="tm-num tm-mono" style={{ color: r.direction.startsWith('−') ? 'var(--tm-pos)' : r.direction.startsWith('+') ? 'var(--tm-amber)' : 'var(--tm-ink-dim)' }}>{r.direction}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function BlocksView() {
  const [cmdOpen, setCmdOpen] = React.useState(false);
  const [selectedId, setSelectedId] = React.useState('VUL-A');
  const [filters, setFilters] = React.useState({ q: '', family: 'ALL', status: 'ACTIVE', drift: 'ALL' });
  const selected = BLOCKS.find(b => b.id === selectedId);

  const items = [
    { code: 'DASH', label: 'Back to Terminal Dashboard', hint: 'F1' },
    { code: 'RUN',  label: `Run reserves · ${selectedId}`, hint: '' },
    { code: 'CMP',  label: 'Compare two blocks', hint: '' },
    { code: 'EDIT', label: 'Edit assumption recipe binding', hint: '' },
    { code: 'NEW',  label: 'Register new block', hint: '' },
  ];
  React.useEffect(() => {
    const fn = (e) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') { e.preventDefault(); setCmdOpen(true); }
      if (e.key === 'Escape') setCmdOpen(false);
    };
    window.addEventListener('keydown', fn);
    return () => window.removeEventListener('keydown', fn);
  }, []);

  return (
    <div className="tm-artboard">
      <Ticker />
      {/* Breadcrumb / tab strip */}
      <div style={{ display: 'flex', alignItems: 'stretch', height: 30, borderBottom: '1px solid var(--tm-rule-2)', background: 'var(--tm-bg-2)', fontFamily: 'var(--tm-mono)', fontSize: 11 }}>
        <div style={{ padding: '0 14px', display: 'flex', alignItems: 'center', borderRight: '1px solid var(--tm-rule)', color: 'var(--tm-ink-faint)', letterSpacing: '0.1em', textTransform: 'uppercase', fontSize: 10 }}>
          <span>DASH / <span style={{ color: 'var(--tm-cyan)' }}>BLOCKS</span></span>
        </div>
        {['Catalog', 'Extracts', 'Recipes', 'Lineage', 'Archive'].map((t, i) => (
          <div key={t} style={{
            padding: '0 14px', display: 'flex', alignItems: 'center',
            borderRight: '1px solid var(--tm-rule)',
            color: i === 0 ? 'var(--tm-cyan)' : 'var(--tm-ink-dim)',
            borderBottom: i === 0 ? '2px solid var(--tm-cyan)' : 'none',
            background: i === 0 ? 'rgba(76,201,240,0.05)' : 'transparent',
            textTransform: 'uppercase', letterSpacing: '0.08em', fontSize: 10, cursor: 'pointer',
          }}>{t}</div>
        ))}
        <div style={{ marginLeft: 'auto', display: 'flex', alignItems: 'center', gap: 10, padding: '0 14px', color: 'var(--tm-ink-dim)' }}>
          <span className="tm-mono tm-faint" style={{ fontSize: 10 }}>{BLOCKS.length} blocks · {BLOCKS.filter(b => b.status === 'active').length} active</span>
          <span className="tm-faint">·</span>
          <button className="tm-cmd-hint" onClick={() => setCmdOpen(true)} style={{ background: 'transparent', border: '1px solid var(--tm-rule)', color: 'var(--tm-ink-dim)', padding: '1px 6px', borderRadius: 2, cursor: 'pointer', fontFamily: 'var(--tm-mono)', fontSize: 10 }}>⌘K</button>
        </div>
      </div>

      {/* Master-detail layout */}
      <div style={{
        flex: 1, minHeight: 0,
        display: 'grid',
        gridTemplateColumns: '360px 1fr',
        gap: 1,
        background: 'var(--tm-rule)',
      }}>
        <BlocksList selectedId={selectedId} onSelect={setSelectedId} filters={filters} setFilters={setFilters} />
        <BlockDetail block={selected} />
      </div>

      <Footer />
      <CmdK open={cmdOpen} onClose={() => setCmdOpen(false)} items={items} />
    </div>
  );
}

Object.assign(window, { BlocksView });
