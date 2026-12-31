// Archive — historical jobs/runs vault. Dual-pane browser: left tree (period → type → item),
// center card grid of archived runs (museum feel — icons + whitespace), right inspector drawer.
// Focus: past computations searchable with re-run and diff affordances.

// ── Archive data ─────────────────────────────────────────────────────
const ARCHIVE_PERIODS = [
  { id: '2026Q1', label: '2026 · Q1', filed: '2026-04-21', form: '10-Q', confirmation: '#EDG-442181', runs: 142, size: '48.2 GB', status: 'filed' },
  { id: '2025Q4', label: '2025 · Q4', filed: '2026-02-14', form: '10-K', confirmation: '#EDG-438922', runs: 218, size: '74.6 GB', status: 'filed' },
  { id: '2025Q3', label: '2025 · Q3', filed: '2025-10-28', form: '10-Q', confirmation: '#EDG-431004', runs: 138, size: '46.1 GB', status: 'filed' },
  { id: '2025Q2', label: '2025 · Q2', filed: '2025-07-24', form: '10-Q', confirmation: '#EDG-424188', runs: 141, size: '47.3 GB', status: 'filed' },
  { id: '2025Q1', label: '2025 · Q1', filed: '2025-04-22', form: '10-Q', confirmation: '#EDG-417221', runs: 135, size: '44.8 GB', status: 'filed' },
  { id: '2024Q4', label: '2024 · Q4', filed: '2025-02-19', form: '10-K', confirmation: '#EDG-411983', runs: 204, size: '68.2 GB', status: 'filed · hold', hold: true },
  { id: '2024Q3', label: '2024 · Q3', filed: '2024-10-30', form: '10-Q', confirmation: '#EDG-405112', runs: 132, size: '42.9 GB', status: 'filed' },
];

// A representative set of archived runs within 2026Q1. Runs are multi-basis:
// each run produces the full set of required outputs (STAT, GAAP, ECON) in one pass.
const ARCHIVE_RUNS = [
  { id: 'J-4821', block: 'IUL-A',     recipe: 'ASM-2026-Q1-v3', started: '2026-04-22 13:21 UTC', duration: '00:56:18', scenarios: 1024, mode: 'GPU hybrid', signer: 'mjg · Chief Actuary', frozen: '2026-04-22 14:22', hash: '9c1e…7f01', tier: 'warm', retention: '7y', expires: '2033-04-22', warnings: 1, outputs: 18, bases: ['STAT','GAAP','ECON'] },
  { id: 'J-4820', block: 'IUL-B',     recipe: 'ASM-2026-Q1-v3', started: '2026-04-22 12:40 UTC', duration: '00:48:02', scenarios: 1024, mode: 'GPU hybrid', signer: 'mjg · Chief Actuary', frozen: '2026-04-22 13:34', hash: '8b4a…ee20', tier: 'warm', retention: '7y', expires: '2033-04-22', warnings: 0, outputs: 18, bases: ['STAT','GAAP','ECON'] },
  { id: 'J-4819', block: 'TERM-L15',  recipe: 'ASM-2026-Q1-v3', started: '2026-04-22 11:02 UTC', duration: '00:22:11', scenarios: 512,  mode: 'CPU',        signer: 'ehk · VP Valuation',  frozen: '2026-04-22 12:14', hash: '5f22…a10c', tier: 'warm', retention: '7y', expires: '2033-04-22', warnings: 0, outputs: 14, bases: ['STAT','GAAP'] },
  { id: 'J-4818', block: 'TERM-L20',  recipe: 'ASM-2026-Q1-v3', started: '2026-04-22 09:44 UTC', duration: '00:26:04', scenarios: 512,  mode: 'CPU',        signer: 'mjg · Chief Actuary', frozen: '2026-04-22 10:09', hash: '2c81…b044', tier: 'warm', retention: '7y', expires: '2033-04-22', warnings: 0, outputs: 14, bases: ['STAT','GAAP'] },
  { id: 'J-4817', block: 'ANN-DEF',   recipe: 'ASM-2026-Q1-v3', started: '2026-04-22 08:02 UTC', duration: '01:14:33', scenarios: 1024, mode: 'GPU hybrid', signer: 'mjg · Chief Actuary', frozen: '2026-04-22 09:19', hash: 'a0d1…1488', tier: 'warm', retention: '7y', expires: '2033-04-22', warnings: 2, outputs: 18, bases: ['STAT','GAAP','ECON'] },
  { id: 'J-4816', block: 'ANN-IMM',   recipe: 'ASM-2026-Q1-v3', started: '2026-04-21 17:18 UTC', duration: '01:02:14', scenarios: 2048, mode: 'GPU hybrid', signer: 'rfo · Sr. Actuary',    frozen: '2026-04-21 18:22', hash: 'e912…04cd', tier: 'warm', retention: '7y', expires: '2033-04-21', warnings: 0, outputs: 18, bases: ['STAT','GAAP','ECON'] },
  { id: 'J-4815', block: 'WL-PARTIC', recipe: 'ASM-2026-Q1-v3', started: '2026-04-21 14:10 UTC', duration: '00:38:51', scenarios: 1024, mode: 'GPU hybrid', signer: 'ehk · VP Valuation',  frozen: '2026-04-21 14:52', hash: '7721…de08', tier: 'warm', retention: '7y', expires: '2033-04-21', warnings: 0, outputs: 18, bases: ['STAT','GAAP','ECON'] },
  { id: 'J-4814', block: 'UL-FLEX',   recipe: 'ASM-2026-Q1-v3', started: '2026-04-21 11:30 UTC', duration: '01:20:09', scenarios: 1024, mode: 'GPU hybrid', signer: 'mjg · Chief Actuary', frozen: '2026-04-21 12:54', hash: '3349…91f2', tier: 'cold', retention: '7y', expires: '2033-04-21', warnings: 1, outputs: 18, bases: ['STAT','GAAP','ECON'] },
];

const TYPE_COUNTS = {
  '2026Q1': { report: 3, output: 42, recipe: 4, extract: 8, job: 142 },
  '2025Q4': { report: 5, output: 64, recipe: 6, extract: 12, job: 218 },
};

// ── Helpers ──────────────────────────────────────────────────────────
const basisTone = (b) => b === 'STAT' ? 'cyan' : b === 'GAAP' ? 'violet' : 'orange';
const deltaColor = (d) => d.startsWith('+') ? 'var(--tm-pos)' : d.startsWith('−') || d.startsWith('-') ? 'var(--tm-neg)' : 'var(--tm-ink-dim)';

// ── Left tree ────────────────────────────────────────────────────────
function ArchiveTree({ periods, expandedPeriod, onExpand, selectedPeriod, onSelectPeriod }) {
  return (
    <div style={{ borderRight: '1px solid var(--tm-rule-2)', background: 'var(--tm-bg-2)', display: 'flex', flexDirection: 'column', minWidth: 280 }}>
      <div style={{ padding: '12px 14px', borderBottom: '1px solid var(--tm-rule-2)' }}>
        <div style={{ fontSize: 9.5, letterSpacing: '0.14em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', marginBottom: 6 }}>Archive Index</div>
        <div style={{ display: 'flex', alignItems: 'center', gap: 6, border: '1px solid var(--tm-rule-2)', padding: '4px 8px', background: '#0a0b0d' }}>
          <span className="tm-mono tm-faint" style={{ fontSize: 11 }}>⌕</span>
          <input placeholder="find period, job, block…" style={{
            flex: 1, background: 'transparent', border: 'none', outline: 'none',
            color: 'var(--tm-ink)', fontFamily: 'var(--tm-mono)', fontSize: 11,
          }} />
          <span className="tm-mono tm-faint" style={{ fontSize: 9.5 }}>⌘/</span>
        </div>
      </div>

      <div style={{ flex: 1, overflow: 'auto', padding: '8px 0' }}>
        {periods.map(p => {
          const open = expandedPeriod === p.id;
          const sel = selectedPeriod === p.id;
          const counts = TYPE_COUNTS[p.id] || { report: 0, output: 0, recipe: 0, extract: 0, job: p.runs };
          return (
            <div key={p.id}>
              <div
                onClick={() => { onExpand(open ? null : p.id); onSelectPeriod(p.id); }}
                style={{
                  display: 'flex', alignItems: 'center', gap: 8,
                  padding: '8px 14px', cursor: 'pointer',
                  borderLeft: sel ? '2px solid var(--tm-cyan)' : '2px solid transparent',
                  background: sel ? 'rgba(76,201,240,0.06)' : 'transparent',
                }}
              >
                <span className="tm-mono" style={{ fontSize: 10, color: 'var(--tm-ink-dim)', width: 10 }}>
                  {open ? '▾' : '▸'}
                </span>
                <span style={{ color: p.hold ? 'var(--tm-amber)' : 'var(--tm-cyan)', fontFamily: 'var(--tm-mono)', fontSize: 12 }}>
                  {p.hold ? '⚑' : '▣'}
                </span>
                <div style={{ flex: 1 }}>
                  <div style={{ display: 'flex', alignItems: 'baseline', gap: 6 }}>
                    <span className="tm-mono" style={{ fontSize: 12, color: sel ? '#fff' : 'var(--tm-ink)' }}>{p.label}</span>
                    <span className="tm-mono tm-faint" style={{ fontSize: 9.5 }}>{p.form}</span>
                  </div>
                  <div className="tm-mono" style={{ fontSize: 9.5, color: 'var(--tm-ink-faint)', marginTop: 2 }}>
                    {p.runs} runs · {p.size}
                  </div>
                </div>
                {p.hold && <span className="tm-mono" style={{ fontSize: 9, color: 'var(--tm-amber)', letterSpacing: '0.1em' }}>HOLD</span>}
              </div>

              {open && (
                <div style={{ padding: '2px 0 8px 44px', background: 'rgba(0,0,0,0.2)' }}>
                  {[
                    ['report',  'Reports',  'var(--tm-orange)', counts.report,  '◼'],
                    ['output',  'Outputs',  'var(--tm-magenta)', counts.output,  '●'],
                    ['recipe',  'Recipes',  'var(--tm-violet)', counts.recipe,  '❖'],
                    ['extract', 'Extracts', 'var(--tm-cyan)',   counts.extract, '▢'],
                    ['job',     'Jobs',     'var(--tm-amber)',  counts.job,     '▶'],
                  ].map(([k, label, col, n, glyph]) => (
                    <div key={k} style={{
                      display: 'flex', alignItems: 'center', gap: 8,
                      padding: '4px 14px 4px 4px', fontSize: 11,
                      color: 'var(--tm-ink-dim)', cursor: 'pointer',
                    }}>
                      <span style={{ color: col, fontFamily: 'var(--tm-mono)', fontSize: 11, width: 12 }}>{glyph}</span>
                      <span className="tm-mono" style={{ fontSize: 11, color: k === 'job' ? 'var(--tm-ink)' : 'var(--tm-ink-dim)' }}>{label}</span>
                      <span style={{ marginLeft: 'auto' }} className="tm-mono tm-faint">{n}</span>
                    </div>
                  ))}
                </div>
              )}
            </div>
          );
        })}
      </div>

      <div style={{ padding: '8px 14px', borderTop: '1px solid var(--tm-rule-2)', fontFamily: 'var(--tm-mono)', fontSize: 9.5, color: 'var(--tm-ink-faint)', lineHeight: 1.6 }}>
        <div>total · 7 periods · 372.1 GB</div>
        <div>hot 12% · warm 63% · cold 25%</div>
        <div style={{ color: 'var(--tm-amber)' }}>1 period under legal hold</div>
      </div>
    </div>
  );
}

// ── Run card (museum feel) ───────────────────────────────────────────
function RunCard({ run, selected, onClick }) {
  const tone = basisTone(run.basis);
  return (
    <div
      onClick={onClick}
      style={{
        border: `1px solid ${selected ? 'var(--tm-cyan)' : 'var(--tm-rule-2)'}`,
        background: selected ? 'rgba(76,201,240,0.04)' : 'var(--tm-panel)',
        padding: 0, cursor: 'pointer', display: 'flex', flexDirection: 'column',
        transition: 'border-color 120ms, background 120ms',
      }}
    >
      {/* Header strip */}
      <div style={{ display: 'flex', alignItems: 'center', gap: 8, padding: '10px 14px', borderBottom: '1px solid var(--tm-rule)' }}>
        <span style={{ color: `var(--tm-${tone})`, fontFamily: 'var(--tm-mono)', fontSize: 14 }}>▶</span>
        <span className="tm-mono" style={{ fontSize: 12, color: 'var(--tm-cyan)', letterSpacing: '0.04em' }}>{run.id}</span>
        <Tag tone={tone}>{run.basis}</Tag>
        <span style={{ marginLeft: 'auto', fontFamily: 'var(--tm-mono)', fontSize: 9.5, color: 'var(--tm-ink-faint)', letterSpacing: '0.1em' }}>
          {run.tier.toUpperCase()}
        </span>
        {run.warnings > 0 && (
          <span className="tm-mono" style={{ fontSize: 9.5, color: 'var(--tm-amber)' }}>⚠ {run.warnings}</span>
        )}
      </div>

      {/* Body — run identity */}
      <div style={{ padding: '14px 14px 10px' }}>
        <div style={{ display: 'flex', alignItems: 'baseline', gap: 10, marginBottom: 4 }}>
          <div style={{ fontFamily: 'var(--tm-sans)', fontSize: 15, color: '#fff', fontWeight: 600, letterSpacing: '0.01em' }}>
            {run.block}
          </div>
        </div>
        <div style={{ fontFamily: 'var(--tm-mono)', fontSize: 10, color: 'var(--tm-ink-faint)', letterSpacing: '0.08em', textTransform: 'uppercase' }}>
          {run.scenarios.toLocaleString()} scenarios · {run.mode}
        </div>
      </div>

      {/* Meta grid */}
      <div style={{
        display: 'grid', gridTemplateColumns: 'auto 1fr auto 1fr',
        gap: '3px 12px', padding: '0 14px 14px', fontFamily: 'var(--tm-mono)', fontSize: 10.5,
      }}>
        <span style={{ color: 'var(--tm-ink-faint)' }}>recipe</span>
        <span style={{ color: 'var(--tm-violet)' }}>{run.recipe}</span>
        <span style={{ color: 'var(--tm-ink-faint)' }}>duration</span>
        <span style={{ color: 'var(--tm-ink)' }}>{run.duration}</span>

        <span style={{ color: 'var(--tm-ink-faint)' }}>started</span>
        <span style={{ color: 'var(--tm-ink)' }}>{run.started.slice(5, 16)}</span>
        <span style={{ color: 'var(--tm-ink-faint)' }}>signer</span>
        <span style={{ color: 'var(--tm-ink)' }}>{run.signer.split(' · ')[0]}</span>

        <span style={{ color: 'var(--tm-ink-faint)' }}>outputs</span>
        <span style={{ color: 'var(--tm-ink)' }}>12 measures</span>
        <span style={{ color: 'var(--tm-ink-faint)' }}>retention</span>
        <span style={{ color: 'var(--tm-ink)' }}>{run.retention}</span>
      </div>

      {/* Footer strip — hash + frozen */}
      <div style={{
        borderTop: '1px solid var(--tm-rule)', padding: '7px 14px',
        display: 'flex', alignItems: 'center', gap: 10,
        fontFamily: 'var(--tm-mono)', fontSize: 9.5, color: 'var(--tm-ink-faint)',
        background: 'rgba(255,255,255,0.015)',
      }}>
        <span>◉</span>
        <span style={{ color: 'var(--tm-ink-dim)' }}>{run.hash}</span>
        <span style={{ marginLeft: 'auto' }}>frozen {run.frozen.slice(5)}</span>
      </div>
    </div>
  );
}

// ── Inspector drawer ─────────────────────────────────────────────────
function InspectorDrawer({ run, onClose }) {
  if (!run) return null;
  const tone = basisTone(run.basis);
  return (
    <div style={{
      width: 380, minWidth: 380,
      borderLeft: '1px solid var(--tm-rule-2)', background: 'var(--tm-bg-2)',
      display: 'flex', flexDirection: 'column',
    }}>
      {/* Header */}
      <div style={{ padding: '12px 16px', borderBottom: '1px solid var(--tm-rule-2)', display: 'flex', alignItems: 'center', gap: 8 }}>
        <span className="tm-code">INS</span>
        <span style={{ fontSize: 12, color: '#fff', letterSpacing: '0.08em', textTransform: 'uppercase', fontWeight: 600 }}>Inspector</span>
        <span style={{ marginLeft: 'auto', fontFamily: 'var(--tm-mono)', fontSize: 10, color: 'var(--tm-ink-faint)' }}>esc</span>
        <button onClick={onClose} style={{ background: 'transparent', border: 'none', color: 'var(--tm-ink-dim)', cursor: 'pointer', fontSize: 14, lineHeight: 1 }}>×</button>
      </div>

      <div style={{ flex: 1, overflow: 'auto' }}>
        {/* Identity */}
        <div style={{ padding: '14px 16px', borderBottom: '1px solid var(--tm-rule)' }}>
          <div style={{ display: 'flex', alignItems: 'center', gap: 8, marginBottom: 8 }}>
            <span style={{ color: `var(--tm-${tone})`, fontFamily: 'var(--tm-mono)', fontSize: 14 }}>▶</span>
            <span className="tm-mono" style={{ fontSize: 14, color: '#fff', letterSpacing: '0.04em' }}>{run.id}</span>
            <Tag tone={tone}>{run.basis}</Tag>
            <span style={{ marginLeft: 'auto' }}>
              <Tag tone="pos">FROZEN</Tag>
            </span>
          </div>
          <div style={{ fontSize: 11, color: 'var(--tm-ink-dim)', fontFamily: 'var(--tm-mono)' }}>
            Q2 STAT Val · IUL-A · 2026-Q1
          </div>
        </div>

        {/* Run summary */}
        <div style={{ padding: '16px 16px', borderBottom: '1px solid var(--tm-rule)', background: 'rgba(255,255,255,0.015)' }}>
          <div style={{ fontSize: 9.5, letterSpacing: '0.14em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', marginBottom: 6 }}>Run Summary · as-of 2026-03-31</div>
          <div style={{ fontFamily: 'var(--tm-sans)', fontSize: 16, color: '#fff', fontWeight: 600, marginBottom: 6 }}>
            {run.block}
          </div>
          <div style={{ display: 'grid', gridTemplateColumns: 'auto 1fr auto 1fr', gap: '2px 12px', fontFamily: 'var(--tm-mono)', fontSize: 10.5 }}>
            <span style={{ color: 'var(--tm-ink-faint)' }}>outputs</span>
            <span style={{ color: 'var(--tm-ink)' }}>12 measures</span>
            <span style={{ color: 'var(--tm-ink-faint)' }}>scenarios</span>
            <span style={{ color: 'var(--tm-ink)' }}>{run.scenarios.toLocaleString()}</span>
            <span style={{ color: 'var(--tm-ink-faint)' }}>mode</span>
            <span style={{ color: 'var(--tm-ink)' }}>{run.mode}</span>
            <span style={{ color: 'var(--tm-ink-faint)' }}>duration</span>
            <span style={{ color: 'var(--tm-ink)' }}>{run.duration}</span>
          </div>
        </div>

        {/* Attestation */}
        <InspectorSection title="Attestation · Signer">
          <Row k="signer" v={run.signer} vStyle={{ color: 'var(--tm-violet)' }} />
          <Row k="frozen" v={run.frozen} />
          <Row k="hash" v={run.hash} vStyle={{ color: 'var(--tm-cyan)' }} />
          <Row k="manifest" v="m-4a21…f002" vStyle={{ color: 'var(--tm-cyan)' }} />
          <Row k="attestation" v="ASOP 41 · compliant" vStyle={{ color: 'var(--tm-pos)' }} />
          <Row k="exceptions" v="none" vStyle={{ color: 'var(--tm-pos)' }} />
        </InspectorSection>

        {/* Provenance */}
        <InspectorSection title="Provenance">
          <Row k="block" v={run.block} vStyle={{ color: 'var(--tm-lime)' }} />
          <Row k="recipe" v={run.recipe} vStyle={{ color: 'var(--tm-violet)' }} />
          <Row k="extract" v="EX-2026Q1-041" />
          <Row k="started" v={run.started} />
          <Row k="warnings" v={run.warnings === 0 ? 'none' : `${run.warnings} · see log`}
               vStyle={{ color: run.warnings > 0 ? 'var(--tm-amber)' : 'var(--tm-ink)' }} />
        </InspectorSection>

        {/* Retention */}
        <InspectorSection title="Retention · Storage">
          <Row k="tier" v={run.tier} vStyle={{ color: 'var(--tm-amber)', textTransform: 'uppercase' }} />
          <Row k="retention" v={`${run.retention} · SOX §404`} />
          <Row k="expires" v={run.expires} />
          <Row k="legal hold" v="none" vStyle={{ color: 'var(--tm-ink-dim)' }} />
          <Row k="last read" v="2026-04-22 16:41 · peer: ehk" vStyle={{ color: 'var(--tm-ink-dim)' }} />
        </InspectorSection>

        {/* Filing ref */}
        <InspectorSection title="Filing Reference">
          <Row k="form" v="10-Q · Q1 2026" />
          <Row k="schedule" v="II · IV" />
          <Row k="SEC conf." v="#EDG-442181" vStyle={{ color: 'var(--tm-cyan)' }} />
          <Row k="filed" v="2026-04-21 17:02 UTC" />
        </InspectorSection>
      </div>

      {/* Action bar */}
      <div style={{ padding: '10px 14px', borderTop: '1px solid var(--tm-rule-2)', background: 'var(--tm-panel)' }}>
        <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 6, marginBottom: 6 }}>
          <button className="tm-btn">THAW · RE-RUN</button>
          <button className="tm-btn tm-btn-ghost">DIFF vs CURRENT</button>
        </div>
        <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 6 }}>
          <button className="tm-btn tm-btn-ghost">VERIFY HASH</button>
          <button className="tm-btn tm-btn-ghost">EXPORT · PDF</button>
        </div>
        <div style={{ marginTop: 8, display: 'flex', gap: 6, justifyContent: 'flex-end' }}>
          <button style={{ background: 'transparent', border: 'none', color: 'var(--tm-ink-dim)', fontFamily: 'var(--tm-mono)', fontSize: 9.5, cursor: 'pointer', letterSpacing: '0.1em', textTransform: 'uppercase' }}>open in trace ↗</button>
          <button style={{ background: 'transparent', border: 'none', color: 'var(--tm-amber)', fontFamily: 'var(--tm-mono)', fontSize: 9.5, cursor: 'pointer', letterSpacing: '0.1em', textTransform: 'uppercase' }}>legal hold…</button>
        </div>
      </div>
    </div>
  );
}

function InspectorSection({ title, children }) {
  return (
    <div style={{ borderBottom: '1px solid var(--tm-rule)' }}>
      <div style={{ padding: '10px 16px 6px', fontSize: 9.5, letterSpacing: '0.14em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)' }}>
        {title}
      </div>
      <div style={{ padding: '0 16px 10px', display: 'grid', gridTemplateColumns: 'auto 1fr', gap: '3px 14px', fontFamily: 'var(--tm-mono)', fontSize: 10.5 }}>
        {children}
      </div>
    </div>
  );
}
function Row({ k, v, vStyle }) {
  return (
    <React.Fragment>
      <span style={{ color: 'var(--tm-ink-faint)' }}>{k}</span>
      <span style={{ color: 'var(--tm-ink)', ...(vStyle || {}) }}>{v}</span>
    </React.Fragment>
  );
}

// ── Main view ────────────────────────────────────────────────────────
function ArchiveView() {
  const [expandedPeriod, setExpandedPeriod] = React.useState('2026Q1');
  const [selectedPeriod, setSelectedPeriod] = React.useState('2026Q1');
  const [selectedRun, setSelectedRun] = React.useState('J-4821');
  const [cmdOpen, setCmdOpen] = React.useState(false);
  const [typeFilter, setTypeFilter] = React.useState('job');
  const [basisFilter, setBasisFilter] = React.useState('all');
  const [sort, setSort] = React.useState('recent');

  React.useEffect(() => {
    const fn = (e) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') { e.preventDefault(); setCmdOpen(true); }
      if (e.key === 'Escape') { setCmdOpen(false); setSelectedRun(null); }
    };
    window.addEventListener('keydown', fn);
    return () => window.removeEventListener('keydown', fn);
  }, []);

  const period = ARCHIVE_PERIODS.find(p => p.id === selectedPeriod);
  const visibleRuns = ARCHIVE_RUNS.filter(r => basisFilter === 'all' || r.basis === basisFilter);
  const selected = visibleRuns.find(r => r.id === selectedRun);

  const items = [
    { code: 'DASH', label: 'Back to Dashboard', hint: 'F1' },
    { code: 'RUN', label: 'Thaw + re-run selected job', hint: '' },
    { code: 'DIFF', label: 'Diff selected job vs current period', hint: '' },
    { code: 'VER', label: 'Verify hash chain for period', hint: '' },
    { code: 'EXP', label: 'Export archive manifest (CSV)', hint: '' },
  ];

  return (
    <div className="tm-artboard">
      <Ticker />
      {/* Breadcrumb + tabs */}
      <div style={{ display: 'flex', alignItems: 'stretch', height: 30, borderBottom: '1px solid var(--tm-rule-2)', background: 'var(--tm-bg-2)', fontFamily: 'var(--tm-mono)', fontSize: 11 }}>
        <div style={{ padding: '0 14px', display: 'flex', alignItems: 'center', borderRight: '1px solid var(--tm-rule)', color: 'var(--tm-ink-faint)', letterSpacing: '0.1em', textTransform: 'uppercase', fontSize: 10 }}>
          <span>DASH / <span style={{ color: 'var(--tm-cyan)' }}>ARCHIVE</span></span>
        </div>
        {['Catalog', 'Extracts', 'Recipes', 'Lineage', 'Trace', 'Archive'].map((t, i) => (
          <div key={t} style={{
            padding: '0 14px', display: 'flex', alignItems: 'center',
            borderRight: '1px solid var(--tm-rule)',
            color: i === 5 ? 'var(--tm-cyan)' : 'var(--tm-ink-dim)',
            borderBottom: i === 5 ? '2px solid var(--tm-cyan)' : 'none',
            background: i === 5 ? 'rgba(76,201,240,0.05)' : 'transparent',
            textTransform: 'uppercase', letterSpacing: '0.08em', fontSize: 10, cursor: 'pointer',
          }}>{t}</div>
        ))}
        <div style={{ marginLeft: 'auto', display: 'flex', alignItems: 'center', gap: 10, padding: '0 14px', color: 'var(--tm-ink-dim)' }}>
          <span className="tm-mono tm-faint" style={{ fontSize: 10 }}>read-only · signed</span>
          <button onClick={() => setCmdOpen(true)} style={{ background: 'transparent', border: '1px solid var(--tm-rule)', color: 'var(--tm-ink-dim)', padding: '1px 6px', borderRadius: 2, cursor: 'pointer', fontFamily: 'var(--tm-mono)', fontSize: 10 }}>⌘K</button>
        </div>
      </div>

      {/* Period banner */}
      <div style={{ padding: '14px 20px', borderBottom: '1px solid var(--tm-rule-2)', background: 'var(--tm-bg-2)' }}>
        <div style={{ display: 'flex', alignItems: 'center', gap: 14, flexWrap: 'wrap' }}>
          <span style={{ fontSize: 9.5, letterSpacing: '0.18em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontFamily: 'var(--tm-mono)' }}>Filing Period</span>
          <span style={{ color: 'var(--tm-cyan)', fontFamily: 'var(--tm-mono)', fontSize: 20, letterSpacing: '0.04em' }}>{period.label}</span>
          <Tag tone="orange">{period.form}</Tag>
          <span className="tm-mono tm-faint" style={{ fontSize: 11 }}>filed {period.filed} · {period.confirmation}</span>
          <span style={{ marginLeft: 'auto', display: 'flex', gap: 6 }}>
            <button className="tm-btn tm-btn-ghost">VERIFY PERIOD</button>
            <button className="tm-btn tm-btn-ghost">DOWNLOAD MANIFEST</button>
          </span>
        </div>
        {/* Summary strip */}
        <div style={{ display: 'grid', gridTemplateColumns: 'repeat(6, 1fr)', gap: 1, background: 'var(--tm-rule)', marginTop: 12, border: '1px solid var(--tm-rule)' }}>
          {[
            ['Runs',       period.runs,      '',      'ink-2'],
            ['Reports',    3,                '',      'orange'],
            ['Outputs',    42,               '',      'magenta'],
            ['Recipes',    4,                '',      'violet'],
            ['Extracts',   8,                '',      'cyan'],
            ['Size',       period.size,       '',      'lime'],
          ].map(([l, v, u, c], i) => (
            <div key={i} style={{ padding: '8px 14px', background: 'var(--tm-panel)' }}>
              <div style={{ fontSize: 9, letterSpacing: '0.14em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontWeight: 600, marginBottom: 4 }}>{l}</div>
              <div style={{ fontFamily: 'var(--tm-mono)', fontSize: 17, color: `var(--tm-${c})`, lineHeight: 1.1 }}>
                {v}{u && <span style={{ fontSize: 11, color: 'var(--tm-ink-dim)' }}>{u}</span>}
              </div>
            </div>
          ))}
        </div>
      </div>

      {/* Main dual-pane */}
      <div style={{ flex: 1, minHeight: 0, display: 'flex' }}>
        <ArchiveTree
          periods={ARCHIVE_PERIODS}
          expandedPeriod={expandedPeriod}
          onExpand={setExpandedPeriod}
          selectedPeriod={selectedPeriod}
          onSelectPeriod={setSelectedPeriod}
        />

        {/* Center pane */}
        <div style={{ flex: 1, minWidth: 0, display: 'flex', flexDirection: 'column', background: 'var(--tm-bg)' }}>
          {/* Filter bar */}
          <div style={{ padding: '10px 18px', borderBottom: '1px solid var(--tm-rule-2)', background: 'var(--tm-bg-2)', display: 'flex', alignItems: 'center', gap: 14, flexWrap: 'wrap' }}>
            <span style={{ fontSize: 9.5, letterSpacing: '0.14em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontFamily: 'var(--tm-mono)' }}>Type</span>
            {['all', 'report', 'output', 'recipe', 'extract', 'job'].map(t => (
              <button key={t} onClick={() => setTypeFilter(t)}
                style={{
                  background: typeFilter === t ? 'rgba(76,201,240,0.1)' : 'transparent',
                  color: typeFilter === t ? 'var(--tm-cyan)' : 'var(--tm-ink-dim)',
                  border: '1px solid ' + (typeFilter === t ? 'var(--tm-cyan)' : 'var(--tm-rule-2)'),
                  padding: '3px 10px', fontFamily: 'var(--tm-mono)', fontSize: 10, letterSpacing: '0.1em',
                  textTransform: 'uppercase', cursor: 'pointer',
                }}>{t}</button>
            ))}
            <span style={{ height: 16, width: 1, background: 'var(--tm-rule-2)', margin: '0 4px' }} />
            <span style={{ fontSize: 9.5, letterSpacing: '0.14em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontFamily: 'var(--tm-mono)' }}>Basis</span>
            {['all', 'STAT', 'GAAP', 'ECON'].map(b => (
              <button key={b} onClick={() => setBasisFilter(b)}
                style={{
                  background: basisFilter === b ? 'rgba(184,146,255,0.1)' : 'transparent',
                  color: basisFilter === b ? 'var(--tm-violet)' : 'var(--tm-ink-dim)',
                  border: '1px solid ' + (basisFilter === b ? 'var(--tm-violet)' : 'var(--tm-rule-2)'),
                  padding: '3px 10px', fontFamily: 'var(--tm-mono)', fontSize: 10, letterSpacing: '0.1em',
                  textTransform: 'uppercase', cursor: 'pointer',
                }}>{b}</button>
            ))}
            <span style={{ marginLeft: 'auto', display: 'flex', alignItems: 'center', gap: 10 }}>
              <span className="tm-mono tm-faint" style={{ fontSize: 10 }}>showing {visibleRuns.length} of {ARCHIVE_RUNS.length}</span>
              <span style={{ height: 16, width: 1, background: 'var(--tm-rule-2)' }} />
              <span style={{ fontSize: 9.5, letterSpacing: '0.14em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontFamily: 'var(--tm-mono)' }}>Sort</span>
              {[['recent', 'recent'], ['duration', 'duration ↓'], ['scenarios', 'scenarios ↓']].map(([v, l]) => (
                <button key={v} onClick={() => setSort(v)}
                  style={{
                    background: sort === v ? 'rgba(255,159,71,0.1)' : 'transparent',
                    color: sort === v ? 'var(--tm-orange)' : 'var(--tm-ink-dim)',
                    border: 'none', padding: '3px 6px', fontFamily: 'var(--tm-mono)', fontSize: 10,
                    letterSpacing: '0.06em', cursor: 'pointer', textTransform: 'uppercase',
                  }}>{l}</button>
              ))}
            </span>
          </div>

          {/* Card grid */}
          <div style={{ flex: 1, overflow: 'auto', padding: '18px 18px 24px' }}>
            <div style={{ fontSize: 9.5, letterSpacing: '0.14em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontFamily: 'var(--tm-mono)', marginBottom: 12 }}>
              Archived Jobs · {period.label} · {visibleRuns.length} shown
            </div>
            <div style={{
              display: 'grid', gridTemplateColumns: 'repeat(2, minmax(0, 1fr))',
              gap: 14,
            }}>
              {visibleRuns.map(r => (
                <RunCard key={r.id} run={r}
                  selected={selectedRun === r.id}
                  onClick={() => setSelectedRun(r.id)} />
              ))}
            </div>

            {/* Earlier periods teaser */}
            <div style={{ marginTop: 28, paddingTop: 16, borderTop: '1px dashed var(--tm-rule-2)' }}>
              <div style={{ fontSize: 9.5, letterSpacing: '0.14em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontFamily: 'var(--tm-mono)', marginBottom: 8 }}>
                Earlier periods · cold tier
              </div>
              <div style={{ display: 'flex', gap: 10, flexWrap: 'wrap' }}>
                {ARCHIVE_PERIODS.slice(1).map(p => (
                  <div key={p.id} onClick={() => setSelectedPeriod(p.id)}
                       style={{
                         border: '1px solid var(--tm-rule-2)',
                         background: p.hold ? 'rgba(249,200,70,0.04)' : 'var(--tm-panel)',
                         padding: '8px 12px', cursor: 'pointer', minWidth: 130,
                       }}>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 6, marginBottom: 3 }}>
                      <span style={{ color: p.hold ? 'var(--tm-amber)' : 'var(--tm-cyan)', fontFamily: 'var(--tm-mono)', fontSize: 11 }}>
                        {p.hold ? '⚑' : '▣'}
                      </span>
                      <span className="tm-mono" style={{ fontSize: 12, color: 'var(--tm-ink)' }}>{p.label}</span>
                    </div>
                    <div className="tm-mono" style={{ fontSize: 9.5, color: 'var(--tm-ink-faint)' }}>
                      {p.runs} runs · {p.size}
                    </div>
                  </div>
                ))}
              </div>
            </div>
          </div>
        </div>

        <InspectorDrawer run={selected} onClose={() => setSelectedRun(null)} />
      </div>

      <Footer />
      <CmdK open={cmdOpen} onClose={() => setCmdOpen(false)} items={items} />
    </div>
  );
}

Object.assign(window, { ArchiveView });
