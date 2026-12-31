// Lineage — provenance DAG across Extracts → Blocks → Recipes → Jobs → Outputs.
// Left: node browser filtered by type. Center: DAG graph canvas with upstream/downstream highlighting.
// Bottom: selected-node inspector (metadata + events timeline).

// ── Node graph (synthetic but internally consistent) ─────────────────
// Columns: 0 extract · 1 block · 2 recipe · 3 job · 4 output · 5 report
const LIN_NODES = [
  // Extracts (col 0)
  { id: 'EX-2026Q1-041',          type: 'extract', label: 'EX-2026Q1-041',          sub: 'Admin-Cyberlife Q1', asOf: '2026-03-31',   col: 0, row: 1,  status: 'active' },
  { id: 'EX-2026Q1-018-PARTIAL',  type: 'extract', label: 'EX-2026Q1-018-PARTIAL',  sub: 'GMxB re-reserve',    asOf: '2026-01-31',   col: 0, row: 3,  status: 'active' },
  { id: 'EX-2025Q4-089',          type: 'extract', label: 'EX-2025Q4-089',          sub: 'Q4 baseline',         asOf: '2025-12-31',   col: 0, row: 5,  status: 'superseded' },

  // Blocks (col 1)
  { id: 'IUL-A',                   type: 'block',   label: 'IUL-A',                  sub: 'IUL Accumulator',     col: 1, row: 0.5, status: 'active' },
  { id: 'IUL-B',                   type: 'block',   label: 'IUL-B',                  sub: 'IUL Protection',      col: 1, row: 1.5, status: 'active' },
  { id: 'VUL-A',                   type: 'block',   label: 'VUL-A',                  sub: 'VUL Survivor',        col: 1, row: 2.5, status: 'active' },
  { id: 'ANN-VAR',                 type: 'block',   label: 'ANN-VAR',                sub: 'VA · GMxB',           col: 1, row: 3.5, status: 'active' },
  { id: 'IUL-C',                   type: 'block',   label: 'IUL-C',                  sub: 'IUL Legacy · warn',   col: 1, row: 5,   status: 'warn' },

  // Recipes (col 2)
  { id: 'ASM-2026-Q1-v3',          type: 'recipe',  label: 'ASM-2026-Q1-v3',         sub: 'Life · Q1 refresh',   col: 2, row: 1,   status: 'published' },
  { id: 'ASM-2026-Q1-v3-ANN',      type: 'recipe',  label: 'ASM-2026-Q1-v3-ANN',     sub: 'Annuity · Q1',        col: 2, row: 3.5, status: 'published' },
  { id: 'ASM-SENS-MORT-PLUS10',    type: 'recipe',  label: 'ASM-SENS-MORT-PLUS10',   sub: '+10% mortality',      col: 2, row: 5,   status: 'sensitivity' },

  // Jobs (col 3)
  { id: 'J-4821',                  type: 'job',     label: 'J-4821',                 sub: 'Q2 STAT Val · IUL-A', col: 3, row: 0.5, status: 'running' },
  { id: 'J-4820',                  type: 'job',     label: 'J-4820',                 sub: 'GAAP LDTI · Term-04', col: 3, row: 2,   status: 'running' },
  { id: 'J-4817',                  type: 'job',     label: 'J-4817',                 sub: 'Sens Mort +10%',      col: 3, row: 5,   status: 'completed' },
  { id: 'J-4818',                  type: 'job',     label: 'J-4818',                 sub: 'AIRG Outer · GUL',    col: 3, row: 3.5, status: 'running' },

  // Outputs (col 4)
  { id: 'OUT-Q1-STAT-IUL-A',       type: 'output',  label: 'OUT-Q1-STAT-IUL-A',      sub: 'STAT reserve · IUL-A',col: 4, row: 0.5, status: 'current' },
  { id: 'OUT-Q1-GAAP-IUL-A',       type: 'output',  label: 'OUT-Q1-GAAP-IUL-A',      sub: 'GAAP LDTI · IUL-A',   col: 4, row: 1.4, status: 'current' },
  { id: 'OUT-Q1-STAT-ANN-VAR',     type: 'output',  label: 'OUT-Q1-STAT-ANN-VAR',    sub: 'CTE70 · ANN-VAR',     col: 4, row: 3.5, status: 'current' },
  { id: 'OUT-SENS-MORT10-IUL-A',   type: 'output',  label: 'OUT-SENS-MORT10',        sub: 'Shock · mortality',   col: 4, row: 5,   status: 'current' },

  // Reports (col 5)
  { id: 'RPT-10Q-2026Q1',          type: 'report',  label: 'RPT-10Q-2026Q1',         sub: 'SEC 10-Q · Q1 2026',  col: 5, row: 1,   status: 'filed' },
  { id: 'RPT-SENS-BOARD-APR',      type: 'report',  label: 'RPT-SENS-BOARD-APR',     sub: 'Board · April pack',  col: 5, row: 4,   status: 'draft' },
];

// Edges — directed upstream → downstream
const LIN_EDGES = [
  // extract → block
  ['EX-2026Q1-041', 'IUL-A'], ['EX-2026Q1-041', 'IUL-B'], ['EX-2026Q1-041', 'VUL-A'], ['EX-2026Q1-041', 'ANN-VAR'], ['EX-2026Q1-041', 'IUL-C'],
  ['EX-2026Q1-018-PARTIAL', 'ANN-VAR'],
  ['EX-2025Q4-089', 'IUL-C'],

  // recipe → block (binding)
  ['ASM-2026-Q1-v3', 'IUL-A'], ['ASM-2026-Q1-v3', 'IUL-B'], ['ASM-2026-Q1-v3', 'VUL-A'],
  ['ASM-2026-Q1-v3-ANN', 'ANN-VAR'],
  ['ASM-SENS-MORT-PLUS10', 'IUL-A'],

  // block → job
  ['IUL-A', 'J-4821'],
  ['VUL-A', 'J-4820'], ['IUL-B', 'J-4820'],
  ['ANN-VAR', 'J-4818'],
  ['IUL-A', 'J-4817'],

  // recipe → job (assumption binding)
  ['ASM-2026-Q1-v3', 'J-4821'], ['ASM-2026-Q1-v3', 'J-4820'],
  ['ASM-2026-Q1-v3-ANN', 'J-4818'],
  ['ASM-SENS-MORT-PLUS10', 'J-4817'],

  // job → output
  ['J-4821', 'OUT-Q1-STAT-IUL-A'],
  ['J-4820', 'OUT-Q1-GAAP-IUL-A'],
  ['J-4818', 'OUT-Q1-STAT-ANN-VAR'],
  ['J-4817', 'OUT-SENS-MORT10-IUL-A'],

  // output → report
  ['OUT-Q1-STAT-IUL-A', 'RPT-10Q-2026Q1'],
  ['OUT-Q1-GAAP-IUL-A', 'RPT-10Q-2026Q1'],
  ['OUT-Q1-STAT-ANN-VAR', 'RPT-10Q-2026Q1'],
  ['OUT-SENS-MORT10-IUL-A', 'RPT-SENS-BOARD-APR'],
];

const TYPE_META = {
  extract: { label: 'Extract',  tone: 'cyan',    glyph: '▢', hex: '#4cc9f0' },
  block:   { label: 'Block',    tone: 'lime',    glyph: '◆', hex: '#a7e05e' },
  recipe:  { label: 'Recipe',   tone: 'violet',  glyph: '❖', hex: '#b892ff' },
  job:     { label: 'Job',      tone: 'amber',   glyph: '▶', hex: '#f9c846' },
  output:  { label: 'Output',   tone: 'magenta', glyph: '●', hex: '#ff5d8f' },
  report:  { label: 'Report',   tone: 'orange',  glyph: '◼', hex: '#ff9f47' },
};

// Metadata bundles keyed by node id
const LIN_META = {
  'EX-2026Q1-041': [
    ['Source',   'Admin-Cyberlife · feed A'],
    ['Received', '2026-04-05 22:14 UTC'],
    ['Loaded',   '2026-04-08 18:42 UTC'],
    ['Records',  '756,212'],
    ['Checksum', 'sha256:b44e8a921c7f01…d2c4'],
    ['Validation', 'pass (8/8 rules)'],
  ],
  'IUL-A': [
    ['Family',   'Indexed Universal Life'],
    ['Policies', '88,042'],
    ['Face',     '$24.18 B'],
    ['AV',       '$3.41 B'],
    ['Bound recipe', 'ASM-2026-Q1-v3'],
    ['Extract',  'EX-2026Q1-041'],
  ],
  'ASM-2026-Q1-v3': [
    ['Version',   'v3'],
    ['Published', '2026-02-15 09:41 UTC'],
    ['By',        'mjg'],
    ['Effective', '2026-01-01'],
    ['Bases',     'STAT · GAAP · US-CAP'],
    ['Components','6 (mortality, lapse, interest, expense, behavior, reinsurance)'],
  ],
  'J-4821': [
    ['Status',    'running · phase 4/6'],
    ['Started',   '13:21:44'],
    ['ETA',       '00:11:42'],
    ['Scenarios', '1,024 / 1,024'],
    ['Worker',    'wrk-07 · mtl · M3 Ultra'],
    ['Owner',     'mjg'],
  ],
  'OUT-Q1-STAT-IUL-A': [
    ['Type',      'Statutory reserve'],
    ['Basis',     'STAT'],
    ['As-of',     '2026-03-31'],
    ['Reserve',   '$412.8 M'],
    ['Δ prior',   '+$2.4 M (+0.58%)'],
    ['Hash',      'sha256:9c1e…7f01'],
  ],
  'RPT-10Q-2026Q1': [
    ['Form',      'SEC 10-Q'],
    ['Period',    'Q1 2026'],
    ['Filed',     '2026-04-21 17:02 UTC'],
    ['Pages',     '84'],
    ['Schedules', 'II (reserves), IV (sens), VI (cap)'],
    ['Certifier', 'Chief Actuary · committee minute 2026-04-18'],
  ],
};

// Event timelines
const LIN_EVENTS = {
  'EX-2026Q1-041': [
    { t: '2026-04-05 22:14', lvl: 'info', msg: 'received from admin feed · 842 MB parquet' },
    { t: '2026-04-06 02:18', lvl: 'info', msg: 'schema validated · 76 columns · all types OK' },
    { t: '2026-04-06 04:41', lvl: 'info', msg: 'policy key dedup · 0 duplicates found' },
    { t: '2026-04-08 18:42', lvl: 'info', msg: 'loaded into warehouse · materialized 13 block tables' },
    { t: '2026-04-08 18:44', lvl: 'warn', msg: 'IUL-C · 12 records over face max — flagged, block bypassed' },
  ],
  'IUL-A': [
    { t: '2026-04-08 18:42', lvl: 'info', msg: 'bound to extract EX-2026Q1-041' },
    { t: '2026-04-08 19:02', lvl: 'info', msg: 'snapshot created · 88,042 inforce records' },
    { t: '2026-04-19 11:14', lvl: 'info', msg: 'assumption binding refreshed · ASM-2026-Q1-v3' },
    { t: '2026-04-22 13:21', lvl: 'info', msg: 'consumed by J-4821 (Q2 STAT Val)' },
  ],
  'ASM-2026-Q1-v3': [
    { t: '2026-02-12 14:08', lvl: 'info', msg: 'actuary sign-off · mjg' },
    { t: '2026-02-14 10:22', lvl: 'info', msg: 'peer review · ehk' },
    { t: '2026-02-15 09:41', lvl: 'info', msg: 'committee approval (ALM) · published v3' },
    { t: '2026-02-15 09:42', lvl: 'info', msg: 'bound to 9 blocks (life family)' },
  ],
  'J-4821': [
    { t: '13:21:44', lvl: 'info', msg: 'queued · recipe ASM-2026-Q1-v3 · block IUL-A' },
    { t: '13:21:48', lvl: 'info', msg: 'dispatched · wrk-07 · GPU hybrid' },
    { t: '13:38:02', lvl: 'info', msg: 'phase 4/6 · asset roll-forward begun' },
    { t: '14:08:16', lvl: 'warn', msg: 'S41010 sign flip · m=287 · continuing' },
  ],
  'OUT-Q1-STAT-IUL-A': [
    { t: '2026-04-22 14:20', lvl: 'info', msg: 'written by J-4821 · 412.8 M reserve' },
    { t: '2026-04-22 14:22', lvl: 'info', msg: 'consistency check OK · Δ prior +$2.4 M' },
    { t: '2026-04-22 14:24', lvl: 'info', msg: 'available for report consumption' },
  ],
  'RPT-10Q-2026Q1': [
    { t: '2026-04-20 16:02', lvl: 'info', msg: 'all upstream outputs frozen for reporting' },
    { t: '2026-04-21 09:14', lvl: 'info', msg: 'schedules generated · 3 of 3' },
    { t: '2026-04-21 15:40', lvl: 'info', msg: 'committee minute recorded · certifier signed' },
    { t: '2026-04-21 17:02', lvl: 'info', msg: 'filed with SEC · confirmation #EDG-442181' },
  ],
};

// Build adjacency maps once
const LIN_UP = {};   // id → [upstream ids]
const LIN_DOWN = {}; // id → [downstream ids]
LIN_NODES.forEach(n => { LIN_UP[n.id] = []; LIN_DOWN[n.id] = []; });
LIN_EDGES.forEach(([a, b]) => { LIN_DOWN[a].push(b); LIN_UP[b].push(a); });

// BFS over adjacency
function lin_bfs(startId, adj) {
  const seen = new Set([startId]);
  const q = [startId];
  while (q.length) {
    const x = q.shift();
    (adj[x] || []).forEach(n => { if (!seen.has(n)) { seen.add(n); q.push(n); } });
  }
  return seen;
}

// ── Left: node browser ───────────────────────────────────────────────
function LineageBrowser({ selectedId, onSelect, filter, setFilter }) {
  const counts = {};
  LIN_NODES.forEach(n => counts[n.type] = (counts[n.type] || 0) + 1);
  const shown = filter === 'ALL' ? LIN_NODES : LIN_NODES.filter(n => n.type === filter);

  // Group by type
  const byType = {};
  shown.forEach(n => { (byType[n.type] = byType[n.type] || []).push(n); });
  const typeOrder = ['extract', 'block', 'recipe', 'job', 'output', 'report'];

  return (
    <Panel title="Lineage Index" code="LIN" pad={false}
      right={<span className="tm-faint">{shown.length} of {LIN_NODES.length}</span>}>
      <div style={{ padding: '8px 10px', borderBottom: '1px solid var(--tm-rule)', background: 'rgba(255,255,255,0.015)' }}>
        <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4 }}>
          {[['ALL', 'all', null], ...typeOrder.map(t => [t.toUpperCase(), TYPE_META[t].label.toLowerCase(), t])].map(([val, lbl, t]) => {
            const active = filter === val;
            const tone = t ? TYPE_META[t].tone : 'cyan';
            return (
              <button key={val} onClick={() => setFilter(val)} className="tm-btn"
                style={{
                  padding: '2px 8px', fontSize: 9.5,
                  color: active ? `var(--tm-${tone})` : 'var(--tm-ink-dim)',
                  borderColor: active ? `var(--tm-${tone})` : 'var(--tm-rule)',
                  background: active ? `rgba(255,255,255,0.04)` : 'transparent',
                }}>
                {lbl}{t ? <span style={{ marginLeft: 4, color: 'var(--tm-ink-faint)' }}>{counts[t] || 0}</span> : null}
              </button>
            );
          })}
        </div>
      </div>

      <div style={{ overflow: 'auto', flex: 1 }}>
        {typeOrder.filter(t => byType[t]).map(t => {
          const meta = TYPE_META[t];
          return (
            <div key={t}>
              <div style={{ padding: '5px 10px', background: '#0b0d11', borderBottom: '1px solid var(--tm-rule)', borderTop: '1px solid var(--tm-rule-2)', position: 'sticky', top: 0, zIndex: 1, display: 'flex', alignItems: 'center', gap: 8 }}>
                <span style={{ color: meta.hex, fontFamily: 'var(--tm-mono)', fontSize: 10 }}>{meta.glyph}</span>
                <span style={{ fontSize: 10, letterSpacing: '0.12em', textTransform: 'uppercase', color: meta.hex, fontWeight: 600, fontFamily: 'var(--tm-mono)' }}>{meta.label}s</span>
                <span className="tm-mono tm-faint" style={{ marginLeft: 'auto', fontSize: 10 }}>{byType[t].length}</span>
              </div>
              {byType[t].map(n => {
                const sel = n.id === selectedId;
                return (
                  <div key={n.id} onClick={() => onSelect(n.id)} style={{
                    padding: '6px 10px', borderBottom: '1px solid var(--tm-rule)', cursor: 'pointer',
                    background: sel ? 'rgba(76,201,240,0.09)' : 'transparent',
                    borderLeft: sel ? `2px solid ${meta.hex}` : '2px solid transparent',
                  }}>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                      <span className="tm-mono" style={{ fontSize: 10.5, color: sel ? '#fff' : meta.hex }}>{n.label}</span>
                      <span style={{ marginLeft: 'auto', fontFamily: 'var(--tm-mono)', fontSize: 9.5, color: 'var(--tm-ink-faint)' }}>
                        ↑{LIN_UP[n.id].length} ↓{LIN_DOWN[n.id].length}
                      </span>
                    </div>
                    <div style={{ fontSize: 10.5, color: 'var(--tm-ink-dim)', marginTop: 2, fontFamily: 'var(--tm-mono)' }}>{n.sub}</div>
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

// ── Graph canvas ─────────────────────────────────────────────────────
function LineageGraph({ selectedId, onSelect, mode }) {
  const upstream   = React.useMemo(() => lin_bfs(selectedId, LIN_UP),   [selectedId]);
  const downstream = React.useMemo(() => lin_bfs(selectedId, LIN_DOWN), [selectedId]);

  // Canvas dims
  const W = 960, H = 720;
  const cols = 6;
  const marginX = 90, marginY = 40;
  const colW = (W - 2 * marginX) / (cols - 1);
  const rowH = 112; // node spacing

  const nodeW = 148, nodeH = 46;

  const pos = {};
  LIN_NODES.forEach(n => {
    pos[n.id] = { x: marginX + n.col * colW, y: marginY + n.row * rowH };
  });

  // Column labels
  const colLabels = ['EXTRACT', 'BLOCK', 'RECIPE', 'JOB', 'OUTPUT', 'REPORT'];
  const colColors = ['extract', 'block', 'recipe', 'job', 'output', 'report'].map(t => TYPE_META[t].hex);

  const edgeVisible = (a, b) => {
    if (mode === 'all') return 'normal';
    if (mode === 'upstream')   return (upstream.has(a) && upstream.has(b)) ? 'hot' : 'dim';
    if (mode === 'downstream') return (downstream.has(a) && downstream.has(b)) ? 'hot' : 'dim';
    // both
    const hot = (upstream.has(a) && upstream.has(b)) || (downstream.has(a) && downstream.has(b));
    return hot ? 'hot' : 'dim';
  };

  const nodeVisible = (id) => {
    if (mode === 'all') return 'normal';
    if (mode === 'upstream')   return upstream.has(id) ? 'hot' : 'dim';
    if (mode === 'downstream') return downstream.has(id) ? 'hot' : 'dim';
    return (upstream.has(id) || downstream.has(id)) ? 'hot' : 'dim';
  };

  // Curve between two points (horizontal S-curve)
  const curve = (a, b) => {
    const x1 = a.x + nodeW / 2, y1 = a.y;
    const x2 = b.x - nodeW / 2, y2 = b.y;
    const mx = (x1 + x2) / 2;
    return `M${x1},${y1} C${mx},${y1} ${mx},${y2} ${x2},${y2}`;
  };

  return (
    <div style={{ flex: 1, minHeight: 0, position: 'relative', overflow: 'auto', background: 'var(--tm-bg)' }}>
      <svg width={W} height={H} style={{ display: 'block', margin: '0 auto' }}>
        <defs>
          <pattern id="lin-grid" width="60" height="60" patternUnits="userSpaceOnUse">
            <path d="M 60 0 L 0 0 0 60" fill="none" stroke="rgba(255,255,255,0.035)" strokeWidth="1" />
          </pattern>
          <marker id="arr-hot" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">
            <path d="M 0 0 L 10 5 L 0 10 z" fill="#4cc9f0" />
          </marker>
          <marker id="arr-dim" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">
            <path d="M 0 0 L 10 5 L 0 10 z" fill="rgba(255,255,255,0.12)" />
          </marker>
          <marker id="arr-norm" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">
            <path d="M 0 0 L 10 5 L 0 10 z" fill="rgba(255,255,255,0.3)" />
          </marker>
        </defs>

        <rect width={W} height={H} fill="url(#lin-grid)" />

        {/* Column headers */}
        {colLabels.map((lbl, i) => (
          <g key={lbl}>
            <line x1={marginX + i * colW} y1={12} x2={marginX + i * colW} y2={H - 10}
              stroke="rgba(255,255,255,0.04)" strokeDasharray="2 4" />
            <text x={marginX + i * colW} y={20} textAnchor="middle"
              fontFamily="var(--tm-mono)" fontSize="10" letterSpacing="0.12em"
              fill={colColors[i]}>
              {lbl}
            </text>
          </g>
        ))}

        {/* Edges */}
        {LIN_EDGES.map(([a, b], i) => {
          const vis = edgeVisible(a, b);
          const stroke = vis === 'hot' ? '#4cc9f0' : vis === 'dim' ? 'rgba(255,255,255,0.07)' : 'rgba(255,255,255,0.22)';
          const marker = vis === 'hot' ? 'arr-hot' : vis === 'dim' ? 'arr-dim' : 'arr-norm';
          const sw = vis === 'hot' ? 1.6 : 1;
          return (
            <path key={i} d={curve(pos[a], pos[b])}
              fill="none" stroke={stroke} strokeWidth={sw}
              markerEnd={`url(#${marker})`}
              style={{ transition: 'stroke 200ms' }} />
          );
        })}

        {/* Nodes */}
        {LIN_NODES.map(n => {
          const p = pos[n.id];
          const vis = nodeVisible(n.id);
          const meta = TYPE_META[n.type];
          const sel = n.id === selectedId;
          const op = vis === 'dim' ? 0.28 : 1;
          const stroke = sel ? meta.hex : (vis === 'hot' ? meta.hex : 'rgba(255,255,255,0.12)');
          const strokeW = sel ? 2 : (vis === 'hot' ? 1.25 : 1);
          const fill = sel ? `${meta.hex}18` : '#111418';
          return (
            <g key={n.id} transform={`translate(${p.x - nodeW/2}, ${p.y - nodeH/2})`}
               style={{ cursor: 'pointer', opacity: op, transition: 'opacity 200ms' }}
               onClick={() => onSelect(n.id)}>
              <rect width={nodeW} height={nodeH} rx={0} fill={fill}
                stroke={stroke} strokeWidth={strokeW} />
              {/* type strip */}
              <rect width={3} height={nodeH} fill={meta.hex} />
              {/* status dot */}
              <circle cx={nodeW - 10} cy={10} r={3.2} fill={
                n.status === 'running' ? '#a7e05e' :
                n.status === 'warn' ? '#f9c846' :
                n.status === 'superseded' ? '#525a69' :
                n.status === 'filed' ? '#2ec27e' :
                n.status === 'draft' ? '#f9c846' :
                n.status === 'completed' ? '#2ec27e' :
                '#4cc9f0'
              } />
              {n.status === 'running' && (
                <circle cx={nodeW - 10} cy={10} r={3.2} fill="none" stroke="#a7e05e" strokeWidth={1}>
                  <animate attributeName="r" values="3.2;8;3.2" dur="1.6s" repeatCount="indefinite" />
                  <animate attributeName="opacity" values="0.9;0;0.9" dur="1.6s" repeatCount="indefinite" />
                </circle>
              )}
              <text x={10} y={18} fontFamily="var(--tm-mono)" fontSize={11}
                fill={sel ? '#fff' : meta.hex} letterSpacing="0.02em">
                {n.label.length > 18 ? n.label.slice(0, 17) + '…' : n.label}
              </text>
              <text x={10} y={34} fontFamily="var(--tm-mono)" fontSize={9.5}
                fill="#7a8599">
                {n.sub.length > 22 ? n.sub.slice(0, 21) + '…' : n.sub}
              </text>
            </g>
          );
        })}
      </svg>

      {/* Legend overlay */}
      <div style={{
        position: 'absolute', left: 12, bottom: 12,
        background: 'rgba(7,8,10,0.9)', border: '1px solid var(--tm-rule)',
        padding: '8px 10px', fontFamily: 'var(--tm-mono)', fontSize: 9.5,
        display: 'flex', flexDirection: 'column', gap: 4,
      }}>
        <div style={{ color: 'var(--tm-ink-faint)', letterSpacing: '0.12em', textTransform: 'uppercase', fontSize: 9 }}>Legend</div>
        {['extract','block','recipe','job','output','report'].map(t => (
          <div key={t} style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
            <span style={{ width: 8, height: 8, background: TYPE_META[t].hex, display: 'inline-block' }} />
            <span style={{ color: 'var(--tm-ink)' }}>{TYPE_META[t].label}</span>
          </div>
        ))}
      </div>
    </div>
  );
}

// ── Bottom: inspector panel ──────────────────────────────────────────
function LineageInspector({ nodeId, onSelect }) {
  const n = LIN_NODES.find(x => x.id === nodeId);
  if (!n) return null;
  const meta = TYPE_META[n.type];
  const bundle = LIN_META[nodeId];
  const events = LIN_EVENTS[nodeId];
  const up = LIN_UP[nodeId];
  const down = LIN_DOWN[nodeId];

  return (
    <div style={{ display: 'grid', gridTemplateColumns: '260px 1fr 280px', borderTop: '1px solid var(--tm-rule-2)', minHeight: 0, background: 'var(--tm-panel)' }}>
      {/* Identity card */}
      <div style={{ padding: '10px 14px', borderRight: '1px solid var(--tm-rule)' }}>
        <div style={{ display: 'flex', alignItems: 'center', gap: 8, marginBottom: 6 }}>
          <span style={{ color: meta.hex, fontFamily: 'var(--tm-mono)', fontSize: 14 }}>{meta.glyph}</span>
          <span style={{ fontSize: 9.5, letterSpacing: '0.14em', textTransform: 'uppercase', color: meta.hex, fontFamily: 'var(--tm-mono)' }}>{meta.label}</span>
          <span style={{ marginLeft: 'auto' }}><Tag tone={meta.tone}>{n.status || '—'}</Tag></span>
        </div>
        <div className="tm-mono" style={{ fontSize: 13, color: '#fff', marginBottom: 2 }}>{n.label}</div>
        <div style={{ fontSize: 11, color: 'var(--tm-ink-dim)', marginBottom: 10 }}>{n.sub}</div>

        <div style={{ display: 'flex', gap: 6, marginBottom: 10 }}>
          <button className="tm-btn" style={{ flex: 1, padding: '4px 6px', fontSize: 9.5 }}>OPEN</button>
          <button className="tm-btn tm-btn-ghost" style={{ flex: 1, padding: '4px 6px', fontSize: 9.5 }}>DIFF</button>
          <button className="tm-btn tm-btn-ghost" style={{ flex: 1, padding: '4px 6px', fontSize: 9.5 }}>EXPORT</button>
        </div>

        {bundle && (
          <table style={{ width: '100%', fontFamily: 'var(--tm-mono)', fontSize: 10.5 }}>
            <tbody>
              {bundle.map(([k, v]) => (
                <tr key={k}>
                  <td style={{ color: 'var(--tm-ink-faint)', padding: '2px 8px 2px 0', verticalAlign: 'top', width: 84 }}>{k}</td>
                  <td style={{ color: 'var(--tm-ink)', padding: '2px 0' }}>{v}</td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </div>

      {/* Event timeline */}
      <div style={{ padding: '10px 14px', borderRight: '1px solid var(--tm-rule)', minWidth: 0, overflow: 'auto' }}>
        <div style={{ fontSize: 9.5, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontWeight: 600, marginBottom: 8 }}>
          Provenance Events
          {events && <span className="tm-mono tm-faint" style={{ marginLeft: 8, textTransform: 'none', letterSpacing: 0, fontWeight: 400 }}>{events.length}</span>}
        </div>
        {!events && <div className="tm-faint tm-mono" style={{ fontSize: 10.5 }}>No events recorded for this node.</div>}
        {events && (
          <div className="tm-log" style={{ fontSize: 10.5 }}>
            {events.map((e, i) => (
              <div key={i} className="tm-log-row" style={{ gridTemplateColumns: '150px 50px 1fr' }}>
                <span className="tm-log-t">{e.t}</span>
                <span className={`tm-log-lvl tm-log-lvl-${e.lvl}`}>{e.lvl}</span>
                <span className="tm-log-msg">{e.msg}</span>
              </div>
            ))}
          </div>
        )}
      </div>

      {/* Adjacent nodes */}
      <div style={{ padding: '10px 14px', minWidth: 0, overflow: 'auto' }}>
        <div style={{ fontSize: 9.5, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontWeight: 600, marginBottom: 8 }}>
          Direct Upstream <span className="tm-mono tm-faint" style={{ marginLeft: 4, textTransform: 'none', letterSpacing: 0 }}>{up.length}</span>
        </div>
        <div style={{ display: 'flex', flexDirection: 'column', gap: 3, marginBottom: 12 }}>
          {up.length === 0 && <div className="tm-faint tm-mono" style={{ fontSize: 10.5 }}>— root node</div>}
          {up.map(id => {
            const nn = LIN_NODES.find(x => x.id === id);
            const m = TYPE_META[nn.type];
            return (
              <div key={id} onClick={() => onSelect(id)} style={{
                display: 'grid', gridTemplateColumns: '14px 1fr auto', gap: 6,
                padding: '3px 6px', cursor: 'pointer', border: '1px solid var(--tm-rule)',
                alignItems: 'center',
              }}>
                <span style={{ color: m.hex, fontFamily: 'var(--tm-mono)', fontSize: 11 }}>{m.glyph}</span>
                <span className="tm-mono" style={{ fontSize: 10.5, color: 'var(--tm-ink)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>{nn.label}</span>
                <span className="tm-mono tm-faint" style={{ fontSize: 9 }}>{m.label.toLowerCase()}</span>
              </div>
            );
          })}
        </div>

        <div style={{ fontSize: 9.5, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontWeight: 600, marginBottom: 8 }}>
          Direct Downstream <span className="tm-mono tm-faint" style={{ marginLeft: 4, textTransform: 'none', letterSpacing: 0 }}>{down.length}</span>
        </div>
        <div style={{ display: 'flex', flexDirection: 'column', gap: 3 }}>
          {down.length === 0 && <div className="tm-faint tm-mono" style={{ fontSize: 10.5 }}>— terminal node</div>}
          {down.map(id => {
            const nn = LIN_NODES.find(x => x.id === id);
            const m = TYPE_META[nn.type];
            return (
              <div key={id} onClick={() => onSelect(id)} style={{
                display: 'grid', gridTemplateColumns: '14px 1fr auto', gap: 6,
                padding: '3px 6px', cursor: 'pointer', border: '1px solid var(--tm-rule)',
                alignItems: 'center',
              }}>
                <span style={{ color: m.hex, fontFamily: 'var(--tm-mono)', fontSize: 11 }}>{m.glyph}</span>
                <span className="tm-mono" style={{ fontSize: 10.5, color: 'var(--tm-ink)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>{nn.label}</span>
                <span className="tm-mono tm-faint" style={{ fontSize: 9 }}>{m.label.toLowerCase()}</span>
              </div>
            );
          })}
        </div>
      </div>
    </div>
  );
}

// ── Root view ────────────────────────────────────────────────────────
function LineageView() {
  const [cmdOpen, setCmdOpen] = React.useState(false);
  const [selectedId, setSelectedId] = React.useState('OUT-Q1-STAT-IUL-A');
  const [filter, setFilter] = React.useState('ALL');
  const [mode, setMode] = React.useState('both'); // all | upstream | downstream | both

  const upstream   = React.useMemo(() => lin_bfs(selectedId, LIN_UP),   [selectedId]);
  const downstream = React.useMemo(() => lin_bfs(selectedId, LIN_DOWN), [selectedId]);
  const sel = LIN_NODES.find(n => n.id === selectedId);

  const items = [
    { code: 'DASH', label: 'Back to Terminal Dashboard', hint: 'F1' },
    { code: 'BLK',  label: 'Go to Blocks Catalog', hint: '' },
    { code: 'EXT',  label: 'Go to Extracts', hint: '' },
    { code: 'REC',  label: 'Go to Recipes', hint: '' },
    { code: 'TR',   label: `Trace upstream of ${selectedId}`, hint: '↑' },
    { code: 'IMP',  label: `Impact downstream of ${selectedId}`, hint: '↓' },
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
          <span>DASH / BLOCKS / <span style={{ color: 'var(--tm-cyan)' }}>LINEAGE</span></span>
        </div>
        {['Catalog', 'Extracts', 'Recipes', 'Lineage', 'Archive'].map((t, i) => (
          <div key={t} style={{
            padding: '0 14px', display: 'flex', alignItems: 'center',
            borderRight: '1px solid var(--tm-rule)',
            color: i === 3 ? 'var(--tm-cyan)' : 'var(--tm-ink-dim)',
            borderBottom: i === 3 ? '2px solid var(--tm-cyan)' : 'none',
            background: i === 3 ? 'rgba(76,201,240,0.05)' : 'transparent',
            textTransform: 'uppercase', letterSpacing: '0.08em', fontSize: 10, cursor: 'pointer',
          }}>{t}</div>
        ))}
        <div style={{ marginLeft: 'auto', display: 'flex', alignItems: 'center', gap: 10, padding: '0 14px', color: 'var(--tm-ink-dim)' }}>
          <span className="tm-mono tm-faint" style={{ fontSize: 10 }}>
            {LIN_NODES.length} nodes · {LIN_EDGES.length} edges
          </span>
          <span className="tm-faint">·</span>
          <button className="tm-cmd-hint" onClick={() => setCmdOpen(true)} style={{ background: 'transparent', border: '1px solid var(--tm-rule)', color: 'var(--tm-ink-dim)', padding: '1px 6px', borderRadius: 2, cursor: 'pointer', fontFamily: 'var(--tm-mono)', fontSize: 10 }}>⌘K</button>
        </div>
      </div>

      {/* Focus bar */}
      <div style={{ display: 'flex', alignItems: 'center', gap: 14, padding: '8px 14px',
        borderBottom: '1px solid var(--tm-rule)', background: 'var(--tm-bg-2)' }}>
        <span className="tm-mono" style={{ fontSize: 9.5, letterSpacing: '0.14em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)' }}>Focus</span>
        {sel && (
          <>
            <span style={{ color: TYPE_META[sel.type].hex, fontFamily: 'var(--tm-mono)', fontSize: 13 }}>{TYPE_META[sel.type].glyph}</span>
            <Tag tone={TYPE_META[sel.type].tone}>{TYPE_META[sel.type].label}</Tag>
            <span className="tm-mono" style={{ fontSize: 13, color: '#fff', letterSpacing: '0.03em' }}>{sel.label}</span>
            <span className="tm-mono tm-faint" style={{ fontSize: 11 }}>· {sel.sub}</span>
          </>
        )}

        <span style={{ marginLeft: 'auto', display: 'flex', alignItems: 'center', gap: 12, fontFamily: 'var(--tm-mono)', fontSize: 10.5 }}>
          <span className="tm-faint">reach:</span>
          <span className="tm-mono" style={{ color: 'var(--tm-cyan)' }}>↑ {upstream.size - 1} upstream</span>
          <span className="tm-mono" style={{ color: 'var(--tm-magenta)' }}>↓ {downstream.size - 1} downstream</span>

          <span style={{ width: 1, height: 16, background: 'var(--tm-rule)' }} />

          <span className="tm-faint">view:</span>
          {[['both', 'both'], ['upstream', '↑ trace'], ['downstream', '↓ impact'], ['all', 'all']].map(([v, lbl]) => (
            <button key={v} onClick={() => setMode(v)} className="tm-btn"
              style={{
                padding: '2px 8px', fontSize: 9.5,
                color: mode === v ? 'var(--tm-cyan)' : 'var(--tm-ink-dim)',
                borderColor: mode === v ? 'var(--tm-cyan)' : 'var(--tm-rule)',
                background: mode === v ? 'rgba(76,201,240,0.08)' : 'transparent',
              }}>{lbl}</button>
          ))}
        </span>
      </div>

      {/* Main grid: browser | graph+inspector column */}
      <div style={{ flex: 1, minHeight: 0, display: 'grid', gridTemplateColumns: '280px 1fr', gap: 1, background: 'var(--tm-rule)' }}>
        <LineageBrowser selectedId={selectedId} onSelect={setSelectedId} filter={filter} setFilter={setFilter} />
        <div style={{ display: 'grid', gridTemplateRows: '1fr 300px', minHeight: 0, background: 'var(--tm-panel)' }}>
          <LineageGraph selectedId={selectedId} onSelect={setSelectedId} mode={mode} />
          <LineageInspector nodeId={selectedId} onSelect={setSelectedId} />
        </div>
      </div>

      <Footer />
      <CmdK open={cmdOpen} onClose={() => setCmdOpen(false)} items={items} />
    </div>
  );
}

Object.assign(window, { LineageView });
