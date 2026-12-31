// Dashboard — the actual screen. Shared across all 3 variations.
// The variation just applies different density/type class overrides
// on the outer wrapper.

function StatusDot({ status }) {
  const m = {
    running:   ['lime', true],
    queued:    ['amber', true],
    completed: ['cyan', false],
    failed:    ['red', false],
    cancelled: ['slate', false],
  }[status] || ['slate', false];
  return <Dot tone={m[0]} pulse={m[1]} />;
}

function BasisTag({ basis }) {
  const tone = { STAT: 'cyan', GAAP: 'violet', TAX: 'amber', BOTH: 'lime' }[basis] || 'slate';
  return <Tag tone={tone}>{basis}</Tag>;
}

function StatusTag({ status }) {
  const tone = { running: 'cyan', queued: 'amber', completed: 'pos', failed: 'red', cancelled: 'slate' }[status] || 'slate';
  return <Tag tone={tone}>{status}</Tag>;
}

// ── Ticker ────────────────────────────────────────────────
function Ticker() {
  const d = DATA;
  const items = [
    ['CLUSTER', <>{d.cluster.workersOnline}/{d.cluster.workers} online <span className="tm-pos">●</span></>],
    ['CPU', `${d.cluster.cpuInUse}/${d.cluster.cpuCapacity} cores`],
    ['GPU', `${d.cluster.gpuInUse}/${d.cluster.gpuCapacity} units`],
    ['QUEUE', `${d.cluster.queueDepth} jobs`],
    ['LEDGER/24H', '4.82B rows'],
    ['THRU/24H', '18,423 scen'],
    ['LATENCY p99', '312ms'],
    ['WIRE', '812GB/24h'],
    ['CH DISK', '1.84 TB · 68%'],
    ['PG WAL', '412 MB'],
    ['SCHEMA', 'v2026.04.17'],
    ['ENGINE', 'rust 1.14.2 · go 1.26'],
  ];
  return (
    <div className="tm-ticker">
      <span className="tm-ticker-brand">RIPS · 04·22·26 · 14:08:17 EDT</span>
      {items.map(([l, v], i) => (
        <span key={i} className="tm-ticker-item">
          <span className="tm-ticker-label">{l}</span>
          <span className="tm-ticker-val">{v}</span>
        </span>
      ))}
    </div>
  );
}

// ── Top header ────────────────────────────────────────────
function Header({ onCmd }) {
  return (
    <div className="tm-header">
      <div className="tm-brand">
        <div className="tm-brand-mark" />
        RIPS <small>TERMINAL</small>
      </div>
      <nav className="tm-nav">
        <a className="active" href="#"><kbd>F1</kbd>DASH</a>
        <a href="#"><kbd>F2</kbd>JOBS</a>
        <a href="#"><kbd>F3</kbd>RUNS</a>
        <a href="#"><kbd>F4</kbd>AUDIT</a>
        <a href="#"><kbd>F5</kbd>WRK</a>
        <a href="#"><kbd>F6</kbd>CATG</a>
        <a href="#"><kbd>F7</kbd>TRACE</a>
      </nav>
      <div className="tm-cmd" onClick={onCmd}>
        <span className="tm-cmd-prompt">&gt;_</span>
        <span className="tm-dim">type a command · "JOB 4821" · "RUN CMP r1 r2" · "WRK 07"</span>
        <span className="tm-cmd-hint"><kbd>⌘K</kbd></span>
      </div>
      <div className="tm-header-right">
        <Dot tone="lime" pulse /> <span className="tm-dim">sse</span>
        <span className="tm-dim">·</span>
        <span>mjg@rips-prod</span>
      </div>
    </div>
  );
}

// ── KPI row ───────────────────────────────────────────────
function KpiStrip() {
  const d = DATA;
  const pct = (d.cluster.cpuInUse / d.cluster.cpuCapacity * 100).toFixed(0);
  const gpct = (d.cluster.gpuInUse / d.cluster.gpuCapacity * 100).toFixed(0);
  return (
    <div className="tm-kpi-row">
      <div className="tm-kpi">
        <div className="tm-kpi-label">Active Jobs <Dot tone="lime" pulse /></div>
        <div className="tm-kpi-val">3 <span className="tm-kpi-unit">running · 1 queued</span></div>
        <div className="tm-kpi-sub"><Sparkline data={d.ledgerSpark.slice(-24)} width={88} height={14} color="#4cc9f0" dots /> <span className="tm-pos">+12.4%</span> <span className="tm-faint">vs 24h avg</span></div>
      </div>
      <div className="tm-kpi">
        <div className="tm-kpi-label">CPU Utilization</div>
        <div className="tm-kpi-val">{pct}<span className="tm-kpi-unit">%</span> <span className="tm-kpi-unit">· {d.cluster.cpuInUse}/{d.cluster.cpuCapacity}c</span></div>
        <div className="tm-kpi-sub"><SparkBars data={d.ledgerSpark.slice(-20).map((v,i,a) => v - (a[i-1]||v))} width={88} height={14} color="#4cc9f0" /> <span className="tm-dim">14 workers · 2 offline</span></div>
      </div>
      <div className="tm-kpi">
        <div className="tm-kpi-label">GPU Utilization</div>
        <div className="tm-kpi-val">{gpct}<span className="tm-kpi-unit">%</span> <span className="tm-kpi-unit">· {d.cluster.gpuInUse}/{d.cluster.gpuCapacity}u</span></div>
        <div className="tm-kpi-sub"><SparkBars data={d.ledgerSpark.slice(-20).map((v,i,a) => v - (a[i-1]||v))} width={88} height={14} color="#b892ff" /> <span className="tm-dim">Metal 2 · Vulkan 2</span></div>
      </div>
      <div className="tm-kpi">
        <div className="tm-kpi-label">Ledger Rows / 24h</div>
        <div className="tm-kpi-val">4.82<span className="tm-kpi-unit">B</span></div>
        <div className="tm-kpi-sub"><Sparkline data={d.ledgerSpark} width={88} height={14} color="#a7e05e" fill="#a7e05e" dots /> <span className="tm-pos">▲ 4.1%</span></div>
      </div>
      <div className="tm-kpi">
        <div className="tm-kpi-label">Reserves · STAT</div>
        <div className="tm-kpi-val">412.8<span className="tm-kpi-unit">M</span></div>
        <div className="tm-kpi-sub"><Sparkline data={d.pnlByBasis[0].spark} width={88} height={14} color="#f9c846" dots /> <Delta v={2.4} unit="%" /></div>
      </div>
      <div className="tm-kpi">
        <div className="tm-kpi-label">Reserves · GAAP</div>
        <div className="tm-kpi-val">388.2<span className="tm-kpi-unit">M</span></div>
        <div className="tm-kpi-sub"><Sparkline data={d.pnlByBasis[1].spark} width={88} height={14} color="#ff5d8f" dots /> <Delta v={-1.1} unit="%" /></div>
      </div>
      <div className="tm-kpi">
        <div className="tm-kpi-label">Queue Depth</div>
        <div className="tm-kpi-val">7 <span className="tm-kpi-unit">jobs · 2.1h</span></div>
        <div className="tm-kpi-sub"><span className="tm-amber">● 1 gpu-blocked</span> <span className="tm-faint">· est ETA</span></div>
      </div>
      <div className="tm-kpi">
        <div className="tm-kpi-label">Direction Changes · 24h</div>
        <div className="tm-kpi-val">8 <span className="tm-kpi-unit">accts</span></div>
        <div className="tm-kpi-sub"><span className="tm-amber">● 2 new</span> <span className="tm-faint">· S41010, S63020…</span></div>
      </div>
    </div>
  );
}

// ── Active job focus panel ────────────────────────────────
function ActiveJobPanel() {
  const d = DATA;
  const job = d.jobs[0];
  const p = d.activePhase;
  return (
    <Panel title="Active Job · Focus" code="JOB 4821"
      right={<><Dot tone="lime" pulse /> streaming · <span>eta {job.eta}</span></>}>
      <div style={{ display: 'flex', alignItems: 'baseline', gap: 10, flexWrap: 'wrap', marginBottom: 6 }}>
        <div className="tm-mono" style={{ fontSize: 13, color: 'var(--tm-ink-2)' }}>{job.name}</div>
        <BasisTag basis={job.basis} />
        <StatusTag status={job.status} />
        <span className="tm-mono tm-dim" style={{ fontSize: 10, marginLeft: 'auto' }}>
          <span className="tm-cyan">{job.id}</span> · {job.owner} · {job.started}
        </span>
      </div>
      <div style={{ display: 'grid', gridTemplateColumns: 'auto 1fr auto', gap: 8, alignItems: 'center', marginBottom: 8 }}>
        <span className="tm-mono" style={{ fontSize: 11, color: 'var(--tm-cyan)' }}>{(job.progress * 100).toFixed(1)}%</span>
        <div className="tm-progress"><div className="tm-progress-fill" style={{ width: `${job.progress * 100}%` }} /></div>
        <span className="tm-mono tm-dim" style={{ fontSize: 10 }}>687 / 1,024 scen · {job.reserveMode}</span>
      </div>
      <div className="tm-pipeline">
        {p.timings.map((s, i) => (
          <div key={s.name} className={`tm-pipeline-step ${i < p.index ? 'done' : i === p.index ? 'active' : 'pending'}`}>
            <div className="tm-pipeline-i">{String(i + 1).padStart(2, '0')} · {i < p.index ? 'done' : i === p.index ? 'live' : 'pending'}</div>
            <div className="tm-pipeline-n">{s.name}</div>
            <div className="tm-pipeline-t">{s.ms ? `${(s.ms / 1000).toFixed(2)}s` : '—'}</div>
          </div>
        ))}
      </div>
      <div style={{ marginTop: 8, fontFamily: 'var(--tm-mono)', fontSize: 11, color: 'var(--tm-ink-dim)' }}>
        <span style={{ color: 'var(--tm-cyan)' }}>[phase 4]</span> {p.sub}
      </div>
    </Panel>
  );
}

// ── Jobs table ────────────────────────────────────────────
function JobsTable() {
  const d = DATA;
  return (
    <Panel title="Jobs" code="JOB" right={<><span className="tm-faint">7 items · </span><span className="tm-cyan">↻ 1s</span></>} pad={false}>
      <table className="tm-table">
        <thead>
          <tr>
            <th></th>
            <th>ID</th>
            <th>Name</th>
            <th>Basis</th>
            <th>Phase</th>
            <th className="tm-num">Scen</th>
            <th className="tm-num">ETA</th>
            <th>Worker</th>
            <th>Progress</th>
            <th>Status</th>
          </tr>
        </thead>
        <tbody>
          {d.jobs.map((j, i) => (
            <tr key={j.id} className={i === 0 ? 'tm-row-active' : ''}>
              <td style={{ width: 18 }}><StatusDot status={j.status} /></td>
              <td className="tm-mono" style={{ color: 'var(--tm-cyan)' }}>{j.id}</td>
              <td style={{ color: 'var(--tm-ink-2)' }}>{j.name}</td>
              <td><BasisTag basis={j.basis} /></td>
              <td className="tm-mono tm-dim" style={{ fontSize: 10.5 }}>{j.phase}</td>
              <td className="tm-num tm-dim">{j.scenarios.replace(' ', '')}</td>
              <td className="tm-num tm-mono">{j.eta}</td>
              <td className="tm-mono tm-dim" style={{ fontSize: 10.5 }}>{j.worker}</td>
              <td style={{ width: 140 }}>
                {j.spark ?
                  <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                    <div className="tm-progress" style={{ width: 70 }}><div className={`tm-progress-fill ${j.status === 'failed' ? 'tm-progress-err' : j.status === 'completed' ? 'tm-progress-done' : ''}`} style={{ width: `${j.progress * 100}%` }} /></div>
                    <span className="tm-mono tm-dim" style={{ fontSize: 10 }}>{(j.progress * 100).toFixed(0)}%</span>
                  </div>
                  : <span className="tm-faint tm-mono">—</span>}
              </td>
              <td><StatusTag status={j.status} /></td>
            </tr>
          ))}
        </tbody>
      </table>
    </Panel>
  );
}

// ── Scenario heat strip (signature) ───────────────────────
function HeatPanel() {
  const d = DATA;
  const [size, setSize] = React.useState({ w: 520, h: 220 });
  const ref = React.useRef();
  React.useEffect(() => {
    if (!ref.current) return;
    const ro = new ResizeObserver(([e]) => {
      setSize({ w: Math.max(120, e.contentRect.width), h: Math.max(80, e.contentRect.height - 40) });
    });
    ro.observe(ref.current);
    return () => ro.disconnect();
  }, []);
  return (
    <Panel title="Scenario Fan · AIRG 1024 · Surplus" code="HEAT"
      right={<><span className="tm-faint">64 scn × 60m · sorted by terminal</span></>} pad={false}>
      <div ref={ref} style={{ display: 'flex', flexDirection: 'column', height: '100%' }}>
        <div style={{ padding: '6px 10px 4px', display: 'flex', justifyContent: 'space-between', fontFamily: 'var(--tm-mono)', fontSize: 9.5, color: 'var(--tm-ink-faint)' }}>
          <span>scenarios · top = surplus · bottom = deficit</span>
          <span>m=0 → m=60</span>
        </div>
        <div className="tm-heat-body" style={{ flex: 1, minHeight: 0 }}>
          <HeatStrip matrix={d.heat} width={size.w} height={size.h} />
        </div>
        <div style={{ padding: '6px 10px', display: 'flex', alignItems: 'center', gap: 8, fontFamily: 'var(--tm-mono)', fontSize: 9.5, color: 'var(--tm-ink-faint)', borderTop: '1px solid var(--tm-rule)' }}>
          <span>deficit</span>
          <div className="tm-heat-bar" />
          <span>surplus</span>
          <span style={{ marginLeft: 'auto', color: 'var(--tm-amber)' }}>◀ CTE70 tail · 19 scenarios</span>
        </div>
      </div>
    </Panel>
  );
}

// ── Reserves by basis ─────────────────────────────────────
function ReservesPanel() {
  const d = DATA;
  return (
    <Panel title="Reserves by Basis" code="RSV">
      <table className="tm-table" style={{ marginBottom: 8 }}>
        <thead>
          <tr>
            <th>Basis</th>
            <th className="tm-num">Reserve ($M)</th>
            <th className="tm-num">AV ($M)</th>
            <th className="tm-num">Δ%</th>
            <th>Trend · 36m</th>
          </tr>
        </thead>
        <tbody>
          {d.pnlByBasis.map(b => (
            <tr key={b.basis}>
              <td><BasisTag basis={b.basis} /> <span className="tm-dim" style={{ fontSize: 10 }}>{b.label}</span></td>
              <td className="tm-num" style={{ color: 'var(--tm-ink-2)' }}>{b.reserve.toFixed(1)}</td>
              <td className="tm-num">{b.av.toFixed(1)}</td>
              <td className="tm-num"><Delta v={b.delta} unit="%" /></td>
              <td><Sparkline data={b.spark} width={140} height={20} color={b.basis === 'STAT' ? '#4cc9f0' : b.basis === 'GAAP' ? '#b892ff' : '#f9c846'} dots /></td>
            </tr>
          ))}
        </tbody>
      </table>
      <div style={{ borderTop: '1px solid var(--tm-rule)', paddingTop: 8, fontFamily: 'var(--tm-mono)', fontSize: 10.5, color: 'var(--tm-ink-dim)', display: 'flex', justifyContent: 'space-between' }}>
        <span>multi-basis accounting · balanced @ 100.000%</span>
        <span className="tm-pos">▲ all bases reconciled</span>
      </div>
    </Panel>
  );
}

// ── Block-month strip ─────────────────────────────────────
function BlockMonthPanel() {
  const d = DATA;
  return (
    <Panel title="Block-Month · J-4818 (live)" code="BM" pad={false}
      right={<span className="tm-faint">48 months · click to drill</span>}>
      <div className="tm-bm-strip">
        {d.blockMonths.map((b, i) => (
          <div key={b.m} className="tm-bm-cell">
            <div className="tm-bm-m">M{String(b.m).padStart(2, '0')}</div>
            <Sparkline data={b.sparkAv} width={46} height={14} color={b.cf < 0 ? '#ff4d5a' : '#4cc9f0'} />
            <div className="tm-bm-v">{b.av.toFixed(1)}</div>
            <div style={{ color: b.cf >= 0 ? 'var(--tm-pos)' : 'var(--tm-neg)', fontSize: 9.5 }}>
              {b.cf >= 0 ? '+' : ''}{b.cf.toFixed(1)}
            </div>
          </div>
        ))}
      </div>
    </Panel>
  );
}

// ── Event log ─────────────────────────────────────────────
function EventLog() {
  const d = DATA;
  return (
    <Panel title="Live Events · SSE" code="EVT"
      right={<><Dot tone="lime" pulse /> <span className="tm-faint">tailing · 428/s</span></>} pad={false}>
      <div className="tm-log">
        {d.events.map((e, i) => (
          <div key={i} className="tm-log-row">
            <span className="tm-log-t">{e.t}</span>
            <span className={`tm-log-lvl tm-log-lvl-${e.lvl}`}>{e.lvl}</span>
            <span className="tm-log-src">{e.src}</span>
            <span className="tm-log-msg">{e.msg}</span>
          </div>
        ))}
      </div>
    </Panel>
  );
}

// ── Workers panel ─────────────────────────────────────────
function WorkersPanel() {
  const d = DATA;
  return (
    <Panel title="Workers" code="WRK" pad={false}
      right={<span className="tm-faint">{d.cluster.workersOnline}/{d.cluster.workers}</span>}>
      <table className="tm-table">
        <thead>
          <tr>
            <th></th>
            <th>ID</th>
            <th>Host · Arch</th>
            <th>GPU</th>
            <th>Load</th>
            <th>Mem</th>
            <th className="tm-num">J</th>
            <th className="tm-num">Ping</th>
          </tr>
        </thead>
        <tbody>
          {d.workers.map(w => (
            <tr key={w.id}>
              <td style={{ width: 18 }}><Dot tone={w.offline ? 'slate' : w.load > 0.85 ? 'red' : w.load > 0.5 ? 'amber' : 'lime'} /></td>
              <td className="tm-mono" style={{ color: 'var(--tm-cyan)' }}>{w.id}</td>
              <td className="tm-mono tm-dim" style={{ fontSize: 10 }}>{w.host} <span className="tm-faint">· {w.arch}</span></td>
              <td className="tm-mono" style={{ fontSize: 10, color: w.gpu ? 'var(--tm-violet)' : 'var(--tm-ink-faint)' }}>{w.gpu || '—'}</td>
              <td style={{ width: 80 }}>
                <div style={{ display: 'flex', alignItems: 'center', gap: 4 }}>
                  <div className="tm-progress" style={{ width: 50 }}>
                    <div className="tm-progress-fill" style={{ width: `${w.load * 100}%`, background: w.load > 0.85 ? 'var(--tm-neg)' : w.load > 0.5 ? 'var(--tm-amber)' : 'var(--tm-lime)' }} />
                  </div>
                  <span className="tm-mono" style={{ fontSize: 9.5, color: 'var(--tm-ink-dim)' }}>{(w.load * 100).toFixed(0)}</span>
                </div>
              </td>
              <td className="tm-num tm-mono tm-dim" style={{ fontSize: 10 }}>{(w.mem * 100).toFixed(0)}%</td>
              <td className="tm-num">{w.jobs}</td>
              <td className="tm-num tm-mono" style={{ color: w.ping > 500 ? 'var(--tm-neg)' : w.ping > 50 ? 'var(--tm-amber)' : 'var(--tm-ink-dim)', fontSize: 10 }}>{w.ping > 500 ? '∞' : `${w.ping}ms`}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </Panel>
  );
}

// ── Stochastic fan (replaces heat-strip as the signature viz) ──
function FanPanel() {
  const d = DATA;
  const [size, setSize] = React.useState({ w: 520, h: 220 });
  const ref = React.useRef();
  React.useEffect(() => {
    if (!ref.current) return;
    const ro = new ResizeObserver(([e]) => setSize({
      w: Math.max(200, e.contentRect.width - 56),
      h: Math.max(120, e.contentRect.height - 76),
    }));
    ro.observe(ref.current);
    return () => ro.disconnect();
  }, []);

  // Percentile summary at terminal time
  const terminal = d.fan.map(p => p[p.length - 1]).sort((a, b) => a - b);
  const pct = p => terminal[Math.floor((terminal.length - 1) * p)];
  const p5 = pct(0.05), p50 = pct(0.5), p95 = pct(0.95), p30 = pct(0.30);
  const fmt = v => v.toFixed(3);

  return (
    <Panel title="Reserve Fan · CTE70 · 120 AIRG paths" code="FAN" pad={false}
      right={<><span className="tm-faint">CTE70 tail · p30 drives reserve</span></>}>
      <div ref={ref} style={{ height: '100%', display: 'flex', flexDirection: 'column' }}>
        <div style={{ padding: '6px 10px 4px', display: 'flex', justifyContent: 'space-between', fontFamily: 'var(--tm-mono)', fontSize: 9.5, color: 'var(--tm-ink-faint)' }}>
          <span>surplus · indexed to m=0</span>
          <span>t = 0 → 48m</span>
        </div>
        <div style={{ flex: 1, minHeight: 0, display: 'flex' }}>
          {/* Y-axis percentile ladder */}
          <div style={{ width: 56, padding: '4px 6px 4px 10px', display: 'flex', flexDirection: 'column', justifyContent: 'space-between', fontFamily: 'var(--tm-mono)', fontSize: 9.5, color: 'var(--tm-ink-faint)', borderRight: '1px solid var(--tm-rule)' }}>
            <span>p95 <span className="tm-dim">{fmt(p95)}</span></span>
            <span className="tm-cyan">p50 <span className="tm-dim">{fmt(p50)}</span></span>
            <span className="tm-amber">p30 <span className="tm-dim">{fmt(p30)}</span></span>
            <span className="tm-neg">p5 &nbsp;<span className="tm-dim">{fmt(p5)}</span></span>
          </div>
          <div style={{ flex: 1, minWidth: 0, padding: 10, position: 'relative' }}>
            <FanChart paths={d.fan} width={size.w} height={size.h} />
            {/* CTE70 shaded tail marker */}
            <div style={{ position: 'absolute', right: 10, top: 10, bottom: 34, width: 1, background: 'rgba(249,200,70,0.4)' }} />
          </div>
        </div>
        <div style={{ padding: '6px 10px', borderTop: '1px solid var(--tm-rule)', display: 'grid', gridTemplateColumns: 'repeat(4, 1fr)', gap: 10, fontFamily: 'var(--tm-mono)', fontSize: 10, color: 'var(--tm-ink-dim)' }}>
          <div><span className="tm-faint">paths </span><span style={{ color: 'var(--tm-ink-2)' }}>120</span></div>
          <div><span className="tm-faint">horizon </span><span style={{ color: 'var(--tm-ink-2)' }}>48m</span></div>
          <div><span className="tm-faint">metric </span><span style={{ color: 'var(--tm-ink-2)' }}>CTE70</span></div>
          <div><span className="tm-faint">seed </span><span style={{ color: 'var(--tm-ink-2)' }}>AIRG·v7.3</span></div>
        </div>
      </div>
    </Panel>
  );
}

// ── Footer ────────────────────────────────────────────────
function Footer() {
  return (
    <div className="tm-footer">
      <Fkey k="F1" label="dash" />
      <Fkey k="F2" label="jobs" />
      <Fkey k="F3" label="runs" />
      <Fkey k="F4" label="audit" />
      <Fkey k="F5" label="wrk" />
      <Fkey k="F6" label="catg" />
      <Fkey k="F7" label="trace" />
      <Fkey k="F8" label="new-job" />
      <Fkey k="⌘K" label="cmd" />
      <Fkey k="?" label="help" />
      <div className="tm-footer-right">
        <span className="tm-dim">sse</span> <Dot tone="lime" pulse />
        <span className="tm-dim">·</span>
        <span>14,823 evts/min</span>
        <span className="tm-dim">·</span>
        <span>mjg @ rips-prod-01</span>
      </div>
    </div>
  );
}

// ── Full dashboard ────────────────────────────────────────
function Dashboard({ layout = 'standard' }) {
  const [cmdOpen, setCmdOpen] = React.useState(false);
  const items = [
    { code: 'JOB 4821', label: 'Open Active Job · IUL Block 17', hint: 'running · 67%' },
    { code: 'JOB NEW',  label: 'Submit new projection run', hint: 'F8' },
    { code: 'RUN CMP',  label: 'Compare runs · STAT vs GAAP', hint: 'pick 2+' },
    { code: 'WRK 07',   label: 'Inspect worker wrk-07 · Metal M3 Ultra', hint: '96% load' },
    { code: 'AUDIT',    label: 'Open audit portal · lineage + mfest', hint: 'F4' },
    { code: 'CATG',     label: 'Browse product / assumption catalog', hint: 'F6' },
    { code: 'TRACE',    label: 'Fund movement trace · per-contract', hint: 'F7' },
    { code: 'HEAT',     label: 'Scenario heatmap · AIRG', hint: 'current' },
    { code: 'DIR CHG',  label: 'Direction changes · last 24h', hint: '8 accounts' },
    { code: 'SHUT',     label: 'Shutdown queue · drain gracefully', hint: 'danger' },
  ];
  React.useEffect(() => {
    const fn = (e) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') { e.preventDefault(); setCmdOpen(true); }
      if (e.key === 'Escape') setCmdOpen(false);
    };
    window.addEventListener('keydown', fn);
    return () => window.removeEventListener('keydown', fn);
  }, []);

  // Layout variants
  const layoutStyles = {
    standard: {
      display: 'grid',
      gridTemplateColumns: 'minmax(0, 2fr) minmax(0, 1fr)',
      gridTemplateRows: 'auto auto minmax(220px, 1fr) minmax(180px, 260px)',
      gap: 1,
      background: 'var(--tm-rule)',
      flex: 1,
      minHeight: 0,
    },
    quadrant: {
      display: 'grid',
      gridTemplateColumns: '1fr 1fr',
      gridTemplateRows: 'auto 1fr 1fr',
      gap: 1,
      background: 'var(--tm-rule)',
      flex: 1,
      minHeight: 0,
    },
    stacked: {
      display: 'grid',
      gridTemplateColumns: '1fr',
      gridTemplateRows: 'auto auto auto auto',
      gap: 1,
      background: 'var(--tm-rule)',
      flex: 1,
      minHeight: 0,
      overflowY: 'auto',
    }
  };
  const style = layoutStyles[layout] || layoutStyles.standard;

  return (
    <div className="tm-artboard">
      <Ticker />
      <Header onCmd={() => setCmdOpen(true)} />
      <div style={{ borderBottom: '1px solid var(--tm-rule)' }}><KpiStrip /></div>
      {layout === 'standard' && (
        <div style={style}>
          <div style={{ gridColumn: '1 / 2', gridRow: '1 / 2' }}><ActiveJobPanel /></div>
          <div style={{ gridColumn: '2 / 3', gridRow: '1 / 3' }}><FanPanel /></div>
          <div style={{ gridColumn: '1 / 2', gridRow: '2 / 4' }}><JobsTable /></div>
          <div style={{ gridColumn: '2 / 3', gridRow: '3 / 4' }}><ReservesPanel /></div>
          <div style={{ gridColumn: '1 / 2', gridRow: '4 / 5' }}><BlockMonthPanel /></div>
          <div style={{ gridColumn: '2 / 3', gridRow: '4 / 5' }}><EventLog /></div>
        </div>
      )}
      {layout === 'quadrant' && (
        <div style={style}>
          <div><ActiveJobPanel /></div>
          <div><AttentionPanel /></div>
          <div><JobsTable /></div>
          <div><FanPanel /></div>
          <div><WorkersPanel /></div>
          <div><EventLog /></div>
        </div>
      )}
      {layout === 'stacked' && (
        <div style={style}>
          <ActiveJobPanel />
          <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 1, background: 'var(--tm-rule)' }}>
            <JobsTable />
            <FanPanel />
          </div>
          <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 1, background: 'var(--tm-rule)' }}>
            <ReservesPanel />
            <BlockMonthPanel />
          </div>
          <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 1, background: 'var(--tm-rule)' }}>
            <WorkersPanel />
            <EventLog />
          </div>
        </div>
      )}
      <Footer />
      <CmdK open={cmdOpen} onClose={() => setCmdOpen(false)} items={items} />
    </div>
  );
}

// ── Attention panel — compact operator briefing ──────────
function AttentionPanel() {
  const items = [
    { sev: 'err',  code: 'J-4816', title: 'ALM diverged @ m=142', detail: 'cash residual 1.2M · aborted · 10:14', action: 'retry' },
    { sev: 'warn', code: 'S41010', title: 'Direction change · sign flip', detail: 'J-4821 · m=287 · 2 new accts 24h', action: 'trace' },
    { sev: 'warn', code: 'wrk-07', title: 'GPU thermal · 87°C', detail: 'Metal M3 Ultra · throttle imminent', action: 'drain' },
    { sev: 'info', code: 'QUEUE',  title: '1 job gpu-blocked', detail: 'J-4819 waiting · est 28m for slot', action: 'reprioritize' },
    { sev: 'info', code: 'SCHEMA', title: 'CH schema v2026.04.17 deployed', detail: '2 columns added · backfill OK', action: 'review' },
  ];
  const toneFor = s => s === 'err' ? 'red' : s === 'warn' ? 'amber' : 'cyan';
  const dotFor  = s => s === 'err' ? 'red' : s === 'warn' ? 'amber' : 'cyan';
  return (
    <Panel title="Attention" code="ATN" pad={false}
      right={<><span className="tm-neg">● 1</span> <span className="tm-amber">● 2</span> <span className="tm-cyan">● 2</span></>}>
      <div>
        {items.map((it, i) => (
          <div key={i} style={{
            display: 'grid',
            gridTemplateColumns: 'auto auto 1fr auto',
            gap: 10,
            alignItems: 'center',
            padding: '7px 10px',
            borderBottom: '1px solid var(--tm-rule)',
            fontFamily: 'var(--tm-mono)',
            fontSize: 11,
            cursor: 'pointer',
          }}>
            <Dot tone={dotFor(it.sev)} pulse={it.sev !== 'info'} />
            <Tag tone={toneFor(it.sev)}>{it.code}</Tag>
            <div style={{ minWidth: 0 }}>
              <div style={{ color: 'var(--tm-ink-2)', whiteSpace: 'nowrap', overflow: 'hidden', textOverflow: 'ellipsis' }}>{it.title}</div>
              <div className="tm-dim" style={{ fontSize: 10, whiteSpace: 'nowrap', overflow: 'hidden', textOverflow: 'ellipsis' }}>{it.detail}</div>
            </div>
            <span className="tm-cyan" style={{ fontSize: 10, letterSpacing: '0.08em', textTransform: 'uppercase' }}>{it.action} ›</span>
          </div>
        ))}
      </div>
    </Panel>
  );
}

Object.assign(window, { Dashboard, AttentionPanel, Ticker, Footer });
