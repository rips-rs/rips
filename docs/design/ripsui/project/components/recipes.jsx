// Recipes — master-detail catalog of assumption recipes.
// An assumption recipe is a named, versioned bundle of actuarial assumptions
// (mortality, lapse, interest, expense, policyholder-behavior) that blocks bind to.

const RECIPES = [
  {
    id: 'ASM-2026-Q1-v3',
    name: 'Life · 2026 Q1 Experience Refresh',
    family: 'LIFE',
    status: 'published',
    version: 'v3',
    bases: ['STAT', 'GAAP', 'US-CAP'],
    published: '2026-02-15 09:41 UTC',
    publishedBy: 'mjg',
    effective: '2026-01-01',
    boundBlocks: ['IUL-A', 'IUL-B', 'VUL-A', 'VUL-B', 'TERM-10', 'TERM-20', 'TERM-30', 'WL-A', 'WL-B'],
    lastRun: '14:08 today',
    approvals: { actuary: 'mjg · 2026-02-12', peer: 'ehk · 2026-02-14', committee: 'ALM · 2026-02-15' },
    components: [
      { kind: 'mortality',  label: 'Mortality',        source: '2015 VBT · male/female · select-ultimate',   overlay: '+2% UW class A/B · −1% A/B preferred', hash: '7a2f…e104' },
      { kind: 'lapse',      label: 'Lapse / Surrender', source: 'Dynamic · base + rate-shock multiplier',     overlay: 'post-surrender charge · +0.8% ult.',    hash: 'b44e…a921' },
      { kind: 'interest',   label: 'Interest / Scenarios', source: 'AIRG v2.0 · 1,024 paths · mean-reverting', overlay: '10-yr UST anchor @ 4.12% · 2026-01-31', hash: 'c82f…d204' },
      { kind: 'expense',    label: 'Expense',          source: 'Unit cost · inflation-indexed @ 2.5%',        overlay: 'per-policy $48.20 · per-claim $212',    hash: '3a4e…2104' },
      { kind: 'behavior',   label: 'PH Behavior',      source: 'Withdrawal · efficient @ 82% · GMxB partial', overlay: 'utilization 14.2% · dynamic',           hash: '9c1e…7f01' },
      { kind: 'reinsurance',label: 'Reinsurance',      source: 'YRT · 0.60 quota · 5 treaties',               overlay: 'cession schedule v2026-01',             hash: '44e8…f01a' },
    ],
    changeLog: [
      { v: 'v3', date: '2026-02-15', author: 'mjg', summary: 'Mortality refresh to 2015 VBT · interest anchor rolled forward to 2026-01-31 · expense inflation 2.3%→2.5%.' },
      { v: 'v2', date: '2025-11-20', author: 'ehk', summary: 'Lapse dynamic overlay revised following Q3 experience study · +0.8% ultimate.' },
      { v: 'v1', date: '2025-08-04', author: 'mjg', summary: 'Initial publish. Baseline recipe for 2025 mid-year valuation.' },
    ],
  },
  {
    id: 'ASM-2026-Q1-v3-ANN',
    name: 'Annuity · 2026 Q1 Behavior Refresh',
    family: 'ANN',
    status: 'published',
    version: 'v3',
    bases: ['STAT', 'GAAP', 'US-CAP', 'IFRS17'],
    published: '2026-02-18 14:22 UTC',
    publishedBy: 'rgs',
    effective: '2026-01-01',
    boundBlocks: ['ANN-FIX', 'ANN-FIA'],
    lastRun: 'yesterday',
    approvals: { actuary: 'rgs · 2026-02-14', peer: 'mjg · 2026-02-17', committee: 'ALM · 2026-02-18' },
    components: [
      { kind: 'mortality',  label: 'Mortality',            source: '2012 IAR · annuitant · GAM mod.',       overlay: 'longevity improvement MP-2021',         hash: '1e2a…8f04' },
      { kind: 'behavior',   label: 'Utilization / Lapse',  source: 'GMxB efficient withdrawal @ 82%',       overlay: 'surrender charge-sensitive · dynamic',  hash: '8822…11ab' },
      { kind: 'interest',   label: 'Interest / Scenarios', source: 'AIRG v2.0 · 1,024 paths',               overlay: '10-yr UST anchor @ 4.12%',              hash: 'c82f…d204' },
      { kind: 'expense',    label: 'Expense',              source: 'Unit cost · inflation @ 2.5%',          overlay: 'per-contract $62 · per-claim $188',    hash: 'dd01…0042' },
      { kind: 'rider',      label: 'Rider Benefits',       source: 'GMxB schedule · 2026 refresh',          overlay: 'fee basis: rolling AV, quarterly',      hash: '04fa…c712' },
    ],
    changeLog: [
      { v: 'v3', date: '2026-02-18', author: 'rgs', summary: 'GMxB utilization +0.6% · MP-2021 longevity improvement applied.' },
      { v: 'v2', date: '2025-12-02', author: 'rgs', summary: 'Annuitant mortality refresh to 2012 IAR.' },
    ],
  },
  {
    id: 'ASM-2025-Q4-v2',
    name: 'Life · 2025 Q4 · Superseded',
    family: 'LIFE',
    status: 'superseded',
    version: 'v2',
    bases: ['STAT', 'GAAP'],
    published: '2025-11-20 11:14 UTC',
    publishedBy: 'ehk',
    effective: '2025-10-01',
    boundBlocks: ['IUL-C'],
    lastRun: '2 weeks ago',
    supersededBy: 'ASM-2026-Q1-v3',
    approvals: { actuary: 'ehk · 2025-11-18', peer: 'mjg · 2025-11-19', committee: 'ALM · 2025-11-20' },
    components: [
      { kind: 'mortality',  label: 'Mortality',        source: '2015 VBT · male/female',                     overlay: '+2% UW class A/B',                      hash: '7a2f…c041' },
      { kind: 'lapse',      label: 'Lapse / Surrender', source: 'Dynamic · base (pre-refresh)',              overlay: '—',                                     hash: 'b220…88c1' },
      { kind: 'interest',   label: 'Interest / Scenarios', source: 'AIRG v2.0 · 1,024 paths',                overlay: '10-yr UST anchor @ 4.38% · 2025-09-30', hash: 'c82f…a104' },
      { kind: 'expense',    label: 'Expense',          source: 'Unit cost · inflation @ 2.3%',               overlay: '—',                                     hash: '3a4e…0088' },
      { kind: 'behavior',   label: 'PH Behavior',      source: 'Withdrawal · efficient @ 78%',               overlay: '—',                                     hash: '9c1e…aa14' },
      { kind: 'reinsurance',label: 'Reinsurance',      source: 'YRT · 0.60 quota · 5 treaties',              overlay: 'cession schedule v2025-07',             hash: '44e8…b002' },
    ],
    changeLog: [
      { v: 'v2', date: '2025-11-20', author: 'ehk', summary: 'Q3 experience study · lapse dynamic revised.' },
      { v: 'v1', date: '2025-08-04', author: 'mjg', summary: 'Initial publish.' },
    ],
  },
  {
    id: 'ASM-2025-Q4-v2-ANN',
    name: 'Annuity · 2025 Q4 · Superseded',
    family: 'ANN',
    status: 'superseded',
    version: 'v2',
    bases: ['STAT', 'GAAP', 'IFRS17'],
    published: '2025-12-02 10:08 UTC',
    publishedBy: 'rgs',
    effective: '2025-10-01',
    boundBlocks: ['ANN-VAR'],
    lastRun: '3 days ago',
    supersededBy: 'ASM-2026-Q1-v3-ANN',
    approvals: { actuary: 'rgs · 2025-11-30', peer: 'mjg · 2025-12-01', committee: 'ALM · 2025-12-02' },
    components: [
      { kind: 'mortality',  label: 'Mortality',        source: '2012 IAR · annuitant',                       overlay: 'MP-2020',                               hash: '1e2a…7022' },
      { kind: 'behavior',   label: 'Utilization',      source: 'GMxB efficient @ 78%',                       overlay: '—',                                     hash: '8822…44cd' },
      { kind: 'interest',   label: 'Interest / Scenarios', source: 'AIRG v2.0 · 1,024 paths',                overlay: '10-yr UST @ 4.38%',                     hash: 'c82f…a104' },
      { kind: 'expense',    label: 'Expense',          source: 'Unit cost · inflation @ 2.3%',               overlay: '—',                                     hash: 'dd01…2211' },
      { kind: 'rider',      label: 'Rider Benefits',   source: 'GMxB schedule · 2025',                       overlay: '—',                                     hash: '04fa…8822' },
    ],
    changeLog: [
      { v: 'v2', date: '2025-12-02', author: 'rgs', summary: 'Annuitant mortality refresh.' },
      { v: 'v1', date: '2025-08-04', author: 'mjg', summary: 'Initial publish.' },
    ],
  },
  {
    id: 'ASM-2026-Q2-v1-DRAFT',
    name: 'Life · 2026 Q2 Mortality Refresh · Draft',
    family: 'LIFE',
    status: 'draft',
    version: 'v1-draft',
    bases: ['STAT', 'GAAP'],
    published: null,
    publishedBy: null,
    effective: '2026-04-01',
    boundBlocks: [],
    lastRun: 'never',
    approvals: { actuary: null, peer: null, committee: null },
    components: [
      { kind: 'mortality',  label: 'Mortality',            source: '2015 VBT · incorporating Q1 2026 exp.',   overlay: '+1.2% UW class A/B (revised)',          hash: 'pending', changed: true },
      { kind: 'lapse',      label: 'Lapse / Surrender',    source: 'Dynamic · base + rate-shock multiplier',  overlay: 'post-surrender charge · +0.8% ult.',    hash: 'b44e…a921' },
      { kind: 'interest',   label: 'Interest / Scenarios', source: 'AIRG v2.0 · 1,024 paths',                 overlay: '10-yr UST anchor @ 4.04% · 2026-04-20', hash: 'pending', changed: true },
      { kind: 'expense',    label: 'Expense',              source: 'Unit cost · inflation @ 2.5%',            overlay: 'per-policy $48.20 · per-claim $212',   hash: '3a4e…2104' },
      { kind: 'behavior',   label: 'PH Behavior',          source: 'Withdrawal · efficient @ 82%',            overlay: 'utilization 14.2% · dynamic',           hash: '9c1e…7f01' },
      { kind: 'reinsurance',label: 'Reinsurance',          source: 'YRT · 0.60 quota · 5 treaties',           overlay: 'cession schedule v2026-01',             hash: '44e8…f01a' },
    ],
    changeLog: [
      { v: 'v1-draft', date: '2026-04-18', author: 'mjg', summary: 'Draft · Q1 2026 experience study incorporated · rate anchor rolled forward.' },
    ],
  },
  {
    id: 'ASM-SENS-MORT-PLUS10',
    name: 'Sensitivity · Mortality +10%',
    family: 'SENS',
    status: 'sensitivity',
    version: 'v1',
    bases: ['STAT', 'GAAP'],
    published: '2026-03-11 16:44 UTC',
    publishedBy: 'rgs',
    effective: 'ad-hoc',
    boundBlocks: [],
    lastRun: 'yesterday',
    parent: 'ASM-2026-Q1-v3',
    approvals: { actuary: 'rgs · 2026-03-11', peer: '—', committee: '—' },
    components: [
      { kind: 'mortality',  label: 'Mortality',            source: 'inherit: ASM-2026-Q1-v3',                 overlay: '× 1.10 (uniform shock)',                hash: 'derived', changed: true },
      { kind: 'lapse',      label: 'Lapse / Surrender',    source: 'inherit: ASM-2026-Q1-v3',                 overlay: '—',                                     hash: 'inherit' },
      { kind: 'interest',   label: 'Interest / Scenarios', source: 'inherit: ASM-2026-Q1-v3',                 overlay: '—',                                     hash: 'inherit' },
      { kind: 'expense',    label: 'Expense',              source: 'inherit: ASM-2026-Q1-v3',                 overlay: '—',                                     hash: 'inherit' },
    ],
    changeLog: [
      { v: 'v1', date: '2026-03-11', author: 'rgs', summary: 'Single-dimension shock · uniform +10% mortality multiplier.' },
    ],
  },
];

const FAMILY_META_REC = {
  LIFE: { label: 'Life',        tone: 'cyan' },
  ANN:  { label: 'Annuity',     tone: 'magenta' },
  SENS: { label: 'Sensitivity', tone: 'amber' },
};

const KIND_DOT = {
  mortality:   'red',
  lapse:       'amber',
  interest:    'cyan',
  expense:     'slate',
  behavior:    'cyan',
  reinsurance: 'slate',
  rider:       'cyan',
};

function RecipeStatusBadge({ status }) {
  if (status === 'published')   return <Tag tone="pos">published</Tag>;
  if (status === 'draft')       return <Tag tone="amber">draft</Tag>;
  if (status === 'superseded')  return <Tag tone="slate">superseded</Tag>;
  if (status === 'sensitivity') return <Tag tone="violet">sensitivity</Tag>;
  return null;
}

function FamilyBadge({ family }) {
  const m = FAMILY_META_REC[family] || { label: family, tone: 'slate' };
  return <Tag tone={m.tone}>{m.label}</Tag>;
}

// ─── Left: filter + grouped list ─────────────────────────
function RecipesList({ selectedId, onSelect, filters, setFilters }) {
  const filtered = RECIPES.filter(r => {
    if (filters.family !== 'ALL' && r.family !== filters.family) return false;
    if (filters.status !== 'ALL' && r.status !== filters.status.toLowerCase()) return false;
    if (filters.q && !(`${r.id} ${r.name}`.toLowerCase().includes(filters.q.toLowerCase()))) return false;
    return true;
  });

  // Group by family
  const byFam = {};
  filtered.forEach(r => { (byFam[r.family] = byFam[r.family] || []).push(r); });

  return (
    <Panel title="Assumption Recipes" code="REC" pad={false}
      right={<span className="tm-faint">{filtered.length} of {RECIPES.length}</span>}>
      {/* Filter bar */}
      <div style={{ padding: '8px 10px', borderBottom: '1px solid var(--tm-rule)', display: 'flex', flexDirection: 'column', gap: 8, background: 'rgba(255,255,255,0.015)' }}>
        <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
          <span className="tm-mono tm-faint" style={{ fontSize: 10 }}>▸</span>
          <input
            type="text"
            placeholder="filter by id, name…"
            value={filters.q}
            onChange={e => setFilters({ ...filters, q: e.target.value })}
            style={{ flex: 1, background: 'transparent', border: '1px solid var(--tm-rule)', color: 'var(--tm-ink-2)', padding: '3px 8px', fontFamily: 'var(--tm-mono)', fontSize: 11, outline: 'none' }}
          />
        </div>
        <div style={{ display: 'flex', gap: 4, flexWrap: 'wrap' }}>
          {['ALL', 'LIFE', 'ANN', 'SENS'].map(f => (
            <button key={f} onClick={() => setFilters({ ...filters, family: f })} className="tm-btn"
              style={{ padding: '2px 8px', fontSize: 9.5,
                color: filters.family === f ? 'var(--tm-cyan)' : 'var(--tm-ink-dim)',
                borderColor: filters.family === f ? 'var(--tm-cyan)' : 'var(--tm-rule)',
                background: filters.family === f ? 'rgba(76,201,240,0.08)' : 'transparent' }}>
              {f === 'ALL' ? 'all' : f.toLowerCase()}
            </button>
          ))}
        </div>
        <div style={{ display: 'flex', gap: 4, flexWrap: 'wrap' }}>
          {['ALL', 'PUBLISHED', 'DRAFT', 'SUPERSEDED', 'SENSITIVITY'].map(s => (
            <button key={s} onClick={() => setFilters({ ...filters, status: s })} className="tm-btn"
              style={{ padding: '2px 8px', fontSize: 9.5,
                color: filters.status === s ? 'var(--tm-cyan)' : 'var(--tm-ink-dim)',
                borderColor: filters.status === s ? 'var(--tm-cyan)' : 'var(--tm-rule)' }}>
              {s.toLowerCase()}
            </button>
          ))}
        </div>
      </div>

      <div style={{ overflow: 'auto', flex: 1 }}>
        {Object.entries(byFam).map(([fam, rows]) => {
          const meta = FAMILY_META_REC[fam] || { label: fam, tone: 'slate' };
          return (
            <div key={fam}>
              <div style={{ padding: '5px 10px', background: '#0b0d11', borderBottom: '1px solid var(--tm-rule)', borderTop: '1px solid var(--tm-rule-2)', position: 'sticky', top: 0, zIndex: 1, display: 'flex', alignItems: 'center', gap: 8 }}>
                <span style={{ fontSize: 10, letterSpacing: '0.12em', textTransform: 'uppercase', color: `var(--tm-${meta.tone})`, fontWeight: 600, fontFamily: 'var(--tm-mono)' }}>{meta.label}</span>
                <span className="tm-mono tm-faint" style={{ marginLeft: 'auto', fontSize: 10 }}>{rows.length}</span>
              </div>
              {rows.map(r => {
                const sel = r.id === selectedId;
                return (
                  <div key={r.id} onClick={() => onSelect(r.id)} style={{
                    padding: '8px 10px', borderBottom: '1px solid var(--tm-rule)', cursor: 'pointer',
                    background: sel ? 'rgba(76,201,240,0.09)' : 'transparent',
                    borderLeft: sel ? '2px solid var(--tm-cyan)' : '2px solid transparent',
                  }}>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 6, marginBottom: 3 }}>
                      <span className="tm-mono" style={{ fontSize: 9.5, color: 'var(--tm-ink-faint)', border: '1px solid var(--tm-rule-2)', padding: '0 4px', borderRadius: 2 }}>{r.version}</span>
                      <span className="tm-mono" style={{ fontSize: 10.5, color: sel ? '#fff' : 'var(--tm-violet)' }}>{r.id}</span>
                      <span style={{ marginLeft: 'auto' }}><RecipeStatusBadge status={r.status} /></span>
                    </div>
                    <div style={{ fontSize: 11, color: 'var(--tm-ink)', marginBottom: 2, lineHeight: 1.3 }}>{r.name}</div>
                    <div style={{ display: 'flex', gap: 8, fontFamily: 'var(--tm-mono)', fontSize: 9.5, color: 'var(--tm-ink-faint)' }}>
                      <span>eff. {r.effective}</span>
                      <span>·</span>
                      <span>{r.boundBlocks.length} bound</span>
                      <span>·</span>
                      <span>{r.bases.join(' ')}</span>
                    </div>
                  </div>
                );
              })}
            </div>
          );
        })}
      </div>
    </Panel>
  );
}

// ─── Right: detail ───────────────────────────────────────
function RecipeDetail({ recipe }) {
  if (!recipe) return null;
  const [tab, setTab] = React.useState('components');
  const draft = recipe.status === 'draft';
  const superseded = recipe.status === 'superseded';
  const sens = recipe.status === 'sensitivity';

  return (
    <div style={{ display: 'flex', flexDirection: 'column', height: '100%', background: 'var(--tm-panel)' }}>
      {/* Header */}
      <div style={{ padding: '12px 16px', borderBottom: '1px solid var(--tm-rule-2)', background: 'var(--tm-bg-2)' }}>
        <div style={{ display: 'flex', alignItems: 'center', gap: 10, marginBottom: 4 }}>
          <FamilyBadge family={recipe.family} />
          <span className="tm-mono" style={{ fontSize: 9.5, color: 'var(--tm-ink-faint)', border: '1px solid var(--tm-rule-2)', padding: '0 5px', borderRadius: 2 }}>{recipe.version}</span>
          <span className="tm-mono" style={{ fontSize: 15, color: '#fff', letterSpacing: '0.04em' }}>{recipe.id}</span>
          <RecipeStatusBadge status={recipe.status} />
          <div style={{ marginLeft: 'auto', display: 'flex', gap: 6 }}>
            {draft && <button className="tm-btn" style={{ color: 'var(--tm-pos)', borderColor: 'rgba(46,194,126,0.4)' }}>PUBLISH</button>}
            {draft && <button className="tm-btn">VALIDATE</button>}
            {!draft && !superseded && <button className="tm-btn">CLONE → DRAFT</button>}
            {!draft && !superseded && <button className="tm-btn">SENSITIVITY</button>}
            {!draft && <button className="tm-btn tm-btn-ghost">DIFF</button>}
            <button className="tm-btn tm-btn-ghost">LINEAGE</button>
          </div>
        </div>
        <div style={{ fontSize: 14, color: 'var(--tm-ink-2)', fontWeight: 600, marginBottom: 4 }}>{recipe.name}</div>
        <div className="tm-mono tm-faint" style={{ fontSize: 10 }}>
          {recipe.published
            ? <>published {recipe.published} by <span style={{ color: 'var(--tm-violet)' }}>{recipe.publishedBy}</span></>
            : <>not published · draft</>}
          {' · '}effective {recipe.effective}
          {recipe.parent && <> · derived from <span style={{ color: 'var(--tm-violet)' }}>{recipe.parent}</span></>}
          {recipe.supersededBy && <> · superseded by <span style={{ color: 'var(--tm-violet)' }}>{recipe.supersededBy}</span></>}
        </div>
      </div>

      {/* Draft banner */}
      {draft && (
        <div style={{ padding: '10px 16px', background: 'rgba(249,200,70,0.07)', borderBottom: '1px solid rgba(249,200,70,0.25)', display: 'flex', alignItems: 'flex-start', gap: 10 }}>
          <span className="tm-mono" style={{ fontSize: 11, marginTop: 1, color: 'var(--tm-amber)' }}>⚑</span>
          <div style={{ flex: 1 }}>
            <div style={{ fontSize: 11, color: 'var(--tm-amber)', fontWeight: 600, letterSpacing: '0.08em', textTransform: 'uppercase', marginBottom: 3 }}>Draft · not bound to production blocks</div>
            <div className="tm-mono" style={{ fontSize: 11, color: 'var(--tm-ink)' }}>
              2 components changed from parent · peer review required before publish · committee sign-off pending.
            </div>
          </div>
        </div>
      )}

      {/* Superseded banner */}
      {superseded && (
        <div style={{ padding: '10px 16px', background: 'rgba(120,130,150,0.05)', borderBottom: '1px solid var(--tm-rule)', display: 'flex', alignItems: 'flex-start', gap: 10 }}>
          <span className="tm-mono tm-faint" style={{ fontSize: 11, marginTop: 1 }}>↻</span>
          <div style={{ flex: 1 }}>
            <div style={{ fontSize: 11, color: 'var(--tm-ink-dim)', fontWeight: 600, letterSpacing: '0.08em', textTransform: 'uppercase', marginBottom: 3 }}>Superseded</div>
            <div className="tm-mono" style={{ fontSize: 11, color: 'var(--tm-ink-dim)' }}>
              Replaced by <span style={{ color: 'var(--tm-violet)' }}>{recipe.supersededBy}</span>. Retained for audit and re-run of historical valuations.
            </div>
          </div>
        </div>
      )}

      {/* KPI strip */}
      <div className="tm-kpi-row" style={{ borderBottom: '1px solid var(--tm-rule)' }}>
        {[
          ['Components', recipe.components.length, '', 'ink-2'],
          ['Bound Blocks', recipe.boundBlocks.length, '', recipe.boundBlocks.length ? 'cyan' : 'ink-faint'],
          ['Bases', recipe.bases.length, '', 'lime'],
          ['Last Run', recipe.lastRun, '', 'ink-2'],
        ].map(([l, v, u, c], i) => (
          <div key={i} className="tm-kpi">
            <div className="tm-kpi-label">{l}</div>
            <div className="tm-kpi-val" style={{ color: `var(--tm-${c})`, fontSize: typeof v === 'string' && v.length > 6 ? 14 : undefined }}>
              {v}{u && <span className="tm-kpi-unit">{u}</span>}
            </div>
          </div>
        ))}
      </div>

      {/* Metadata grid */}
      <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', borderBottom: '1px solid var(--tm-rule)' }}>
        <div style={{ padding: '10px 16px', borderRight: '1px solid var(--tm-rule)' }}>
          <div style={{ fontSize: 9.5, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontWeight: 600, marginBottom: 6 }}>Scope</div>
          <table style={{ width: '100%', fontFamily: 'var(--tm-mono)', fontSize: 11 }}>
            <tbody>
              {[
                ['Family',    FAMILY_META_REC[recipe.family]?.label || recipe.family],
                ['Effective', recipe.effective],
                ['Bases',     <span>{recipe.bases.map(b => <span key={b} style={{ marginRight: 6 }}><Tag tone={b === 'STAT' ? 'cyan' : b === 'GAAP' ? 'violet' : b === 'IFRS17' ? 'magenta' : 'lime'}>{b}</Tag></span>)}</span>],
                ['Version',   recipe.version],
              ].map(([k, v]) => (
                <tr key={k}><td style={{ color: 'var(--tm-ink-faint)', padding: '3px 8px 3px 0', width: 90, verticalAlign: 'top' }}>{k}</td><td style={{ color: 'var(--tm-ink)', padding: '3px 0' }}>{v}</td></tr>
              ))}
            </tbody>
          </table>
        </div>
        <div style={{ padding: '10px 16px' }}>
          <div style={{ fontSize: 9.5, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontWeight: 600, marginBottom: 6 }}>Approvals</div>
          <table style={{ width: '100%', fontFamily: 'var(--tm-mono)', fontSize: 11 }}>
            <tbody>
              {[
                ['Actuary',   recipe.approvals.actuary],
                ['Peer',      recipe.approvals.peer],
                ['Committee', recipe.approvals.committee],
              ].map(([k, v]) => (
                <tr key={k}>
                  <td style={{ color: 'var(--tm-ink-faint)', padding: '3px 8px 3px 0', width: 90 }}>{k}</td>
                  <td style={{ color: v ? 'var(--tm-ink)' : 'var(--tm-ink-faint)', padding: '3px 0' }}>
                    {v ? <><span className="tm-pos" style={{ marginRight: 5 }}>✓</span>{v}</> : <span style={{ color: 'var(--tm-amber)' }}>⬚ pending</span>}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </div>

      {/* Tab strip */}
      <div style={{ display: 'flex', borderBottom: '1px solid var(--tm-rule)', background: 'rgba(255,255,255,0.02)', fontFamily: 'var(--tm-mono)' }}>
        {[
          ['components', 'Components', recipe.components.length],
          ['bindings',   'Bound Blocks', recipe.boundBlocks.length],
          ['history',    'Version History', recipe.changeLog.length],
        ].map(([id, label, badge]) => (
          <div key={id} onClick={() => setTab(id)} style={{
            padding: '6px 14px', cursor: 'pointer',
            color: tab === id ? 'var(--tm-cyan)' : 'var(--tm-ink-dim)',
            borderBottom: tab === id ? '2px solid var(--tm-cyan)' : '2px solid transparent',
            background: tab === id ? 'rgba(76,201,240,0.05)' : 'transparent',
            fontSize: 10, letterSpacing: '0.08em', textTransform: 'uppercase',
            display: 'flex', alignItems: 'center', gap: 6,
          }}>
            {label}
            {badge > 0 && <span style={{ padding: '0 5px', borderRadius: 2, background: tab === id ? 'rgba(76,201,240,0.18)' : 'rgba(255,255,255,0.06)', fontSize: 9.5, color: tab === id ? 'var(--tm-cyan)' : 'var(--tm-ink-dim)' }}>{badge}</span>}
          </div>
        ))}
      </div>

      <div style={{ flex: 1, overflow: 'auto' }}>
        {tab === 'components' && <RecipeComponents recipe={recipe} />}
        {tab === 'bindings' && <RecipeBindings recipe={recipe} />}
        {tab === 'history' && <RecipeHistory recipe={recipe} />}
      </div>
    </div>
  );
}

function RecipeComponents({ recipe }) {
  return (
    <table className="tm-table">
      <thead>
        <tr>
          <th style={{ width: 24 }}></th>
          <th>Component</th>
          <th>Source · Table / Model</th>
          <th>Overlay · Calibration</th>
          <th>Hash</th>
          <th style={{ width: 60 }}></th>
        </tr>
      </thead>
      <tbody>
        {recipe.components.map(c => (
          <tr key={c.kind} style={{ background: c.changed ? 'rgba(249,200,70,0.04)' : undefined }}>
            <td><Dot tone={KIND_DOT[c.kind] || 'slate'} /></td>
            <td className="tm-mono" style={{ color: 'var(--tm-ink-2)', fontSize: 11 }}>
              {c.label}
              {c.changed && <span className="tm-mono" style={{ color: 'var(--tm-amber)', fontSize: 9, marginLeft: 6, letterSpacing: '0.1em' }}>● MODIFIED</span>}
            </td>
            <td style={{ fontSize: 11, color: 'var(--tm-ink)' }}>{c.source}</td>
            <td className="tm-mono" style={{ fontSize: 10.5, color: c.overlay === '—' ? 'var(--tm-ink-faint)' : 'var(--tm-ink-dim)' }}>{c.overlay}</td>
            <td className="tm-mono" style={{ fontSize: 10, color: c.hash === 'pending' ? 'var(--tm-amber)' : c.hash === 'inherit' || c.hash === 'derived' ? 'var(--tm-violet)' : 'var(--tm-ink-faint)' }}>{c.hash}</td>
            <td><button className="tm-btn tm-btn-ghost" style={{ padding: '2px 8px', fontSize: 9.5 }}>VIEW</button></td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

function RecipeBindings({ recipe }) {
  if (!recipe.boundBlocks.length) {
    return (
      <div style={{ padding: 24, textAlign: 'center', color: 'var(--tm-ink-faint)', fontFamily: 'var(--tm-mono)', fontSize: 11 }}>
        No blocks are currently bound to this recipe.
        {recipe.status === 'draft' && <div style={{ marginTop: 6, fontSize: 10.5 }}>Publish the recipe to make it available for binding.</div>}
        {recipe.status === 'sensitivity' && <div style={{ marginTop: 6, fontSize: 10.5 }}>Sensitivity recipes are applied at run-time, not bound to blocks.</div>}
      </div>
    );
  }
  // Synthesize binding rows
  const rows = recipe.boundBlocks.map((bid, i) => ({
    id: bid,
    name: ({ 'IUL-A': 'IUL Accumulator', 'IUL-B': 'IUL Protection', 'VUL-A': 'VUL Survivor', 'VUL-B': 'VUL Legacy',
      'TERM-10': 'Term · 10yr', 'TERM-20': 'Term · 20yr', 'TERM-30': 'Term · 30yr',
      'WL-A': 'Whole Life · Par', 'WL-B': 'Whole Life · Non-Par',
      'ANN-FIX': 'Fixed Annuity · Deferred', 'ANN-VAR': 'Variable Annuity · GMxB', 'ANN-FIA': 'Fixed Indexed Annuity', 'IUL-C': 'IUL Legacy' })[bid] || bid,
    boundSince: '2026-02-15',
    lastRun: ['14:08 today', 'running', 'yesterday', '2d ago', '3d ago'][i % 5],
    policies: [88042, 42118, 31204, 19872, 204018, 142418, 88020, 68214, 22418][i] || 0,
  }));
  return (
    <table className="tm-table">
      <thead>
        <tr>
          <th>Block</th>
          <th>Name</th>
          <th className="tm-num">Policies</th>
          <th>Bound Since</th>
          <th>Last Run</th>
          <th></th>
        </tr>
      </thead>
      <tbody>
        {rows.map(r => (
          <tr key={r.id}>
            <td><a href="#" onClick={e => e.preventDefault()} className="tm-mono" style={{ color: 'var(--tm-cyan)', textDecoration: 'none', fontSize: 11 }}>↗ {r.id}</a></td>
            <td style={{ fontSize: 11, color: 'var(--tm-ink)' }}>{r.name}</td>
            <td className="tm-num tm-mono">{r.policies.toLocaleString()}</td>
            <td className="tm-mono tm-dim">{r.boundSince}</td>
            <td className="tm-mono" style={{ fontSize: 10.5, color: r.lastRun === 'running' ? 'var(--tm-cyan)' : 'var(--tm-ink-dim)' }}>
              {r.lastRun === 'running' && <Dot tone="lime" pulse />}
              {r.lastRun}
            </td>
            <td><button className="tm-btn tm-btn-ghost" style={{ padding: '2px 8px', fontSize: 9.5 }}>UNBIND</button></td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

function RecipeHistory({ recipe }) {
  return (
    <div style={{ padding: '6px 0' }}>
      {recipe.changeLog.map((c, i) => {
        const current = i === 0;
        return (
          <div key={c.v} style={{
            display: 'grid',
            gridTemplateColumns: '90px 100px 80px 1fr',
            gap: 12,
            padding: '10px 16px',
            borderBottom: '1px solid var(--tm-rule)',
            background: current ? 'rgba(76,201,240,0.03)' : 'transparent',
            borderLeft: current ? '2px solid var(--tm-cyan)' : '2px solid transparent',
          }}>
            <div className="tm-mono" style={{ fontSize: 11, color: current ? 'var(--tm-cyan)' : 'var(--tm-ink-dim)' }}>
              {c.v}
              {current && <div style={{ fontSize: 9, color: 'var(--tm-ink-faint)', letterSpacing: '0.08em', textTransform: 'uppercase', marginTop: 2 }}>current</div>}
            </div>
            <div className="tm-mono tm-dim" style={{ fontSize: 10.5 }}>{c.date}</div>
            <div className="tm-mono" style={{ fontSize: 10.5, color: 'var(--tm-violet)' }}>{c.author}</div>
            <div style={{ fontSize: 11.5, color: 'var(--tm-ink)', lineHeight: 1.5 }}>{c.summary}</div>
          </div>
        );
      })}
    </div>
  );
}

function RecipesView() {
  const [cmdOpen, setCmdOpen] = React.useState(false);
  const [selectedId, setSelectedId] = React.useState('ASM-2026-Q1-v3');
  const [filters, setFilters] = React.useState({ q: '', family: 'ALL', status: 'ALL' });
  const selected = RECIPES.find(r => r.id === selectedId);

  const items = [
    { code: 'DASH', label: 'Back to Terminal Dashboard', hint: 'F1' },
    { code: 'BLK',  label: 'Go to Blocks Catalog', hint: '' },
    { code: 'EXT',  label: 'Go to Extracts', hint: '' },
    { code: 'NEW',  label: 'New recipe draft', hint: '' },
    { code: 'DIFF', label: `Diff ${selectedId} vs. parent`, hint: '' },
    { code: 'PUB',  label: `Publish draft`, hint: '' },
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
          <span>DASH / BLOCKS / <span style={{ color: 'var(--tm-cyan)' }}>RECIPES</span></span>
        </div>
        {['Catalog', 'Extracts', 'Recipes', 'Lineage', 'Archive'].map((t, i) => (
          <div key={t} style={{
            padding: '0 14px', display: 'flex', alignItems: 'center',
            borderRight: '1px solid var(--tm-rule)',
            color: i === 2 ? 'var(--tm-cyan)' : 'var(--tm-ink-dim)',
            borderBottom: i === 2 ? '2px solid var(--tm-cyan)' : 'none',
            background: i === 2 ? 'rgba(76,201,240,0.05)' : 'transparent',
            textTransform: 'uppercase', letterSpacing: '0.08em', fontSize: 10, cursor: 'pointer',
          }}>{t}</div>
        ))}
        <div style={{ marginLeft: 'auto', display: 'flex', alignItems: 'center', gap: 10, padding: '0 14px', color: 'var(--tm-ink-dim)' }}>
          <span className="tm-mono tm-faint" style={{ fontSize: 10 }}>
            {RECIPES.length} recipes · {RECIPES.filter(r => r.status === 'published').length} published · {RECIPES.filter(r => r.status === 'draft').length} draft
          </span>
          <span className="tm-faint">·</span>
          <button className="tm-cmd-hint" onClick={() => setCmdOpen(true)} style={{ background: 'transparent', border: '1px solid var(--tm-rule)', color: 'var(--tm-ink-dim)', padding: '1px 6px', borderRadius: 2, cursor: 'pointer', fontFamily: 'var(--tm-mono)', fontSize: 10 }}>⌘K</button>
        </div>
      </div>

      <div style={{ flex: 1, minHeight: 0, display: 'grid', gridTemplateColumns: '340px 1fr', gap: 1, background: 'var(--tm-rule)' }}>
        <RecipesList selectedId={selectedId} onSelect={setSelectedId} filters={filters} setFilters={setFilters} />
        <RecipeDetail recipe={selected} />
      </div>

      <Footer />
      <CmdK open={cmdOpen} onClose={() => setCmdOpen(false)} items={items} />
    </div>
  );
}

Object.assign(window, { RecipesView });
