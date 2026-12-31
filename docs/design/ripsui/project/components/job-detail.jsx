// Job Detail screen — drilled view of a running job.
// Uses shared Panel/Sparkline/Tag/Dot/Fkey/CmdK/FanChart/HeatStrip primitives.

function JobDetailHeader({ job }) {
  return (
    <div style={{ display: 'flex', alignItems: 'stretch', borderBottom: '1px solid var(--tm-rule-2)', background: 'var(--tm-bg-2)' }}>
      <div style={{ padding: '10px 16px', borderRight: '1px solid var(--tm-rule)', display: 'flex', flexDirection: 'column', gap: 4, minWidth: 280 }}>
        <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
          <Dot tone="lime" pulse />
          <span className="tm-mono" style={{ fontSize: 13, color: 'var(--tm-cyan)', letterSpacing: '0.06em' }}>{job.id}</span>
          <Tag tone="cyan">{job.basis}</Tag>
          <Tag tone="pos">{job.status}</Tag>
        </div>
        <div style={{ fontSize: 14, color: 'var(--tm-ink-2)', fontWeight: 600 }}>{job.name}</div>
        <div className="tm-mono tm-dim" style={{ fontSize: 10 }}>
          owner <span style={{ color: 'var(--tm-violet)' }}>{job.owner}</span> · started {job.started} · {job.reserveMode}
        </div>
      </div>
      <div style={{ flex: 1, display: 'grid', gridTemplateColumns: 'repeat(5, 1fr)' }}>
        {[
          ['Progress', '67.1', '%', 'cyan'],
          ['Scenarios', '687', '/1,024', 'ink-2'],
          ['ETA', '00:11:42', '', 'ink-2'],
          ['Elapsed', '00:46:33', '', 'dim'],
          ['Rows Written', '312.4', 'M', 'lime'],
        ].map(([l, v, u, c], i) => (
          <div key={i} style={{ padding: '10px 14px', borderRight: '1px solid var(--tm-rule)', display: 'flex', flexDirection: 'column', gap: 4 }}>
            <div style={{ fontSize: 9.5, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontWeight: 600 }}>{l}</div>
            <div className="tm-mono" style={{ fontSize: 18, color: `var(--tm-${c === 'ink-2' ? 'ink-2' : c})` }}>
              {v}<span style={{ fontSize: 11, color: 'var(--tm-ink-dim)' }}>{u}</span>
            </div>
          </div>
        ))}
      </div>
      <div style={{ padding: '10px 14px', display: 'flex', alignItems: 'center', gap: 8 }}>
        <button className="tm-btn tm-btn-ghost">PAUSE</button>
        <button className="tm-btn tm-btn-danger">KILL</button>
      </div>
    </div>
  );
}

// ─── Setup + Work Progress ─────────────────────────────────
// Setup is a single strip. Below that, per-block progress table (work = policies × scenarios × months).
function BlockProgressPanel() {
  const setupDone = true;
  const blocks = [
    { id: 'IUL-A',  name: 'IUL Accumulator',  policies: 88042, scenariosDone: 1024, scenariosTotal: 1024, state: 'done',    pctWork: 1.00, curM: 360, thru: '—',       eta: '—',    reservedDone: true,  bal: 'ok' },
    { id: 'IUL-B',  name: 'IUL Protection',   policies: 42118, scenariosDone: 1024, scenariosTotal: 1024, state: 'done',    pctWork: 1.00, curM: 360, thru: '—',       eta: '—',    reservedDone: true,  bal: 'ok' },
    { id: 'VUL-A',  name: 'VUL Survivor',     policies: 31204, scenariosDone: 812,  scenariosTotal: 1024, state: 'active',  pctWork: 0.79, curM: 287, thru: '214 pol/s · 42 scn/m', eta: '00:04:18', reservedDone: false, bal: 'ok' },
    { id: 'VUL-B',  name: 'VUL Legacy',       policies: 19872, scenariosDone: 512,  scenariosTotal: 1024, state: 'active',  pctWork: 0.50, curM: 194, thru: '188 pol/s · 38 scn/m', eta: '00:07:02', reservedDone: false, bal: 'ok' },
    { id: 'TERM-C', name: 'Term · 20yr',      policies: 142418, scenariosDone: 256, scenariosTotal: 1024, state: 'active',  pctWork: 0.25, curM: 82,  thru: '612 pol/s · 28 scn/m', eta: '00:11:40', reservedDone: false, bal: 'warn' },
    { id: 'WL-A',   name: 'Whole Life',       policies: 68214, scenariosDone: 0,    scenariosTotal: 1024, state: 'queued',  pctWork: 0.00, curM: 0,   thru: '—',       eta: '00:14:22', reservedDone: false, bal: '—' },
    { id: 'ANN-A',  name: 'Fixed Annuity',    policies: 22418, scenariosDone: 0,    scenariosTotal: 1024, state: 'queued',  pctWork: 0.00, curM: 0,   thru: '—',       eta: '00:18:44', reservedDone: false, bal: '—' },
  ];
  return (
    <Panel title="Block Progress" code="BLK" pad={false}
      right={<><span className="tm-faint">work unit: policies × scenarios × months</span></>}>
      {/* Setup strip */}
      <div style={{ display: 'flex', alignItems: 'center', gap: 12, padding: '8px 12px', borderBottom: '1px solid var(--tm-rule)', background: 'rgba(46,194,126,0.04)', fontFamily: 'var(--tm-mono)', fontSize: 11 }}>
        <span className="tm-pos" style={{ fontSize: 10 }}>✓</span>
        <span style={{ fontSize: 9.5, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontWeight: 600 }}>Setup</span>
        <span className="tm-dim">inforce loaded · assumption recipe ASM-2026-Q1-v3 resolved · ledger init · scenario set SS-41 · 1,024 paths · 360 months · 7 blocks</span>
        <span className="tm-faint" style={{ marginLeft: 'auto', fontSize: 10 }}>3.21s</span>
      </div>
      <table className="tm-table">
        <thead>
          <tr>
            <th>Block</th>
            <th>Product</th>
            <th className="tm-num">Policies</th>
            <th className="tm-num">Scn</th>
            <th>Work · p × s × m</th>
            <th className="tm-num">% done</th>
            <th className="tm-num">m cur</th>
            <th>Throughput</th>
            <th className="tm-num">ETA</th>
            <th>Bal</th>
          </tr>
        </thead>
        <tbody>
          {blocks.map(b => {
            const tone = b.state === 'done' ? 'pos' : b.state === 'active' ? 'cyan' : 'slate';
            const pctColor = b.state === 'done' ? 'var(--tm-pos)' : b.state === 'active' ? 'var(--tm-cyan)' : 'var(--tm-ink-faint)';
            return (
              <tr key={b.id}>
                <td style={{ width: 96 }}>
                  <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                    {b.state === 'done'   && <span className="tm-pos tm-mono" style={{ fontSize: 10 }}>✓</span>}
                    {b.state === 'active' && <Dot tone="lime" pulse />}
                    {b.state === 'queued' && <span className="tm-faint tm-mono" style={{ fontSize: 10 }}>◌</span>}
                    <span className="tm-mono" style={{ color: 'var(--tm-cyan)', fontSize: 11 }}>{b.id}</span>
                  </span>
                </td>
                <td className="tm-dim" style={{ fontSize: 11 }}>{b.name}</td>
                <td className="tm-num tm-mono">{b.policies.toLocaleString()}</td>
                <td className="tm-num tm-mono" style={{ color: b.state === 'active' ? 'var(--tm-ink-2)' : undefined }}>{b.scenariosDone}/{b.scenariosTotal}</td>
                <td style={{ width: 200 }}>
                  <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                    <div className="tm-progress" style={{ flex: 1, height: 6 }}>
                      <div className="tm-progress-fill" style={{ width: `${b.pctWork * 100}%`, background: pctColor }} />
                    </div>
                  </div>
                </td>
                <td className="tm-num tm-mono" style={{ color: pctColor }}>{(b.pctWork * 100).toFixed(1)}</td>
                <td className="tm-num tm-mono tm-dim">{b.curM || '—'}</td>
                <td className="tm-mono" style={{ fontSize: 10.5, color: b.state === 'active' ? 'var(--tm-ink)' : 'var(--tm-ink-faint)' }}>{b.thru}</td>
                <td className="tm-num tm-mono tm-dim">{b.eta}</td>
                <td>
                  {b.bal === 'ok'   && <span className="tm-pos tm-mono" style={{ fontSize: 10 }}>✓</span>}
                  {b.bal === 'warn' && <Tag tone="amber">chk</Tag>}
                  {b.bal === '—'    && <span className="tm-faint tm-mono" style={{ fontSize: 10 }}>—</span>}
                </td>
              </tr>
            );
          })}
          <tr style={{ background: 'rgba(76,201,240,0.04)', borderTop: '1px solid var(--tm-rule-2)' }}>
            <td className="tm-mono" style={{ color: 'var(--tm-ink-2)' }}>TOTAL</td>
            <td className="tm-dim">7 blocks</td>
            <td className="tm-num tm-mono" style={{ color: 'var(--tm-ink-2)' }}>414,286</td>
            <td className="tm-num tm-mono" style={{ color: 'var(--tm-ink-2)' }}>4,652/7,168</td>
            <td>
              <div className="tm-progress" style={{ height: 6 }}>
                <div className="tm-progress-fill" style={{ width: '67.1%' }} />
              </div>
            </td>
            <td className="tm-num tm-mono" style={{ color: 'var(--tm-cyan)' }}>67.1</td>
            <td colSpan={2} className="tm-dim">weighted across blocks</td>
            <td className="tm-num tm-mono" style={{ color: 'var(--tm-ink-2)' }}>00:11:42</td>
            <td><span className="tm-pos tm-mono" style={{ fontSize: 10 }}>6/7</span></td>
          </tr>
        </tbody>
      </table>
    </Panel>
  );
}

// ─── Live machine view — one worker at a time ─────────────
// Switches to another running machine as scenarios complete. Shows what IT is doing.
function LiveMachinePanel() {
  const [machineIdx, setMachineIdx] = React.useState(0);
  const machines = [
    { id: 'w-shard-07', block: 'VUL-A', scenario: 812, policyChunk: '14,201 / 31,204', curM: 287, mPerSec: 42.1, policiesPerSec: 214, cpu: 0.91, mem: '7.2/16 GB', iter: '287/360' },
    { id: 'w-shard-03', block: 'VUL-B', scenario: 512, policyChunk: '8,918 / 19,872',  curM: 194, mPerSec: 38.4, policiesPerSec: 188, cpu: 0.84, mem: '6.4/16 GB', iter: '194/360' },
    { id: 'w-shard-11', block: 'TERM-C', scenario: 256, policyChunk: '62,104 / 142,418', curM: 82, mPerSec: 28.2, policiesPerSec: 612, cpu: 0.78, mem: '9.8/16 GB', iter: '82/360' },
  ];
  React.useEffect(() => {
    const t = setInterval(() => setMachineIdx(i => (i + 1) % machines.length), 7000);
    return () => clearInterval(t);
  }, []);
  const m = machines[machineIdx];
  return (
    <Panel title="Live Machine · Sample" code="LMC" pad={false}
      right={<><Dot tone="lime" pulse /> <span className="tm-faint">cycling worker every 7s · {machineIdx + 1}/{machines.length}</span></>}>
      <div style={{ padding: '10px 12px', display: 'flex', flexDirection: 'column', gap: 10 }}>
        <div style={{ display: 'flex', alignItems: 'baseline', gap: 10 }}>
          <span className="tm-mono" style={{ color: 'var(--tm-cyan)', fontSize: 13 }}>{m.id}</span>
          <Tag tone="violet">SHARD</Tag>
          <span className="tm-dim" style={{ fontSize: 11 }}>working on</span>
          <span className="tm-mono" style={{ color: 'var(--tm-ink-2)' }}>{m.block}</span>
          <span className="tm-faint">·</span>
          <span className="tm-mono tm-dim" style={{ fontSize: 11 }}>scenario {m.scenario}</span>
        </div>
        <div style={{ display: 'grid', gridTemplateColumns: 'repeat(4, 1fr)', gap: 8 }}>
          {[
            ['policies', m.policyChunk, 'ink-2'],
            ['month iter', m.iter, 'cyan'],
            ['pol / s', m.policiesPerSec.toString(), 'lime'],
            ['scn-mo / s', m.mPerSec.toFixed(1), 'lime'],
          ].map(([l, v, c], i) => (
            <div key={i} style={{ padding: '6px 8px', border: '1px solid var(--tm-rule)', background: 'rgba(255,255,255,0.015)' }}>
              <div style={{ fontSize: 9, letterSpacing: '0.12em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontWeight: 600 }}>{l}</div>
              <div className="tm-mono" style={{ fontSize: 13, color: `var(--tm-${c})` }}>{v}</div>
            </div>
          ))}
        </div>
        {/* Month timeline for this worker's current scenario */}
        <div>
          <div style={{ display: 'flex', justifyContent: 'space-between', fontFamily: 'var(--tm-mono)', fontSize: 9.5, color: 'var(--tm-ink-faint)', marginBottom: 4 }}>
            <span>month 0</span><span>cur m={m.curM}</span><span>month 360</span>
          </div>
          <div style={{ position: 'relative', height: 10, background: 'rgba(255,255,255,0.04)', border: '1px solid var(--tm-rule)' }}>
            <div style={{ position: 'absolute', left: 0, top: 0, bottom: 0, width: `${(m.curM / 360) * 100}%`, background: 'linear-gradient(90deg, var(--tm-cyan), var(--tm-violet))' }} />
            <div style={{ position: 'absolute', left: `${(m.curM / 360) * 100}%`, top: -2, bottom: -2, width: 2, background: 'var(--tm-lime)', boxShadow: '0 0 8px var(--tm-lime)' }} />
          </div>
        </div>
        <div style={{ display: 'flex', gap: 14, fontFamily: 'var(--tm-mono)', fontSize: 10.5, color: 'var(--tm-ink-dim)' }}>
          <span>cpu <span style={{ color: m.cpu > 0.85 ? 'var(--tm-amber)' : 'var(--tm-ink-2)' }}>{(m.cpu * 100).toFixed(0)}%</span></span>
          <span>mem <span style={{ color: 'var(--tm-ink-2)' }}>{m.mem}</span></span>
          <span>queue <span style={{ color: 'var(--tm-ink-2)' }}>3 tasks</span></span>
          <span className="tm-faint">·</span>
          <span>last cpt <span style={{ color: 'var(--tm-pos)' }}>s=811 · m=360 · 212ms ago</span></span>
        </div>
      </div>
    </Panel>
  );
}

// ─── Notable Events — warn/error only, no tail ─────────────
function NotableEvents() {
  const events = [
    { t: '14:07:42', cat: 'BAL',    sev: 'warn',  block: 'TERM-C', msg: 'Residual $3.18 on G71010 @ s=241 m=062 — 2.4σ threshold; retrying next cycle.', action: 'trace' },
    { t: '14:03:11', cat: 'WORKER', sev: 'error', block: 'VUL-B',  msg: 'w-shard-09 dropped heartbeat > 30s; work reassigned to w-shard-03 (2 scenarios, 0 rows lost).', action: 'worker' },
    { t: '13:58:02', cat: 'WORKER', sev: 'warn',  block: 'VUL-A',  msg: 'w-shard-05 CPU saturation (98%) sustained 45s; preemptively rebalancing batch size 4,000 → 2,500.', action: 'worker' },
    { t: '13:44:18', cat: 'BAL',    sev: 'warn',  block: 'TERM-C', msg: 'Residual $1.92 on S71010 @ s=198 m=102 — within tolerance; flagged for post-run review.', action: 'trace' },
    { t: '13:22:08', cat: 'MILE',   sev: 'info',  block: 'IUL-B',  msg: 'Block complete · 1,024/1,024 scenarios · reserves written · checksum 7a2f…e104.', action: null },
    { t: '13:09:34', cat: 'MILE',   sev: 'info',  block: 'IUL-A',  msg: 'Block complete · 1,024/1,024 scenarios · reserves written · checksum b44e…a921.', action: null },
    { t: '12:58:21', cat: 'RUN',    sev: 'info',  block: '—',      msg: 'Setup complete in 3.21s. 7 blocks queued, 414,286 policies, 1,024 scenarios, 360 months.', action: null },
  ];
  return (
    <Panel title="Notable Events" code="ATT" pad={false}
      right={<span className="tm-faint">balance failures · worker drops · milestones · 7 shown</span>}>
      <div style={{ display: 'flex', flexDirection: 'column' }}>
        {events.map((e, i) => {
          const sevColor = e.sev === 'error' ? 'var(--tm-neg)' : e.sev === 'warn' ? 'var(--tm-amber)' : 'var(--tm-cyan)';
          return (
            <div key={i} style={{
              display: 'grid',
              gridTemplateColumns: '74px 60px 80px 1fr auto',
              gap: 10,
              padding: '8px 12px',
              borderBottom: '1px solid var(--tm-rule)',
              alignItems: 'flex-start',
              background: e.sev === 'error' ? 'rgba(255,77,90,0.04)' : 'transparent',
            }}>
              <span className="tm-mono tm-faint" style={{ fontSize: 10.5 }}>{e.t}</span>
              <span style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                <Dot tone={e.sev === 'error' ? 'red' : e.sev === 'warn' ? 'amber' : 'cyan'} />
                <span className="tm-mono" style={{ fontSize: 9.5, color: sevColor, textTransform: 'uppercase', letterSpacing: '0.1em' }}>{e.sev}</span>
              </span>
              <span className="tm-mono" style={{ fontSize: 10, color: e.block === '—' ? 'var(--tm-ink-faint)' : 'var(--tm-violet)' }}>
                {e.cat} · {e.block}
              </span>
              <span style={{ fontSize: 11.5, color: 'var(--tm-ink)', lineHeight: 1.4 }}>{e.msg}</span>
              {e.action && (
                <button className="tm-btn tm-btn-ghost" style={{ padding: '2px 8px', fontSize: 9.5 }}>
                  {e.action === 'trace' ? 'TRACE' : 'WORKER'}
                </button>
              )}
            </div>
          );
        })}
      </div>
    </Panel>
  );
}

// ─── Balance Check snapshot — last N checks, not streaming ─
function BalanceSnapshot() {
  const checks = [
    { t: '14:07:42', block: 'TERM-C', basis: 'GAAP', scen: 241, m: 62, result: 'warn', residual: '3.18', tol: '0.01' },
    { t: '14:05:18', block: 'VUL-A',  basis: 'STAT', scen: 808, m: 360, result: 'ok', residual: '0.00', tol: '0.01' },
    { t: '14:04:02', block: 'VUL-A',  basis: 'GAAP', scen: 808, m: 360, result: 'ok', residual: '0.00', tol: '0.01' },
    { t: '14:01:42', block: 'VUL-B',  basis: 'STAT', scen: 508, m: 360, result: 'ok', residual: '0.00', tol: '0.01' },
    { t: '13:44:18', block: 'TERM-C', basis: 'STAT', scen: 198, m: 102, result: 'warn', residual: '1.92', tol: '0.01' },
    { t: '13:22:08', block: 'IUL-B',  basis: 'GAAP', scen: 1024, m: 360, result: 'ok', residual: '0.00', tol: '0.01' },
    { t: '13:22:08', block: 'IUL-B',  basis: 'STAT', scen: 1024, m: 360, result: 'ok', residual: '0.00', tol: '0.01' },
  ];
  const okCount = checks.filter(c => c.result === 'ok').length;
  return (
    <Panel title="Balance Check · Last 7" code="BAL" pad={false}
      right={<><span className={okCount === checks.length ? 'tm-pos' : 'tm-amber'} style={{ fontFamily: 'var(--tm-mono)', fontSize: 11 }}>{okCount}/{checks.length} ok</span> <span className="tm-faint">· tol ±$0.01 residual</span></>}>
      <table className="tm-table">
        <thead>
          <tr>
            <th>Time</th>
            <th>Block</th>
            <th>Basis</th>
            <th className="tm-num">Scn</th>
            <th className="tm-num">m</th>
            <th className="tm-num">Residual $</th>
            <th>Result</th>
          </tr>
        </thead>
        <tbody>
          {checks.map((c, i) => (
            <tr key={i}>
              <td className="tm-mono tm-faint">{c.t}</td>
              <td className="tm-mono" style={{ color: 'var(--tm-cyan)' }}>{c.block}</td>
              <td><Tag tone={c.basis === 'GAAP' ? 'violet' : 'cyan'}>{c.basis}</Tag></td>
              <td className="tm-num tm-mono">{c.scen}</td>
              <td className="tm-num tm-mono tm-dim">{c.m}</td>
              <td className="tm-num tm-mono" style={{ color: c.result === 'ok' ? 'var(--tm-ink-dim)' : 'var(--tm-amber)' }}>{c.residual}</td>
              <td>
                {c.result === 'ok'
                  ? <span className="tm-pos tm-mono" style={{ fontSize: 10 }}>✓ balanced</span>
                  : <Tag tone="amber">above tol</Tag>}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </Panel>
  );
}

function WorkerAssignment() {
  const workers = DATA.workers.slice(0, 6);
  return (
    <Panel title="Assigned Workers" code="ASG" pad={false}
      right={<span className="tm-faint">1 coord · 5 shard · hybrid</span>}>
      <table className="tm-table">
        <thead>
          <tr>
            <th></th>
            <th>Worker</th>
            <th>Role</th>
            <th>Assigned</th>
            <th>Load</th>
            <th className="tm-num">Batches</th>
            <th>Throughput · 5m</th>
          </tr>
        </thead>
        <tbody>
          {workers.map((w, i) => {
            const assignments = ['—', 'VUL-A', 'VUL-B', 'TERM-C', 'VUL-A', 'TERM-C'];
            return (
              <tr key={w.id}>
                <td style={{ width: 16 }}><Dot tone={w.load > 0.85 ? 'red' : w.load > 0.5 ? 'amber' : 'lime'} /></td>
                <td className="tm-mono" style={{ color: 'var(--tm-cyan)' }}>{w.id}</td>
                <td><Tag tone={i === 0 ? 'violet' : 'slate'}>{i === 0 ? 'COORD' : 'SHARD'}</Tag></td>
                <td className="tm-mono" style={{ fontSize: 10.5, color: assignments[i] === '—' ? 'var(--tm-ink-faint)' : 'var(--tm-ink-2)' }}>{assignments[i]}</td>
                <td style={{ width: 90 }}>
                  <div style={{ display: 'flex', alignItems: 'center', gap: 4 }}>
                    <div className="tm-progress" style={{ width: 60 }}>
                      <div className="tm-progress-fill" style={{ width: `${w.load * 100}%`, background: w.load > 0.85 ? 'var(--tm-neg)' : w.load > 0.5 ? 'var(--tm-amber)' : 'var(--tm-lime)' }} />
                    </div>
                    <span className="tm-mono tm-dim" style={{ fontSize: 10 }}>{(w.load * 100).toFixed(0)}</span>
                  </div>
                </td>
                <td className="tm-num tm-mono">{[44, 38, 41, 40, 42, 39][i]}</td>
                <td><Sparkline data={DATA.ledgerSpark.slice(-16 - i).map(v => v + i * 2)} width={100} height={14} color="#a7e05e" dots /></td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </Panel>
  );
}

function JobDetailView() {
  const [cmdOpen, setCmdOpen] = React.useState(false);
  const job = DATA.jobs[0];

  const items = [
    { code: 'DASH',    label: 'Back to Terminal Dashboard', hint: 'F1' },
    { code: 'KILL',    label: 'Abort this job', hint: 'danger' },
    { code: 'PAUSE',   label: 'Pause after current block', hint: '' },
    { code: 'TRACE',   label: 'Trace balance residual · TERM-C', hint: 'deep' },
    { code: 'CMP',     label: 'Compare to previous STAT run', hint: '' },
    { code: 'EXPORT',  label: 'Export ledger slice · CSV', hint: '' },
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
          <span>DASH / JOBS / <span style={{ color: 'var(--tm-cyan)' }}>J-4821</span></span>
        </div>
        {['Overview', 'Blocks', 'Workers', 'Balance', 'Config', 'Lineage'].map((t, i) => (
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
          <Dot tone="lime" pulse /> live
          <span className="tm-faint">·</span>
          <button className="tm-cmd-hint" onClick={() => setCmdOpen(true)} style={{ background: 'transparent', border: '1px solid var(--tm-rule)', color: 'var(--tm-ink-dim)', padding: '1px 6px', borderRadius: 2, cursor: 'pointer', fontFamily: 'var(--tm-mono)', fontSize: 10 }}>⌘K</button>
        </div>
      </div>

      <JobDetailHeader job={job} />

      <div style={{
        flex: 1, minHeight: 0,
        display: 'grid',
        gridTemplateColumns: 'minmax(0, 1.4fr) minmax(0, 1fr)',
        gridTemplateRows: 'auto auto minmax(220px, 1fr) auto',
        gap: 1,
        background: 'var(--tm-rule)',
      }}>
        {/* Row 1: block progress full width */}
        <div style={{ gridColumn: '1 / 3', gridRow: '1 / 2' }}><BlockProgressPanel /></div>
        {/* Row 2: live machine (left) + notable events (right, spans 2 rows) */}
        <div style={{ gridColumn: '1 / 2', gridRow: '2 / 3' }}><LiveMachinePanel /></div>
        <div style={{ gridColumn: '2 / 3', gridRow: '2 / 4' }}><NotableEvents /></div>
        {/* Row 3: balance snapshot (left) */}
        <div style={{ gridColumn: '1 / 2', gridRow: '3 / 4' }}><BalanceSnapshot /></div>
        {/* Row 4: worker assignment full width */}
        <div style={{ gridColumn: '1 / 3', gridRow: '4 / 5' }}><WorkerAssignment /></div>
      </div>

      <Footer />
      <CmdK open={cmdOpen} onClose={() => setCmdOpen(false)} items={items} />
    </div>
  );
}

Object.assign(window, { JobDetailView });
