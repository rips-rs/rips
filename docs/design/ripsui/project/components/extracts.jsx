// Extracts — master-detail catalog of inforce data extracts.
// Left: filter + list of extracts by quarter/month.
// Right: selected extract detail — per-block breakdown, validation, reverse-lookup to blocks.

const EXTRACTS = [
  {
    id: 'EX-2026Q1-041', asOf: '2026-03-31', cadence: 'Q', received: '2026-04-05 22:14 UTC', loaded: '2026-04-08 18:42 UTC',
    source: 'Admin-Cyberlife · feed A', format: 'parquet', sizeMB: 842,
    checksum: 'sha256:b44e8a921c7f01…d2c4', validation: 'pass',
    status: 'active', records: 756_212,
    blocks: [
      { id: 'IUL-A',  name: 'IUL Accumulator',          recs: 88042,  delta: +212,   newP: 488, term: 276,  faceDelta: '+$84M',  validation: 'pass', inUse: true },
      { id: 'IUL-B',  name: 'IUL Protection',           recs: 42118,  delta: -48,    newP: 182, term: 230,  faceDelta: '−$12M',  validation: 'pass', inUse: true },
      { id: 'VUL-A',  name: 'VUL Survivor',             recs: 31204,  delta: +312,   newP: 620, term: 308,  faceDelta: '+$144M', validation: 'pass', inUse: true },
      { id: 'VUL-B',  name: 'VUL Legacy',               recs: 19872,  delta: -124,   newP:  42, term: 166,  faceDelta: '−$62M',  validation: 'pass', inUse: true },
      { id: 'TERM-10',name: 'Term · 10yr level',        recs: 204018, delta: +1012,  newP: 2418, term: 1406, faceDelta: '+$212M', validation: 'pass', inUse: true },
      { id: 'TERM-20',name: 'Term · 20yr level',        recs: 142418, delta: +884,   newP: 1820, term: 936,  faceDelta: '+$184M', validation: 'pass', inUse: true },
      { id: 'TERM-30',name: 'Term · 30yr level',        recs: 88020,  delta: +442,   newP: 1104, term: 662,  faceDelta: '+$96M',  validation: 'pass', inUse: true },
      { id: 'WL-A',   name: 'Whole Life · Par',         recs: 68214,  delta: +88,    newP: 312, term: 224,  faceDelta: '+$28M',  validation: 'pass', inUse: true },
      { id: 'WL-B',   name: 'Whole Life · Non-Par',     recs: 22418,  delta: +32,    newP: 108, term:  76,  faceDelta: '+$4M',   validation: 'pass', inUse: true },
      { id: 'ANN-FIX',name: 'Fixed Annuity · Deferred', recs: 22418,  delta: +142,   newP: 244, term: 102,  faceDelta: '+$88M',  validation: 'pass', inUse: true },
      { id: 'ANN-FIA',name: 'Fixed Indexed Annuity',    recs: 18202,  delta: +88,    newP: 184, term:  96,  faceDelta: '+$62M',  validation: 'pass', inUse: true },
      { id: 'IUL-C',  name: 'IUL Legacy · 2012–2017',   recs: 31208,  delta: -312,   newP:  12, term: 324,  faceDelta: '−$84M',  validation: 'warn', issue: '12 records over face max · $5M cap',  inUse: false },
      { id: 'ANN-VAR',name: 'Variable Annuity · GMxB',  recs: 14820,  delta: -202,   newP:  22, term: 224,  faceDelta: '−$48M',  validation: 'warn', issue: '3 records outside issue-age 0–90 · flagged', inUse: false },
    ],
  },
  {
    id: 'EX-2026Q1-018-PARTIAL', asOf: '2026-01-31', cadence: 'M', received: '2026-02-05 21:18 UTC', loaded: '2026-02-08 14:12 UTC',
    source: 'Admin-Cyberlife · feed A · PARTIAL (ANN-VAR only)', format: 'parquet', sizeMB: 52,
    checksum: 'sha256:84c2d1e0a8…11f2', validation: 'pass',
    status: 'active', records: 14820,
    blocks: [
      { id: 'ANN-VAR',name: 'Variable Annuity · GMxB',  recs: 14820,  delta: 0,   newP: 0, term: 0, faceDelta: '—', validation: 'pass', inUse: true, note: 'ad-hoc supplemental load · GMxB re-reserve' },
    ],
  },
  {
    id: 'EX-2026Q1-018', asOf: '2026-01-31', cadence: 'Q', received: '2026-02-05 21:18 UTC', loaded: '2026-02-08 14:12 UTC',
    source: 'Admin-Cyberlife · feed A', format: 'parquet', sizeMB: 828,
    checksum: 'sha256:7a2fe104c9…a921', validation: 'pass',
    status: 'superseded', records: 752_408,
    blocks: [
      { id: 'IUL-C',  name: 'IUL Legacy · 2012–2017',   recs: 31520, delta: -88,  newP:  18, term: 106, faceDelta: '−$22M', validation: 'pass', inUse: true },
      { id: 'ANN-VAR',name: 'Variable Annuity · GMxB',  recs: 15022, delta: +42,  newP: 128, term:  86, faceDelta: '+$18M', validation: 'pass', inUse: true },
    ],
  },
  {
    id: 'EX-2025Q4-089', asOf: '2025-12-31', cadence: 'Q', received: '2026-01-06 20:02 UTC', loaded: '2026-01-12 16:20 UTC',
    source: 'Admin-Cyberlife · feed A', format: 'parquet', sizeMB: 814, checksum: 'sha256:44e8a921c7…f01a', validation: 'pass',
    status: 'superseded', records: 748_104, blocks: [],
  },
  {
    id: 'EX-2025Q3-074', asOf: '2025-09-30', cadence: 'Q', received: '2025-10-08 19:42 UTC', loaded: '2025-10-14 10:44 UTC',
    source: 'Admin-Cyberlife · feed A', format: 'parquet', sizeMB: 804, checksum: 'sha256:9c1e8a24…7f01', validation: 'pass',
    status: 'superseded', records: 742_818, blocks: [],
  },
  {
    id: 'EX-2025Q2-062', asOf: '2025-06-30', cadence: 'Q', received: '2025-07-06 20:11 UTC', loaded: '2025-07-12 11:08 UTC',
    source: 'Admin-Cyberlife · feed A', format: 'parquet', sizeMB: 792, checksum: 'sha256:3a4e88c9…2104', validation: 'pass',
    status: 'superseded', records: 738_422, blocks: [],
  },
  {
    id: 'EX-2026M02-R01', asOf: '2026-02-28', cadence: 'M', received: '2026-03-06 22:02 UTC', loaded: '2026-03-08 16:32 UTC',
    source: 'Admin-Cyberlife · feed A · monthly', format: 'parquet', sizeMB: 812, checksum: 'sha256:c82f1ea8…d204', validation: 'fail',
    status: 'rejected', records: 0, blocks: [],
    rejectReason: '4,218 records failed issue-age bounds (<0 or >99) — returned to admin · awaiting corrected file',
  },
];

function ValidationPill({ state }) {
  if (state === 'pass') return <span className="tm-pos tm-mono" style={{ fontSize: 10 }}>✓ pass</span>;
  if (state === 'warn') return <Tag tone="amber">warn</Tag>;
  if (state === 'fail') return <Tag tone="red">fail</Tag>;
  return <span className="tm-faint tm-mono" style={{ fontSize: 10 }}>—</span>;
}

function StatusBadge({ status }) {
  if (status === 'active')     return <Tag tone="pos">active</Tag>;
  if (status === 'superseded') return <Tag tone="slate">superseded</Tag>;
  if (status === 'rejected')   return <Tag tone="red">rejected</Tag>;
  return null;
}

function CadenceBadge({ cadence }) {
  return <span className="tm-mono" style={{ fontSize: 9.5, color: cadence === 'Q' ? 'var(--tm-violet)' : 'var(--tm-cyan)', border: `1px solid ${cadence === 'Q' ? 'rgba(184,146,255,0.3)' : 'rgba(76,201,240,0.3)'}`, padding: '0 4px', borderRadius: 2 }}>{cadence === 'Q' ? 'QRT' : 'MON'}</span>;
}

function ExtractsList({ selectedId, onSelect, filters, setFilters }) {
  const filtered = EXTRACTS.filter(e => {
    if (filters.cadence !== 'ALL' && e.cadence !== filters.cadence) return false;
    if (filters.status === 'ACTIVE' && e.status !== 'active') return false;
    if (filters.status === 'REJECTED' && e.status !== 'rejected') return false;
    if (filters.status === 'SUPER' && e.status !== 'superseded') return false;
    if (filters.q && !(`${e.id} ${e.source}`.toLowerCase().includes(filters.q.toLowerCase()))) return false;
    return true;
  });

  // Group by year-quarter
  const byPeriod = {};
  filtered.forEach(e => {
    const y = e.asOf.slice(0, 4);
    const m = parseInt(e.asOf.slice(5, 7), 10);
    const q = `Q${Math.ceil(m / 3)}`;
    const key = `${y} · ${q}`;
    (byPeriod[key] = byPeriod[key] || []).push(e);
  });

  return (
    <Panel title="Extracts" code="EXT" pad={false}
      right={<span className="tm-faint">{filtered.length} of {EXTRACTS.length}</span>}>
      {/* Filter bar */}
      <div style={{ padding: '8px 10px', borderBottom: '1px solid var(--tm-rule)', display: 'flex', flexDirection: 'column', gap: 8, background: 'rgba(255,255,255,0.015)' }}>
        <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
          <span className="tm-mono tm-faint" style={{ fontSize: 10 }}>▸</span>
          <input
            type="text"
            placeholder="filter by id, source…"
            value={filters.q}
            onChange={e => setFilters({ ...filters, q: e.target.value })}
            style={{ flex: 1, background: 'transparent', border: '1px solid var(--tm-rule)', color: 'var(--tm-ink-2)', padding: '3px 8px', fontFamily: 'var(--tm-mono)', fontSize: 11, outline: 'none' }}
          />
        </div>
        <div style={{ display: 'flex', gap: 4, flexWrap: 'wrap' }}>
          {['ALL', 'Q', 'M'].map(f => (
            <button key={f} onClick={() => setFilters({ ...filters, cadence: f })} className="tm-btn"
              style={{ padding: '2px 8px', fontSize: 9.5,
                color: filters.cadence === f ? 'var(--tm-cyan)' : 'var(--tm-ink-dim)',
                borderColor: filters.cadence === f ? 'var(--tm-cyan)' : 'var(--tm-rule)',
                background: filters.cadence === f ? 'rgba(76,201,240,0.08)' : 'transparent' }}>
              {f === 'ALL' ? 'all' : f === 'Q' ? 'quarterly' : 'monthly'}
            </button>
          ))}
        </div>
        <div style={{ display: 'flex', gap: 4, flexWrap: 'wrap' }}>
          {[
            ['ACTIVE', 'active', 'pos'],
            ['SUPER', 'superseded', 'slate'],
            ['REJECTED', 'rejected', 'red'],
          ].map(([val, label, tone]) => (
            <button key={val} onClick={() => setFilters({ ...filters, status: filters.status === val ? 'ALL' : val })} className="tm-btn"
              style={{ padding: '2px 8px', fontSize: 9.5,
                color: filters.status === val ? `var(--tm-${tone === 'slate' ? 'ink-dim' : tone === 'red' ? 'neg' : 'pos'})` : 'var(--tm-ink-dim)',
                borderColor: filters.status === val ? (tone === 'red' ? 'rgba(255,77,90,0.4)' : tone === 'pos' ? 'rgba(46,194,126,0.4)' : 'var(--tm-rule-2)') : 'var(--tm-rule)' }}>
              {label}
            </button>
          ))}
        </div>
      </div>

      <div style={{ overflow: 'auto', flex: 1 }}>
        {Object.entries(byPeriod).map(([period, rows]) => (
          <div key={period}>
            <div style={{ padding: '5px 10px', background: '#0b0d11', borderBottom: '1px solid var(--tm-rule)', borderTop: '1px solid var(--tm-rule-2)', position: 'sticky', top: 0, zIndex: 1, display: 'flex', alignItems: 'center', gap: 8 }}>
              <span style={{ fontSize: 10, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-cyan)', fontWeight: 600, fontFamily: 'var(--tm-mono)' }}>{period}</span>
              <span className="tm-mono tm-faint" style={{ marginLeft: 'auto', fontSize: 10 }}>{rows.length}</span>
            </div>
            {rows.map(e => {
              const sel = e.id === selectedId;
              return (
                <div key={e.id} onClick={() => onSelect(e.id)} style={{
                  padding: '8px 10px', borderBottom: '1px solid var(--tm-rule)', cursor: 'pointer',
                  background: sel ? 'rgba(76,201,240,0.09)' : 'transparent',
                  borderLeft: sel ? '2px solid var(--tm-cyan)' : '2px solid transparent',
                }}>
                  <div style={{ display: 'flex', alignItems: 'center', gap: 6, marginBottom: 3 }}>
                    <CadenceBadge cadence={e.cadence} />
                    <span className="tm-mono" style={{ fontSize: 10.5, color: sel ? '#fff' : 'var(--tm-violet)' }}>{e.id}</span>
                    <span style={{ marginLeft: 'auto' }}><StatusBadge status={e.status} /></span>
                  </div>
                  <div style={{ display: 'flex', gap: 10, fontFamily: 'var(--tm-mono)', fontSize: 9.5, color: 'var(--tm-ink-faint)', marginBottom: 2 }}>
                    <span>as-of {e.asOf}</span>
                    <span>·</span>
                    <span>{e.records ? e.records.toLocaleString() + ' rec' : '0 rec'}</span>
                    <span>·</span>
                    <span>{e.sizeMB} MB</span>
                  </div>
                  <div style={{ fontFamily: 'var(--tm-mono)', fontSize: 9.5, color: 'var(--tm-ink-faint)' }}>
                    <ValidationPill state={e.validation} />
                    <span style={{ marginLeft: 6 }}>{e.blocks.length} block{e.blocks.length !== 1 ? 's' : ''}</span>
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

function ExtractDetail({ extract }) {
  if (!extract) return null;
  const rejected = extract.status === 'rejected';
  const [tab, setTab] = React.useState('blocks');

  return (
    <div style={{ display: 'flex', flexDirection: 'column', height: '100%', background: 'var(--tm-panel)' }}>
      {/* Header */}
      <div style={{ padding: '12px 16px', borderBottom: '1px solid var(--tm-rule-2)', background: 'var(--tm-bg-2)' }}>
        <div style={{ display: 'flex', alignItems: 'center', gap: 10, marginBottom: 4 }}>
          <CadenceBadge cadence={extract.cadence} />
          <span className="tm-mono" style={{ fontSize: 15, color: '#fff', letterSpacing: '0.04em' }}>{extract.id}</span>
          <StatusBadge status={extract.status} />
          <ValidationPill state={extract.validation} />
          <div style={{ marginLeft: 'auto', display: 'flex', gap: 6 }}>
            {!rejected && <button className="tm-btn">COMPARE</button>}
            {!rejected && <button className="tm-btn tm-btn-ghost">DOWNLOAD</button>}
            {rejected && <button className="tm-btn tm-btn-danger">PURGE</button>}
            {rejected && <button className="tm-btn" style={{ color: 'var(--tm-cyan)', borderColor: 'rgba(76,201,240,0.4)' }}>REQUEST REDO</button>}
            <button className="tm-btn tm-btn-ghost">LINEAGE</button>
          </div>
        </div>
        <div style={{ fontSize: 14, color: 'var(--tm-ink-2)', fontWeight: 600, marginBottom: 4 }}>
          As-of {extract.asOf} · {extract.cadence === 'Q' ? 'Quarterly' : 'Monthly'} extract
          {extract.source.includes('PARTIAL') && <span className="tm-mono tm-amber" style={{ marginLeft: 8, fontSize: 11 }}>· partial</span>}
        </div>
        <div className="tm-mono tm-faint" style={{ fontSize: 10 }}>
          {extract.source} · {extract.format} · {extract.sizeMB} MB
        </div>
      </div>

      {/* Reject banner */}
      {rejected && (
        <div style={{ padding: '10px 16px', background: 'rgba(255,77,90,0.08)', borderBottom: '1px solid rgba(255,77,90,0.25)', display: 'flex', alignItems: 'flex-start', gap: 10 }}>
          <span className="tm-neg tm-mono" style={{ fontSize: 11, marginTop: 1 }}>✕</span>
          <div style={{ flex: 1 }}>
            <div style={{ fontSize: 11, color: 'var(--tm-neg)', fontWeight: 600, letterSpacing: '0.08em', textTransform: 'uppercase', marginBottom: 3 }}>Extract rejected · not available for use</div>
            <div className="tm-mono" style={{ fontSize: 11, color: 'var(--tm-ink)' }}>{extract.rejectReason}</div>
          </div>
        </div>
      )}

      {/* KPI strip */}
      <div className="tm-kpi-row" style={{ borderBottom: '1px solid var(--tm-rule)' }}>
        {[
          ['Records', extract.records.toLocaleString(), '', 'ink-2'],
          ['Blocks',  extract.blocks.length, '', 'cyan'],
          ['Blocks using', extract.blocks.filter(b => b.inUse).length, ` of ${extract.blocks.length}`, 'lime'],
          ['Net Δ records', extract.blocks.length ? (extract.blocks.reduce((s, b) => s + b.delta, 0) >= 0 ? '+' : '') + extract.blocks.reduce((s, b) => s + b.delta, 0).toLocaleString() : '—', '', 'ink-2'],
        ].map(([l, v, u, c], i) => (
          <div key={i} className="tm-kpi">
            <div className="tm-kpi-label">{l}</div>
            <div className="tm-kpi-val" style={{ color: `var(--tm-${c})` }}>
              {v}{u && <span className="tm-kpi-unit">{u}</span>}
            </div>
          </div>
        ))}
      </div>

      {/* Metadata grid */}
      <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', borderBottom: '1px solid var(--tm-rule)' }}>
        <div style={{ padding: '10px 16px', borderRight: '1px solid var(--tm-rule)' }}>
          <div style={{ fontSize: 9.5, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontWeight: 600, marginBottom: 6 }}>Timeline</div>
          <table style={{ width: '100%', fontFamily: 'var(--tm-mono)', fontSize: 11 }}>
            <tbody>
              {[
                ['As-of date', extract.asOf],
                ['Received',   extract.received],
                ['Loaded',     rejected ? <span className="tm-faint">— not loaded</span> : extract.loaded],
                ['Cadence',    extract.cadence === 'Q' ? 'Quarterly' : 'Monthly'],
              ].map(([k, v]) => (
                <tr key={k}><td style={{ color: 'var(--tm-ink-faint)', padding: '2px 8px 2px 0', width: 110 }}>{k}</td><td style={{ color: 'var(--tm-ink)', padding: '2px 0' }}>{v}</td></tr>
              ))}
            </tbody>
          </table>
        </div>
        <div style={{ padding: '10px 16px' }}>
          <div style={{ fontSize: 9.5, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontWeight: 600, marginBottom: 6 }}>Integrity</div>
          <table style={{ width: '100%', fontFamily: 'var(--tm-mono)', fontSize: 11 }}>
            <tbody>
              {[
                ['Checksum', <span style={{ color: 'var(--tm-ink-dim)', fontSize: 10.5 }}>{extract.checksum}</span>],
                ['Source',   extract.source],
                ['Format',   extract.format],
                ['Size',     `${extract.sizeMB} MB`],
              ].map(([k, v]) => (
                <tr key={k}><td style={{ color: 'var(--tm-ink-faint)', padding: '2px 8px 2px 0', width: 110 }}>{k}</td><td style={{ color: 'var(--tm-ink)', padding: '2px 0' }}>{v}</td></tr>
              ))}
            </tbody>
          </table>
        </div>
      </div>

      {/* Tab strip */}
      <div style={{ display: 'flex', borderBottom: '1px solid var(--tm-rule)', background: 'rgba(255,255,255,0.02)', fontFamily: 'var(--tm-mono)' }}>
        {[
          ['blocks',     'Block Breakdown', extract.blocks.length],
          ['validation', 'Validation Summary', extract.blocks.filter(b => b.validation !== 'pass').length],
          ['consumers',  'Consumers', extract.blocks.filter(b => b.inUse).length],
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
        {tab === 'blocks' && <BlockBreakdown extract={extract} />}
        {tab === 'validation' && <ValidationSummary extract={extract} />}
        {tab === 'consumers' && <ConsumersView extract={extract} />}
      </div>
    </div>
  );
}

function BlockBreakdown({ extract }) {
  if (!extract.blocks.length) {
    return (
      <div style={{ padding: 24, textAlign: 'center', color: 'var(--tm-ink-faint)', fontFamily: 'var(--tm-mono)', fontSize: 11 }}>
        No per-block breakdown available for this extract.
      </div>
    );
  }
  return (
    <table className="tm-table">
      <thead>
        <tr>
          <th>In Use</th>
          <th>Block</th>
          <th>Name</th>
          <th className="tm-num">Records</th>
          <th className="tm-num">Δ vs prior</th>
          <th className="tm-num">New</th>
          <th className="tm-num">Term</th>
          <th className="tm-num">Δ face</th>
          <th>Validation</th>
        </tr>
      </thead>
      <tbody>
        {extract.blocks.map(b => (
          <tr key={b.id}>
            <td>{b.inUse
              ? <span className="tm-pos tm-mono" style={{ fontSize: 10 }}>● used</span>
              : <span className="tm-faint tm-mono" style={{ fontSize: 10 }}>○ unused</span>}</td>
            <td><a href="#" onClick={e => e.preventDefault()} className="tm-mono" style={{ color: 'var(--tm-cyan)', textDecoration: 'none', fontSize: 11 }}>↗ {b.id}</a></td>
            <td style={{ fontSize: 11, color: 'var(--tm-ink)' }}>{b.name}</td>
            <td className="tm-num tm-mono">{b.recs.toLocaleString()}</td>
            <td className="tm-num tm-mono" style={{ color: b.delta > 0 ? 'var(--tm-pos)' : b.delta < 0 ? 'var(--tm-neg)' : 'var(--tm-ink-dim)' }}>
              {b.delta === 0 ? '—' : (b.delta > 0 ? '+' : '') + b.delta.toLocaleString()}
            </td>
            <td className="tm-num tm-mono tm-dim">{b.newP ? '+' + b.newP.toLocaleString() : '—'}</td>
            <td className="tm-num tm-mono tm-dim">{b.term ? '−' + b.term.toLocaleString() : '—'}</td>
            <td className="tm-num tm-mono" style={{ color: b.faceDelta.startsWith('+') ? 'var(--tm-pos)' : b.faceDelta.startsWith('−') ? 'var(--tm-neg)' : 'var(--tm-ink-dim)' }}>{b.faceDelta}</td>
            <td>
              {b.validation === 'pass' && <span className="tm-pos tm-mono" style={{ fontSize: 10 }}>✓</span>}
              {b.validation === 'warn' && <span style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}><Tag tone="amber">warn</Tag><span className="tm-mono tm-dim" style={{ fontSize: 10 }}>{b.issue}</span></span>}
              {b.validation === 'fail' && <Tag tone="red">fail</Tag>}
            </td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

function ValidationSummary({ extract }) {
  const rules = [
    { rule: 'Schema conformance',    applies: 'all blocks',       result: 'pass', detail: 'all columns present, types match' },
    { rule: 'Issue age bounds',      applies: '0 ≤ age ≤ 90',     result: extract.blocks.some(b => b.issue && b.issue.includes('age')) ? 'warn' : 'pass', detail: extract.blocks.filter(b => b.issue && b.issue.includes('age')).map(b => `${b.id}: ${b.issue}`).join(' · ') || 'all records in range' },
    { rule: 'Face amount bounds',    applies: '$10K ≤ face ≤ block max', result: extract.blocks.some(b => b.issue && b.issue.includes('face')) ? 'warn' : 'pass', detail: extract.blocks.filter(b => b.issue && b.issue.includes('face')).map(b => `${b.id}: ${b.issue}`).join(' · ') || 'all records in range' },
    { rule: 'Policy status',         applies: 'inforce | paid-up', result: 'pass', detail: 'no terminated records in inforce feed' },
    { rule: 'Block assignment',      applies: 'each record has block_id', result: 'pass', detail: 'all records assigned to a known block' },
    { rule: 'Duplicate policy keys', applies: 'no duplicates',    result: 'pass', detail: '0 duplicate keys detected' },
    { rule: 'Currency',              applies: 'USD',              result: 'pass', detail: 'single currency confirmed' },
    { rule: 'Gender code',           applies: 'M | F | U',        result: 'pass', detail: 'all codes valid' },
  ];
  return (
    <div>
      <div style={{ padding: '8px 16px', background: 'rgba(255,255,255,0.015)', borderBottom: '1px solid var(--tm-rule)', fontFamily: 'var(--tm-mono)', fontSize: 10.5, color: 'var(--tm-ink-dim)' }}>
        Validation confined to product/block-defined constraints.
        <span className="tm-faint"> Upstream schema + reconciliation validation is performed by the admin feed prior to delivery.</span>
      </div>
      <table className="tm-table">
        <thead>
          <tr>
            <th style={{ width: 32 }}></th>
            <th>Rule</th>
            <th>Applies</th>
            <th>Detail</th>
          </tr>
        </thead>
        <tbody>
          {rules.map(r => (
            <tr key={r.rule}>
              <td>
                {r.result === 'pass' && <span className="tm-pos tm-mono" style={{ fontSize: 10 }}>✓</span>}
                {r.result === 'warn' && <Tag tone="amber">warn</Tag>}
                {r.result === 'fail' && <Tag tone="red">fail</Tag>}
              </td>
              <td style={{ fontSize: 11.5, color: 'var(--tm-ink)' }}>{r.rule}</td>
              <td className="tm-mono tm-dim" style={{ fontSize: 10.5 }}>{r.applies}</td>
              <td className="tm-mono" style={{ fontSize: 10.5, color: r.result === 'warn' ? 'var(--tm-amber)' : 'var(--tm-ink-dim)' }}>{r.detail}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function ConsumersView({ extract }) {
  const consumers = extract.blocks.filter(b => b.inUse);
  const ignored = extract.blocks.filter(b => !b.inUse);
  return (
    <div>
      <div style={{ padding: '10px 16px', borderBottom: '1px solid var(--tm-rule)' }}>
        <div style={{ fontSize: 9.5, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontWeight: 600, marginBottom: 8 }}>
          Consuming Blocks · {consumers.length}
        </div>
        {consumers.length === 0 && <div className="tm-faint tm-mono" style={{ fontSize: 11 }}>No blocks are currently using this extract.</div>}
        <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
          {consumers.map(b => (
            <div key={b.id} style={{ display: 'grid', gridTemplateColumns: '110px 1fr auto', gap: 10, padding: '6px 10px', background: 'rgba(46,194,126,0.05)', border: '1px solid rgba(46,194,126,0.2)', alignItems: 'center' }}>
              <a href="#" onClick={e => e.preventDefault()} className="tm-mono" style={{ color: 'var(--tm-cyan)', fontSize: 11, textDecoration: 'none' }}>↗ {b.id}</a>
              <span style={{ fontSize: 11, color: 'var(--tm-ink)' }}>{b.name}</span>
              <span className="tm-mono tm-dim" style={{ fontSize: 10.5 }}>{b.recs.toLocaleString()} rec</span>
            </div>
          ))}
        </div>
      </div>
      {ignored.length > 0 && (
        <div style={{ padding: '10px 16px' }}>
          <div style={{ fontSize: 9.5, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontWeight: 600, marginBottom: 8 }}>
            Not Using · {ignored.length}
            <span className="tm-faint tm-mono" style={{ fontSize: 9.5, textTransform: 'none', letterSpacing: 0, marginLeft: 8 }}>
              · records present in extract but block is bound to a different as-of
            </span>
          </div>
          <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
            {ignored.map(b => (
              <div key={b.id} style={{ display: 'grid', gridTemplateColumns: '110px 1fr auto', gap: 10, padding: '6px 10px', border: '1px dashed var(--tm-rule-2)', alignItems: 'center' }}>
                <a href="#" onClick={e => e.preventDefault()} className="tm-mono" style={{ color: 'var(--tm-cyan)', fontSize: 11, textDecoration: 'none' }}>↗ {b.id}</a>
                <span style={{ fontSize: 11, color: 'var(--tm-ink-dim)' }}>{b.name}</span>
                <span className="tm-mono tm-faint" style={{ fontSize: 10.5 }}>{b.recs.toLocaleString()} rec · bypassed</span>
              </div>
            ))}
          </div>
        </div>
      )}
    </div>
  );
}

function ExtractsView() {
  const [cmdOpen, setCmdOpen] = React.useState(false);
  const [selectedId, setSelectedId] = React.useState('EX-2026Q1-041');
  const [filters, setFilters] = React.useState({ q: '', cadence: 'ALL', status: 'ALL' });
  const selected = EXTRACTS.find(e => e.id === selectedId);

  const items = [
    { code: 'DASH', label: 'Back to Terminal Dashboard', hint: 'F1' },
    { code: 'BLK',  label: 'Go to Blocks Catalog', hint: '' },
    { code: 'CMP',  label: `Compare ${selectedId} to prior`, hint: '' },
    { code: 'LOAD', label: 'Load new extract', hint: '' },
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
          <span>DASH / BLOCKS / <span style={{ color: 'var(--tm-cyan)' }}>EXTRACTS</span></span>
        </div>
        {['Catalog', 'Extracts', 'Recipes', 'Lineage', 'Archive'].map((t, i) => (
          <div key={t} style={{
            padding: '0 14px', display: 'flex', alignItems: 'center',
            borderRight: '1px solid var(--tm-rule)',
            color: i === 1 ? 'var(--tm-cyan)' : 'var(--tm-ink-dim)',
            borderBottom: i === 1 ? '2px solid var(--tm-cyan)' : 'none',
            background: i === 1 ? 'rgba(76,201,240,0.05)' : 'transparent',
            textTransform: 'uppercase', letterSpacing: '0.08em', fontSize: 10, cursor: 'pointer',
          }}>{t}</div>
        ))}
        <div style={{ marginLeft: 'auto', display: 'flex', alignItems: 'center', gap: 10, padding: '0 14px', color: 'var(--tm-ink-dim)' }}>
          <span className="tm-mono tm-faint" style={{ fontSize: 10 }}>{EXTRACTS.length} extracts · {EXTRACTS.filter(e => e.status === 'active').length} active</span>
          <span className="tm-faint">·</span>
          <button className="tm-cmd-hint" onClick={() => setCmdOpen(true)} style={{ background: 'transparent', border: '1px solid var(--tm-rule)', color: 'var(--tm-ink-dim)', padding: '1px 6px', borderRadius: 2, cursor: 'pointer', fontFamily: 'var(--tm-mono)', fontSize: 10 }}>⌘K</button>
        </div>
      </div>

      <div style={{ flex: 1, minHeight: 0, display: 'grid', gridTemplateColumns: '340px 1fr', gap: 1, background: 'var(--tm-rule)' }}>
        <ExtractsList selectedId={selectedId} onSelect={setSelectedId} filters={filters} setFilters={setFilters} />
        <ExtractDetail extract={selected} />
      </div>

      <Footer />
      <CmdK open={cmdOpen} onClose={() => setCmdOpen(false)} items={items} />
    </div>
  );
}

Object.assign(window, { ExtractsView });
