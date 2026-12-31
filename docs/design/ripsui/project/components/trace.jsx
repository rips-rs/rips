// Trace — linear, auditor-facing provenance walk for a single terminal node.
// Default focus: RPT-10Q-2026Q1 (SEC filing). Shows every upstream event in chronological order.
// Three layouts side-by-side: Swimlane · Step Cards · Commit Ledger.

// ── Trace data ───────────────────────────────────────────────────────
// Each step = one discrete event touching the lineage. Ordered chronologically.
// system: which swimlane row. actor: who. params: overlay/parameter values applied.
const TRACE_RPT_10Q = {
  target: 'RPT-10Q-2026Q1',
  targetLabel: 'SEC 10-Q · Q1 2026',
  steps: [
    // EXTRACT lane
    { i: 1,  system: 'extract', nodeId: 'EX-2026Q1-041', t: '2026-04-05 22:14 UTC', actor: 'admin-cyberlife (system)', action: 'Extract received',
      params: [['source', 'Admin-Cyberlife · feed A'], ['format', 'parquet'], ['size', '842 MB'], ['records', '756,212']],
      hashIn: '—', hashOut: 'b44e8a921c7f01d2c4' },
    { i: 2,  system: 'extract', nodeId: 'EX-2026Q1-041', t: '2026-04-06 02:18 UTC', actor: 'rips-loader (system)', action: 'Schema + integrity validated',
      params: [['rules', '8 of 8 passed'], ['dup-keys', '0'], ['age-bounds', '0 ≤ x ≤ 90'], ['checksum', 'matched']],
      hashIn: 'b44e…d2c4', hashOut: 'b44e…d2c4' },
    { i: 3,  system: 'extract', nodeId: 'EX-2026Q1-041', t: '2026-04-08 18:42 UTC', actor: 'rips-loader (system)', action: 'Loaded to warehouse',
      params: [['materialized', '13 block tables'], ['partitions', 'by block_id'], ['compression', 'zstd-3']],
      hashIn: 'b44e…d2c4', hashOut: 'b44e…d2c4' },

    // BLOCK lane
    { i: 4,  system: 'block', nodeId: 'IUL-A', t: '2026-04-08 19:02 UTC', actor: 'rips-loader (system)', action: 'Block snapshot created',
      params: [['block', 'IUL-A · IUL Accumulator'], ['policies', '88,042'], ['face', '$24.18 B'], ['av', '$3.41 B']],
      hashIn: 'b44e…d2c4', hashOut: '7a2f…e104' },

    // RECIPE lane (recipe was published earlier; binding happens here)
    { i: 5,  system: 'recipe', nodeId: 'ASM-2026-Q1-v3', t: '2026-02-15 09:41 UTC', actor: 'mjg → peer: ehk → ALM committee', action: 'Recipe published · v3',
      params: [['mortality', '2015 VBT + 2% UW A/B'], ['lapse', 'dynamic + 0.8% ult'], ['interest', 'AIRG v2.0 · 1024 paths @ 4.12%'], ['expense', '$48.20/policy · infl. 2.5%']],
      hashIn: 'v2: 7a2f…c041', hashOut: '7a2f…e104' },
    { i: 6,  system: 'recipe', nodeId: 'ASM-2026-Q1-v3', t: '2026-04-19 11:14 UTC', actor: 'mjg', action: 'Recipe bound to block IUL-A',
      params: [['binding', 'IUL-A ← ASM-2026-Q1-v3'], ['effective', '2026-01-01'], ['override', 'none']],
      hashIn: '7a2f…e104', hashOut: '7a2f…e104' },

    // JOB lane
    { i: 7,  system: 'job', nodeId: 'J-4821', t: '2026-04-22 13:21:44', actor: 'mjg (requested)', action: 'Job queued · Q2 STAT Val',
      params: [['basis', 'STAT'], ['block', 'IUL-A'], ['recipe', 'ASM-2026-Q1-v3'], ['scenarios', '1,024'], ['mode', 'GPU hybrid']],
      hashIn: '7a2f…e104', hashOut: '—' },
    { i: 8,  system: 'job', nodeId: 'J-4821', t: '2026-04-22 13:21:48', actor: 'scheduler (system)', action: 'Dispatched to worker',
      params: [['worker', 'wrk-07 · rips-golf.sfo'], ['arch', 'arm64 · Metal M3 Ultra'], ['version', 'rips-engine v1.14.2']],
      hashIn: '7a2f…e104', hashOut: '—' },
    { i: 9,  system: 'job', nodeId: 'J-4821', t: '2026-04-22 14:18:02', actor: 'wrk-07 (system)', action: 'Job complete · 6/6 phases',
      params: [['elapsed', '56m 18s'], ['scenarios', '1,024 / 1,024'], ['warnings', '1 · S41010 sign flip @ m=287'], ['residual', '$0.003 M']],
      hashIn: '7a2f…e104', hashOut: '9c1e…7f01' },

    // OUTPUT lane
    { i: 10, system: 'output', nodeId: 'OUT-Q1-STAT-IUL-A', t: '2026-04-22 14:20:11', actor: 'wrk-07 (system)', action: 'Output written',
      params: [['reserve', '$412.8 M'], ['Δ prior', '+$2.4 M (+0.58%)'], ['basis', 'STAT'], ['as-of', '2026-03-31']],
      hashIn: '9c1e…7f01', hashOut: '9c1e…7f01' },
    { i: 11, system: 'output', nodeId: 'OUT-Q1-STAT-IUL-A', t: '2026-04-22 14:22:04', actor: 'rips-validator (system)', action: 'Consistency check',
      params: [['AV walk', 'balanced'], ['prior-delta', 'within tolerance (±1%)'], ['sign-off flag', 'ready']],
      hashIn: '9c1e…7f01', hashOut: '9c1e…7f01' },

    // REPORT lane
    { i: 12, system: 'report', nodeId: 'RPT-10Q-2026Q1', t: '2026-04-20 16:02 UTC', actor: 'rips-reporter (system)', action: 'Upstream outputs frozen',
      params: [['freeze-set', '42 outputs'], ['scope', 'Q1 2026 · all blocks'], ['hash-manifest', 'm-4a21…f002']],
      hashIn: '9c1e…7f01', hashOut: 'm-4a21…f002' },
    { i: 13, system: 'report', nodeId: 'RPT-10Q-2026Q1', t: '2026-04-21 09:14 UTC', actor: 'rips-reporter (system)', action: 'Schedules II, IV, VI generated',
      params: [['II · reserves', '84 pp'], ['IV · sens', '12 pp'], ['VI · capital', '6 pp']],
      hashIn: 'm-4a21…f002', hashOut: 'r-8821…a041' },
    { i: 14, system: 'report', nodeId: 'RPT-10Q-2026Q1', t: '2026-04-21 15:40 UTC', actor: 'Chief Actuary · mjg', action: 'Certification signed',
      params: [['minute', 'committee 2026-04-18'], ['attest', 'ASOP 41 compliant'], ['exceptions', 'none']],
      hashIn: 'r-8821…a041', hashOut: 'r-8821…a041' },
    { i: 15, system: 'report', nodeId: 'RPT-10Q-2026Q1', t: '2026-04-21 17:02 UTC', actor: 'edgar-submit (system)', action: 'Filed with SEC',
      params: [['form', '10-Q'], ['period', 'Q1 2026'], ['pages', '84'], ['confirmation', '#EDG-442181']],
      hashIn: 'r-8821…a041', hashOut: 'r-8821…a041' },
  ],
};

const TRACE_LANES = [
  { id: 'extract', label: 'Extract', hex: '#4cc9f0', glyph: '▢' },
  { id: 'block',   label: 'Block',   hex: '#a7e05e', glyph: '◆' },
  { id: 'recipe',  label: 'Recipe',  hex: '#b892ff', glyph: '❖' },
  { id: 'job',     label: 'Job',     hex: '#f9c846', glyph: '▶' },
  { id: 'output',  label: 'Output',  hex: '#ff5d8f', glyph: '●' },
  { id: 'report',  label: 'Report',  hex: '#ff9f47', glyph: '◼' },
];

// ── Helpers ──────────────────────────────────────────────────────────
function parseT(s) {
  // Accept "2026-04-22 13:21:44" or "2026-04-22 13:21:44 UTC" etc.
  const m = s.match(/(\d{4})-(\d{2})-(\d{2})[ T](\d{2}):(\d{2})(?::(\d{2}))?/);
  if (!m) return 0;
  return Date.UTC(+m[1], +m[2] - 1, +m[3], +m[4], +m[5], +(m[6] || 0));
}

// ── Layout A: Horizontal Swimlane ────────────────────────────────────
function TraceSwimlane({ trace }) {
  const { steps } = trace;
  const W = 1340, laneH = 72, laneLabelW = 140, pad = 24;
  const H = pad * 2 + TRACE_LANES.length * laneH + 48; // +48 for time axis

  const times = steps.map(s => parseT(s.t));
  const tMin = Math.min(...times);
  const tMax = Math.max(...times);
  const tRange = tMax - tMin || 1;

  // x scale
  const chartX0 = laneLabelW + 12;
  const chartX1 = W - pad;
  const xScale = (t) => chartX0 + ((t - tMin) / tRange) * (chartX1 - chartX0);

  // Lane y center
  const laneY = {};
  TRACE_LANES.forEach((l, i) => laneY[l.id] = pad + i * laneH + laneH / 2);

  const [hovered, setHovered] = React.useState(null);

  // Day ticks
  const dayMs = 86400000;
  const d0 = Math.floor(tMin / dayMs) * dayMs;
  const ticks = [];
  for (let d = d0; d <= tMax + dayMs; d += dayMs) ticks.push(d);

  return (
    <div style={{ display: 'flex', flexDirection: 'column', height: '100%', background: 'var(--tm-panel)' }}>
      {/* Header */}
      <div style={{ padding: '10px 16px', borderBottom: '1px solid var(--tm-rule)', background: 'rgba(255,255,255,0.02)' }}>
        <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
          <span className="tm-code">SWL</span>
          <span style={{ fontSize: 12, color: '#fff', letterSpacing: '0.08em', textTransform: 'uppercase', fontWeight: 600 }}>Swimlane</span>
          <span className="tm-mono tm-faint" style={{ fontSize: 10, marginLeft: 10 }}>rows = system · x = time</span>
          <span style={{ marginLeft: 'auto' }} className="tm-mono tm-faint">{steps.length} events · {Math.round(tRange / dayMs)} days</span>
        </div>
      </div>

      {/* Chart */}
      <div style={{ flex: 1, overflow: 'auto' }}>
        <svg width={W} height={H} style={{ display: 'block' }}>
          {/* Lane backgrounds */}
          {TRACE_LANES.map((l, i) => (
            <g key={l.id}>
              <rect x={0} y={pad + i * laneH} width={W} height={laneH}
                fill={i % 2 ? 'rgba(255,255,255,0.015)' : 'transparent'} />
              <line x1={chartX0} y1={pad + i * laneH + laneH} x2={W - pad} y2={pad + i * laneH + laneH}
                stroke="rgba(255,255,255,0.05)" strokeDasharray="2 3" />
              {/* Lane label */}
              <rect x={0} y={pad + i * laneH} width={laneLabelW} height={laneH}
                fill="#0b0d11" stroke="rgba(255,255,255,0.06)" />
              <text x={12} y={pad + i * laneH + 20} fontFamily="var(--tm-mono)" fontSize={13} fill={l.hex}>
                {l.glyph}
              </text>
              <text x={28} y={pad + i * laneH + 21} fontFamily="var(--tm-mono)" fontSize={10.5}
                fill={l.hex} letterSpacing="0.14em">
                {l.label.toUpperCase()}
              </text>
              <text x={12} y={pad + i * laneH + 40} fontFamily="var(--tm-mono)" fontSize={9.5}
                fill="#525a69" letterSpacing="0.1em">
                lane {i + 1}
              </text>
            </g>
          ))}

          {/* Day grid + axis */}
          {ticks.map((d, i) => (
            <g key={i}>
              <line x1={xScale(d)} y1={pad} x2={xScale(d)} y2={H - 48}
                stroke="rgba(255,255,255,0.04)" />
              <text x={xScale(d)} y={H - 30} fontFamily="var(--tm-mono)" fontSize={9.5}
                fill="#525a69" textAnchor="middle">
                {new Date(d).toISOString().slice(5, 10)}
              </text>
            </g>
          ))}
          <line x1={chartX0} y1={H - 44} x2={W - pad} y2={H - 44} stroke="rgba(255,255,255,0.1)" />
          <text x={chartX0} y={H - 12} fontFamily="var(--tm-mono)" fontSize={9.5}
            fill="#7a8599" letterSpacing="0.12em">
            T → {new Date(tMin).toISOString().slice(0, 10)} · {Math.round(tRange / dayMs)} days · as-of {new Date(tMax).toISOString().slice(0, 10)}
          </text>

          {/* Dependency arcs — upstream step → downstream step */}
          {steps.slice(1).map((s, i) => {
            const prev = steps[i];
            const x1 = xScale(parseT(prev.t)), y1 = laneY[prev.system];
            const x2 = xScale(parseT(s.t)),    y2 = laneY[s.system];
            const mx = (x1 + x2) / 2;
            return (
              <path key={s.i} d={`M${x1},${y1} C${mx},${y1} ${mx},${y2} ${x2},${y2}`}
                fill="none" stroke="rgba(76,201,240,0.18)" strokeWidth={1} />
            );
          })}

          {/* Event markers */}
          {steps.map(s => {
            const lane = TRACE_LANES.find(l => l.id === s.system);
            const cx = xScale(parseT(s.t));
            const cy = laneY[s.system];
            const isHover = hovered === s.i;
            return (
              <g key={s.i}
                 style={{ cursor: 'pointer' }}
                 onMouseEnter={() => setHovered(s.i)}
                 onMouseLeave={() => setHovered(null)}>
                {/* step index badge above */}
                <text x={cx} y={cy - 16} fontFamily="var(--tm-mono)" fontSize={9}
                  fill={lane.hex} textAnchor="middle" letterSpacing="0.08em">
                  {String(s.i).padStart(2, '0')}
                </text>
                {/* marker */}
                <circle cx={cx} cy={cy} r={isHover ? 9 : 6}
                  fill={lane.hex} stroke="#0a0b0d" strokeWidth={2} />
                <circle cx={cx} cy={cy} r={isHover ? 14 : 10}
                  fill="none" stroke={lane.hex} strokeWidth={1} opacity={0.4} />
                {/* action label below */}
                <text x={cx} y={cy + 22} fontFamily="var(--tm-mono)" fontSize={9.5}
                  fill={isHover ? '#fff' : '#d7dde5'} textAnchor="middle"
                  style={{ pointerEvents: 'none' }}>
                  {s.action.length > 22 ? s.action.slice(0, 21) + '…' : s.action}
                </text>
                {/* hover card */}
                {isHover && (
                  <g>
                    <rect x={cx + 14} y={cy - 46} width={260} height={78}
                      fill="#0a0b0d" stroke={lane.hex} strokeWidth={1} />
                    <text x={cx + 22} y={cy - 30} fontFamily="var(--tm-mono)" fontSize={10}
                      fill={lane.hex}>
                      {String(s.i).padStart(2, '0')} · {s.nodeId}
                    </text>
                    <text x={cx + 22} y={cy - 14} fontFamily="var(--tm-mono)" fontSize={10}
                      fill="#fff">{s.action}</text>
                    <text x={cx + 22} y={cy + 1} fontFamily="var(--tm-mono)" fontSize={9.5}
                      fill="#7a8599">{s.t}</text>
                    <text x={cx + 22} y={cy + 15} fontFamily="var(--tm-mono)" fontSize={9.5}
                      fill="#b892ff">{s.actor}</text>
                    <text x={cx + 22} y={cy + 28} fontFamily="var(--tm-mono)" fontSize={9}
                      fill="#525a69">{s.params.length} params · hash → {s.hashOut}</text>
                  </g>
                )}
              </g>
            );
          })}
        </svg>
      </div>

      {/* Param strip for first + last step */}
      <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', borderTop: '1px solid var(--tm-rule-2)', minHeight: 150 }}>
        <TraceParamCard step={steps[0]} label="Origin · earliest event" />
        <TraceParamCard step={steps[steps.length - 1]} label="Terminal · final event" border />
      </div>
    </div>
  );
}

function TraceParamCard({ step, label, border }) {
  const lane = TRACE_LANES.find(l => l.id === step.system);
  return (
    <div style={{ padding: '10px 16px', borderLeft: border ? '1px solid var(--tm-rule)' : 'none' }}>
      <div style={{ fontSize: 9.5, letterSpacing: '0.14em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', marginBottom: 6 }}>{label}</div>
      <div style={{ display: 'flex', alignItems: 'center', gap: 8, marginBottom: 6 }}>
        <span style={{ color: lane.hex, fontFamily: 'var(--tm-mono)', fontSize: 12 }}>{lane.glyph}</span>
        <span className="tm-mono" style={{ fontSize: 11, color: lane.hex, letterSpacing: '0.1em' }}>{String(step.i).padStart(2, '0')}</span>
        <span className="tm-mono" style={{ fontSize: 11, color: '#fff' }}>{step.action}</span>
        <span style={{ marginLeft: 'auto' }} className="tm-mono tm-faint">{step.t}</span>
      </div>
      <div style={{ display: 'grid', gridTemplateColumns: 'auto 1fr', gap: '2px 12px', fontFamily: 'var(--tm-mono)', fontSize: 10.5 }}>
        {step.params.map(([k, v], i) => (
          <React.Fragment key={i}>
            <span style={{ color: 'var(--tm-ink-faint)' }}>{k}</span>
            <span style={{ color: 'var(--tm-ink)' }}>{v}</span>
          </React.Fragment>
        ))}
      </div>
    </div>
  );
}

// ── Layout B: Vertical Step Cards ────────────────────────────────────
function TraceSteps({ trace }) {
  const { steps } = trace;
  return (
    <div style={{ display: 'flex', flexDirection: 'column', height: '100%', background: 'var(--tm-panel)' }}>
      <div style={{ padding: '10px 16px', borderBottom: '1px solid var(--tm-rule)', background: 'rgba(255,255,255,0.02)' }}>
        <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
          <span className="tm-code">STP</span>
          <span style={{ fontSize: 12, color: '#fff', letterSpacing: '0.08em', textTransform: 'uppercase', fontWeight: 600 }}>Step Cards</span>
          <span className="tm-mono tm-faint" style={{ fontSize: 10, marginLeft: 10 }}>one card per event · parameters inline</span>
          <span style={{ marginLeft: 'auto' }} className="tm-mono tm-faint">{steps.length} steps</span>
        </div>
      </div>

      <div style={{ flex: 1, overflow: 'auto', padding: '16px 16px' }}>
        {steps.map((s, i) => {
          const lane = TRACE_LANES.find(l => l.id === s.system);
          const last = i === steps.length - 1;
          return (
            <div key={s.i} style={{ display: 'grid', gridTemplateColumns: '44px 1fr', gap: 14 }}>
              {/* Step gutter */}
              <div style={{ position: 'relative' }}>
                <div style={{
                  width: 32, height: 32, background: '#0a0b0d',
                  border: `1.5px solid ${lane.hex}`, borderRadius: 0,
                  display: 'flex', alignItems: 'center', justifyContent: 'center',
                  fontFamily: 'var(--tm-mono)', fontSize: 12, color: lane.hex,
                }}>{String(s.i).padStart(2, '0')}</div>
                {!last && (
                  <div style={{
                    position: 'absolute', left: 16, top: 32, bottom: -16, width: 1,
                    background: 'repeating-linear-gradient(to bottom, rgba(255,255,255,0.12) 0 4px, transparent 4px 8px)',
                  }} />
                )}
              </div>

              {/* Card */}
              <div style={{
                border: '1px solid var(--tm-rule-2)', marginBottom: 16,
                borderLeft: `2px solid ${lane.hex}`, background: '#0f1115',
              }}>
                <div style={{ padding: '8px 12px', borderBottom: '1px solid var(--tm-rule)',
                  display: 'flex', alignItems: 'center', gap: 10, flexWrap: 'wrap' }}>
                  <span style={{ color: lane.hex, fontFamily: 'var(--tm-mono)', fontSize: 13 }}>{lane.glyph}</span>
                  <span className="tm-mono" style={{ fontSize: 9.5, letterSpacing: '0.12em', textTransform: 'uppercase', color: lane.hex }}>{lane.label}</span>
                  <span className="tm-mono" style={{ fontSize: 9.5, color: 'var(--tm-violet)', border: '1px solid var(--tm-rule-2)', padding: '0 5px' }}>{s.nodeId}</span>
                  <span style={{ fontSize: 12, color: '#fff', fontWeight: 600 }}>{s.action}</span>
                  <span style={{ marginLeft: 'auto' }} className="tm-mono tm-faint">{s.t}</span>
                </div>

                <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 1, background: 'var(--tm-rule)' }}>
                  <div style={{ padding: '8px 12px', background: '#0f1115' }}>
                    <div style={{ fontSize: 9, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', marginBottom: 4 }}>Actor</div>
                    <div className="tm-mono" style={{ fontSize: 11, color: '#b892ff' }}>{s.actor}</div>
                  </div>
                  <div style={{ padding: '8px 12px', background: '#0f1115' }}>
                    <div style={{ fontSize: 9, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', marginBottom: 4 }}>Hash chain</div>
                    <div className="tm-mono" style={{ fontSize: 10.5, color: 'var(--tm-ink-dim)' }}>
                      {s.hashIn} <span style={{ color: 'var(--tm-cyan)' }}>→</span> {s.hashOut}
                    </div>
                  </div>
                </div>

                <div style={{ padding: '8px 12px', borderTop: '1px solid var(--tm-rule)' }}>
                  <div style={{ fontSize: 9, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', marginBottom: 6 }}>Parameters · Overlay</div>
                  <div style={{ display: 'grid', gridTemplateColumns: 'auto 1fr', gap: '2px 14px', fontFamily: 'var(--tm-mono)', fontSize: 10.5 }}>
                    {s.params.map(([k, v], j) => (
                      <React.Fragment key={j}>
                        <span style={{ color: 'var(--tm-ink-faint)' }}>{k}</span>
                        <span style={{ color: 'var(--tm-ink)' }}>{v}</span>
                      </React.Fragment>
                    ))}
                  </div>
                </div>
              </div>
            </div>
          );
        })}
      </div>
    </div>
  );
}

// ── Layout C: Commit Ledger ──────────────────────────────────────────
function TraceLedger({ trace }) {
  const { steps } = trace;
  const [expanded, setExpanded] = React.useState(new Set([1, steps.length]));

  const toggle = (i) => {
    const next = new Set(expanded);
    if (next.has(i)) next.delete(i); else next.add(i);
    setExpanded(next);
  };

  return (
    <div style={{ display: 'flex', flexDirection: 'column', height: '100%', background: 'var(--tm-panel)' }}>
      <div style={{ padding: '10px 16px', borderBottom: '1px solid var(--tm-rule)', background: 'rgba(255,255,255,0.02)' }}>
        <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
          <span className="tm-code">LDG</span>
          <span style={{ fontSize: 12, color: '#fff', letterSpacing: '0.08em', textTransform: 'uppercase', fontWeight: 600 }}>Commit Ledger</span>
          <span className="tm-mono tm-faint" style={{ fontSize: 10, marginLeft: 10 }}>hash-chain · dense · expand row for params</span>
          <span style={{ marginLeft: 'auto' }} className="tm-mono tm-faint">{steps.length} commits</span>
        </div>
      </div>

      <div style={{ flex: 1, overflow: 'auto' }}>
        <table className="tm-table" style={{ fontSize: 10.5 }}>
          <thead>
            <tr>
              <th style={{ width: 26 }}>#</th>
              <th style={{ width: 20 }}></th>
              <th style={{ width: 68 }}>System</th>
              <th>Event</th>
              <th style={{ width: 140 }}>Actor</th>
              <th style={{ width: 130 }}>Timestamp</th>
              <th style={{ width: 140 }}>Hash in → out</th>
            </tr>
          </thead>
          <tbody>
            {steps.map(s => {
              const lane = TRACE_LANES.find(l => l.id === s.system);
              const open = expanded.has(s.i);
              return (
                <React.Fragment key={s.i}>
                  <tr onClick={() => toggle(s.i)}>
                    <td className="tm-mono" style={{ color: lane.hex, fontSize: 10 }}>{String(s.i).padStart(2, '0')}</td>
                    <td style={{ color: lane.hex, fontFamily: 'var(--tm-mono)' }}>{lane.glyph}</td>
                    <td className="tm-mono" style={{ color: lane.hex, fontSize: 9.5, letterSpacing: '0.1em', textTransform: 'uppercase' }}>{lane.label}</td>
                    <td>
                      <span className="tm-mono" style={{ fontSize: 9.5, color: 'var(--tm-violet)', marginRight: 6 }}>{s.nodeId}</span>
                      <span style={{ color: 'var(--tm-ink)', fontSize: 11 }}>{s.action}</span>
                      <span className="tm-mono tm-faint" style={{ marginLeft: 8, fontSize: 9.5 }}>{open ? '▾ hide params' : `▸ ${s.params.length} params`}</span>
                    </td>
                    <td className="tm-mono" style={{ fontSize: 10, color: 'var(--tm-ink-dim)' }}>{s.actor}</td>
                    <td className="tm-mono tm-faint" style={{ fontSize: 10 }}>{s.t}</td>
                    <td className="tm-mono" style={{ fontSize: 9.5 }}>
                      <span style={{ color: 'var(--tm-ink-faint)' }}>{s.hashIn}</span>
                      <span style={{ color: 'var(--tm-cyan)', margin: '0 4px' }}>→</span>
                      <span style={{ color: 'var(--tm-ink)' }}>{s.hashOut}</span>
                    </td>
                  </tr>
                  {open && (
                    <tr style={{ background: 'rgba(76,201,240,0.02)' }}>
                      <td colSpan={7} style={{ padding: '6px 16px 10px 46px' }}>
                        <div style={{ display: 'grid', gridTemplateColumns: 'repeat(2, 1fr)', gap: '2px 20px', fontFamily: 'var(--tm-mono)', fontSize: 10.5 }}>
                          {s.params.map(([k, v], i) => (
                            <div key={i} style={{ display: 'grid', gridTemplateColumns: '100px 1fr', gap: 8 }}>
                              <span style={{ color: 'var(--tm-ink-faint)' }}>{k}</span>
                              <span style={{ color: 'var(--tm-ink)' }}>{v}</span>
                            </div>
                          ))}
                        </div>
                      </td>
                    </tr>
                  )}
                </React.Fragment>
              );
            })}
          </tbody>
        </table>
      </div>
    </div>
  );
}

// ── Root ─────────────────────────────────────────────────────────────
function TraceView({ layout = 'swimlane' }) {
  const [cmdOpen, setCmdOpen] = React.useState(false);
  const trace = TRACE_RPT_10Q;

  const items = [
    { code: 'DASH', label: 'Back to Terminal Dashboard', hint: 'F1' },
    { code: 'LIN',  label: 'Back to Lineage Graph', hint: '' },
    { code: 'EXP',  label: 'Export trace as PDF · ASOP 41 format', hint: '' },
    { code: 'REP',  label: 'Re-run from step 1 (full re-compute)', hint: '' },
    { code: 'DIFF', label: 'Diff against prior-period trace', hint: '' },
  ];
  React.useEffect(() => {
    const fn = (e) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') { e.preventDefault(); setCmdOpen(true); }
      if (e.key === 'Escape') setCmdOpen(false);
    };
    window.addEventListener('keydown', fn);
    return () => window.removeEventListener('keydown', fn);
  }, []);

  // Summary stats
  const actors = new Set(trace.steps.map(s => s.actor)); 
  const systems = new Set(trace.steps.map(s => s.system));
  const span = parseT(trace.steps[trace.steps.length - 1].t) - parseT(trace.steps[0].t);
  const days = Math.round(span / 86400000);

  return (
    <div className="tm-artboard">
      <Ticker />
      {/* Breadcrumb */}
      <div style={{ display: 'flex', alignItems: 'stretch', height: 30, borderBottom: '1px solid var(--tm-rule-2)', background: 'var(--tm-bg-2)', fontFamily: 'var(--tm-mono)', fontSize: 11 }}>
        <div style={{ padding: '0 14px', display: 'flex', alignItems: 'center', borderRight: '1px solid var(--tm-rule)', color: 'var(--tm-ink-faint)', letterSpacing: '0.1em', textTransform: 'uppercase', fontSize: 10 }}>
          <span>DASH / LINEAGE / <span style={{ color: 'var(--tm-cyan)' }}>TRACE</span></span>
        </div>
        {['Catalog', 'Extracts', 'Recipes', 'Lineage', 'Trace', 'Archive'].map((t, i) => (
          <div key={t} style={{
            padding: '0 14px', display: 'flex', alignItems: 'center',
            borderRight: '1px solid var(--tm-rule)',
            color: i === 4 ? 'var(--tm-cyan)' : 'var(--tm-ink-dim)',
            borderBottom: i === 4 ? '2px solid var(--tm-cyan)' : 'none',
            background: i === 4 ? 'rgba(76,201,240,0.05)' : 'transparent',
            textTransform: 'uppercase', letterSpacing: '0.08em', fontSize: 10, cursor: 'pointer',
          }}>{t}</div>
        ))}
        <div style={{ marginLeft: 'auto', display: 'flex', alignItems: 'center', gap: 10, padding: '0 14px', color: 'var(--tm-ink-dim)' }}>
          <span className="tm-mono tm-faint" style={{ fontSize: 10 }}>
            layout: {layout}
          </span>
          <span className="tm-faint">·</span>
          <button className="tm-cmd-hint" onClick={() => setCmdOpen(true)} style={{ background: 'transparent', border: '1px solid var(--tm-rule)', color: 'var(--tm-ink-dim)', padding: '1px 6px', borderRadius: 2, cursor: 'pointer', fontFamily: 'var(--tm-mono)', fontSize: 10 }}>⌘K</button>
        </div>
      </div>

      {/* Target banner */}
      <div style={{ padding: '14px 18px', borderBottom: '1px solid var(--tm-rule-2)', background: 'var(--tm-bg-2)' }}>
        <div style={{ display: 'flex', alignItems: 'center', gap: 12, marginBottom: 6 }}>
          <span style={{ fontSize: 9.5, letterSpacing: '0.16em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontFamily: 'var(--tm-mono)' }}>Audit Trace · Target</span>
          <span style={{ marginLeft: 'auto', display: 'flex', gap: 6 }}>
            <button className="tm-btn">EXPORT · PDF</button>
            <button className="tm-btn tm-btn-ghost">EXPORT · CSV</button>
            <button className="tm-btn tm-btn-ghost">RE-RUN</button>
            <button className="tm-btn tm-btn-ghost">DIFF PRIOR</button>
          </span>
        </div>
        <div style={{ display: 'flex', alignItems: 'baseline', gap: 10 }}>
          <span style={{ color: '#ff9f47', fontFamily: 'var(--tm-mono)', fontSize: 14 }}>◼</span>
          <Tag tone="orange">Report</Tag>
          <span className="tm-mono" style={{ fontSize: 18, color: '#fff', letterSpacing: '0.03em' }}>{trace.target}</span>
          <span className="tm-mono" style={{ fontSize: 13, color: 'var(--tm-ink-dim)' }}>· {trace.targetLabel}</span>
        </div>
        {/* Summary strip */}
        <div style={{ display: 'grid', gridTemplateColumns: 'repeat(5, 1fr)', gap: 1, background: 'var(--tm-rule)', marginTop: 12, border: '1px solid var(--tm-rule)' }}>
          {[
            ['Events',   trace.steps.length,        '', 'ink-2'],
            ['Systems',  systems.size,              ` of ${TRACE_LANES.length}`, 'cyan'],
            ['Actors',   actors.size,               '', 'violet'],
            ['Span',     days,                      ' days', 'lime'],
            ['Root hash', trace.steps[trace.steps.length - 1].hashOut, '', 'amber'],
          ].map(([l, v, u, c], i) => (
            <div key={i} style={{ padding: '8px 14px', background: 'var(--tm-panel)' }}>
              <div style={{ fontSize: 9, letterSpacing: '0.14em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontWeight: 600, marginBottom: 4 }}>{l}</div>
              <div style={{ fontFamily: 'var(--tm-mono)', fontSize: typeof v === 'string' && v.length > 10 ? 12 : 17, color: `var(--tm-${c})`, lineHeight: 1.1 }}>
                {v}{u && <span style={{ fontSize: 11, color: 'var(--tm-ink-dim)' }}>{u}</span>}
              </div>
            </div>
          ))}
        </div>
      </div>

      <div style={{ flex: 1, minHeight: 0, display: 'flex' }}>
        {layout === 'swimlane' && <TraceSwimlane trace={trace} />}
        {layout === 'steps'    && <TraceSteps trace={trace} />}
        {layout === 'ledger'   && <TraceLedger trace={trace} />}
      </div>

      <Footer />
      <CmdK open={cmdOpen} onClose={() => setCmdOpen(false)} items={items} />
    </div>
  );
}

Object.assign(window, { TraceView });
