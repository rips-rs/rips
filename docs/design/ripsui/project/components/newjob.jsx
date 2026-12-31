// New Job — compose a batch. Single-page dense terminal form: select multiple blocks at once,
// configure shared recipe/outputs/scenarios/compute/schedule/notifications, submit as a batch.
// No live preview (per user). Saved templates + recent jobs as quick-start chips.

// ── Data ─────────────────────────────────────────────────────────────
const NJ_TEMPLATES = [
  { id: 't-qclose',   label: 'Quarter close · all blocks',     scope: 'all 7 blocks · STAT+GAAP+ECON · 1024 sc',  owner: 'mjg', runs: 'every quarter' },
  { id: 't-qclose-s', label: 'Quarter close · STAT only',      scope: 'all 7 blocks · STAT · 1024 sc',            owner: 'mjg', runs: 'monthly' },
  { id: 't-sens',     label: 'Rate sensitivity',               scope: '3 blocks · STAT · ±100bps · det',          owner: 'ehk', runs: 'ad hoc' },
  { id: 't-whatif',   label: 'What-if lapse shock',            scope: '1 block · GAAP · +200bps lapse',           owner: 'rfo', runs: 'ad hoc' },
  { id: 't-capital',  label: 'Capital projection · 5yr',       scope: 'all blocks · ECON · 2048 sc · 60m',        owner: 'mjg', runs: 'annual' },
];

const NJ_RECENT = [
  { id: 'J-4821', label: 'IUL-A · Q1 STAT val',   when: '2h ago', bases: ['STAT','GAAP','ECON'] },
  { id: 'J-4820', label: 'IUL-B · Q1 STAT val',   when: '3h ago', bases: ['STAT','GAAP','ECON'] },
  { id: 'J-4817', label: 'ANN-DEF · Q1 val',      when: '6h ago', bases: ['STAT','GAAP','ECON'] },
  { id: 'J-4816', label: 'ANN-IMM · Q1 val',      when: '1d ago', bases: ['STAT','GAAP','ECON'] },
];

const NJ_BLOCKS = [
  { id: 'IUL-A',     name: 'IUL Accumulator · A', policies: 88042,  face: '$24.2B',  health: 'green' },
  { id: 'IUL-B',     name: 'IUL Protector · B',   policies: 61204,  face: '$18.4B',  health: 'green' },
  { id: 'TERM-L15',  name: 'Term · 15yr Level',   policies: 142018, face: '$41.8B',  health: 'green' },
  { id: 'TERM-L20',  name: 'Term · 20yr Level',   policies: 118322, face: '$36.1B',  health: 'green' },
  { id: 'ANN-DEF',   name: 'Annuity · Deferred',  policies: 54110,  face: '$12.9B',  health: 'amber' },
  { id: 'ANN-IMM',   name: 'Annuity · Immediate', policies: 22804,  face: '$ 4.8B',  health: 'green' },
  { id: 'WL-PARTIC', name: 'Whole Life · Par',    policies: 38912,  face: '$ 9.1B',  health: 'green' },
  { id: 'UL-FLEX',   name: 'UL · Flex Prem',      policies: 27401,  face: '$ 7.2B',  health: 'green' },
];

const NJ_RECIPES = [
  { id: 'ASM-2026-Q1-v3', label: 'Standard assumptions · 2026-Q1 v3', published: '2026-02-15', by: 'mjg' },
  { id: 'ASM-2026-Q1-v2', label: 'Standard assumptions · 2026-Q1 v2', published: '2026-01-22', by: 'mjg' },
  { id: 'ECN-2026-Q1-v1', label: 'Economic capital · 2026-Q1 v1',    published: '2026-02-01', by: 'rfo' },
  { id: 'STR-2026-RATE+',  label: 'Stress · rates +100bps',           published: '2026-02-10', by: 'ehk' },
];

const NJ_MEASURES_BY_BASIS = {
  STAT: ['CARVM reserve', 'PBR NPR', 'PBR DR', 'PBR SR', 'C3 Phase 1', 'C3 Phase 2', 'Cash surrender value'],
  GAAP: ['DAC', 'URL', 'LFPB (LDTI)', 'Market risk benefit', 'Gross profits', 'Loss recognition'],
  ECON: ['Best-estimate liability', 'Risk margin', 'Required capital', 'EVE sensitivity', 'Duration', 'Convexity'],
};

// ── Helpers ──────────────────────────────────────────────────────────
const njLabel = (k) => (
  <div style={{ fontSize: 9.5, letterSpacing: '0.14em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontFamily: 'var(--tm-mono)', fontWeight: 600, marginBottom: 6 }}>
    {k}
  </div>
);

function NJInput({ value, onChange, placeholder, width, type = 'text', suffix }) {
  return (
    <div style={{ display: 'inline-flex', alignItems: 'center', border: '1px solid var(--tm-rule-2)', background: '#0a0b0d', padding: '4px 8px', width }}>
      <input type={type} value={value ?? ''} onChange={e => onChange?.(e.target.value)} placeholder={placeholder}
        style={{ flex: 1, background: 'transparent', border: 'none', outline: 'none', color: 'var(--tm-ink)', fontFamily: 'var(--tm-mono)', fontSize: 11.5, minWidth: 40 }} />
      {suffix && <span className="tm-mono tm-faint" style={{ fontSize: 10, marginLeft: 6 }}>{suffix}</span>}
    </div>
  );
}

function NJChip({ active, onClick, tone = 'cyan', children, glyph }) {
  return (
    <button onClick={onClick}
      style={{
        background: active ? `rgba(76,201,240,0.1)` : 'transparent',
        borderColor: active ? `var(--tm-${tone})` : 'var(--tm-rule-2)',
        border: '1px solid',
        color: active ? `var(--tm-${tone})` : 'var(--tm-ink-dim)',
        padding: '3px 10px', fontFamily: 'var(--tm-mono)', fontSize: 10.5,
        letterSpacing: '0.08em', textTransform: 'uppercase', cursor: 'pointer',
        display: 'inline-flex', alignItems: 'center', gap: 6,
      }}>
      {glyph && <span style={{ fontSize: 10 }}>{glyph}</span>}
      {children}
    </button>
  );
}

function NJSection({ code, title, right, children }) {
  return (
    <div style={{ border: '1px solid var(--tm-rule-2)', background: 'var(--tm-panel)', display: 'flex', flexDirection: 'column' }}>
      <div style={{ display: 'flex', alignItems: 'center', gap: 8, padding: '8px 12px', borderBottom: '1px solid var(--tm-rule)', background: 'rgba(255,255,255,0.02)' }}>
        <span className="tm-code">{code}</span>
        <span style={{ fontSize: 11.5, color: '#fff', letterSpacing: '0.08em', textTransform: 'uppercase', fontWeight: 600 }}>{title}</span>
        {right && <span style={{ marginLeft: 'auto' }}>{right}</span>}
      </div>
      <div style={{ padding: 14 }}>{children}</div>
    </div>
  );
}

// ── Main view ────────────────────────────────────────────────────────
function NewJobView() {
  const [selectedBlocks, setSelectedBlocks] = React.useState(new Set(['IUL-A', 'IUL-B', 'ANN-DEF']));
  const [recipe, setRecipe] = React.useState('ASM-2026-Q1-v3');
  const [asOf, setAsOf] = React.useState('2026-03-31');
  const [bases, setBases] = React.useState(new Set(['STAT', 'GAAP', 'ECON']));
  const [measures, setMeasures] = React.useState(new Set([
    'CARVM reserve', 'PBR NPR', 'PBR DR', 'PBR SR', 'C3 Phase 1',
    'DAC', 'LFPB (LDTI)', 'Market risk benefit',
    'Best-estimate liability', 'Required capital', 'Duration',
  ]));
  const [scenMode, setScenMode] = React.useState('stochastic'); // stochastic | deterministic | stress
  const [scenCount, setScenCount] = React.useState('1024');
  const [scenSet, setScenSet] = React.useState('SS-41 · AIRG v2.0');
  const [computeMode, setComputeMode] = React.useState('GPU hybrid');
  const [priority, setPriority] = React.useState('normal');
  const [workerPool, setWorkerPool] = React.useState('rips-golf.sfo');
  const [schedule, setSchedule] = React.useState('now'); // now | at | recurring
  const [schedAt, setSchedAt] = React.useState('2026-04-22 18:00 UTC');
  const [notifyDone, setNotifyDone] = React.useState(true);
  const [notifyWarn, setNotifyWarn] = React.useState(true);
  const [notifyFail, setNotifyFail] = React.useState(true);
  const [notifyChannels, setNotifyChannels] = React.useState(new Set(['slack']));
  const [ticket, setTicket] = React.useState('VAL-2026-Q1');
  const [comment, setComment] = React.useState('');
  const [cmdOpen, setCmdOpen] = React.useState(false);

  const toggle = (set, setter, v) => {
    const n = new Set(set); n.has(v) ? n.delete(v) : n.add(v); setter(n);
  };
  const applyTemplate = (t) => {
    if (t.id === 't-qclose') {
      setSelectedBlocks(new Set(NJ_BLOCKS.map(b => b.id)));
      setBases(new Set(['STAT', 'GAAP', 'ECON']));
      setScenMode('stochastic'); setScenCount('1024');
    } else if (t.id === 't-qclose-s') {
      setSelectedBlocks(new Set(NJ_BLOCKS.map(b => b.id)));
      setBases(new Set(['STAT']));
    } else if (t.id === 't-sens') {
      setSelectedBlocks(new Set(['IUL-A', 'TERM-L15', 'ANN-DEF']));
      setBases(new Set(['STAT']));
      setScenMode('deterministic');
    } else if (t.id === 't-whatif') {
      setSelectedBlocks(new Set(['IUL-A']));
      setBases(new Set(['GAAP']));
      setScenMode('stress');
    } else if (t.id === 't-capital') {
      setSelectedBlocks(new Set(NJ_BLOCKS.map(b => b.id)));
      setBases(new Set(['ECON'])); setScenCount('2048');
    }
  };

  React.useEffect(() => {
    const fn = (e) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') { e.preventDefault(); setCmdOpen(true); }
      if ((e.metaKey || e.ctrlKey) && e.key === 'Enter') { e.preventDefault(); /* submit */ }
      if (e.key === 'Escape') setCmdOpen(false);
    };
    window.addEventListener('keydown', fn);
    return () => window.removeEventListener('keydown', fn);
  }, []);

  const totalPolicies = Array.from(selectedBlocks)
    .map(id => NJ_BLOCKS.find(b => b.id === id)?.policies || 0)
    .reduce((a, b) => a + b, 0);

  const items = [
    { code: 'TPL', label: 'Load template · Quarter close', hint: '' },
    { code: 'SUB', label: 'Submit batch', hint: '⌘↵' },
    { code: 'DRY', label: 'Dry-run (validate only)', hint: '' },
    { code: 'SAV', label: 'Save as new template', hint: '' },
    { code: 'DASH', label: 'Back to Dashboard', hint: 'F1' },
  ];

  return (
    <div className="tm-artboard">
      <Ticker />
      {/* Breadcrumb */}
      <div style={{ display: 'flex', alignItems: 'stretch', height: 30, borderBottom: '1px solid var(--tm-rule-2)', background: 'var(--tm-bg-2)', fontFamily: 'var(--tm-mono)', fontSize: 11 }}>
        <div style={{ padding: '0 14px', display: 'flex', alignItems: 'center', borderRight: '1px solid var(--tm-rule)', color: 'var(--tm-ink-faint)', letterSpacing: '0.1em', textTransform: 'uppercase', fontSize: 10 }}>
          <span>DASH / JOBS / <span style={{ color: 'var(--tm-cyan)' }}>NEW</span></span>
        </div>
        {['Catalog', 'Extracts', 'Recipes', 'Lineage', 'Trace', 'Archive', 'New Job'].map((t, i) => (
          <div key={t} style={{
            padding: '0 14px', display: 'flex', alignItems: 'center',
            borderRight: '1px solid var(--tm-rule)',
            color: i === 6 ? 'var(--tm-cyan)' : 'var(--tm-ink-dim)',
            borderBottom: i === 6 ? '2px solid var(--tm-cyan)' : 'none',
            background: i === 6 ? 'rgba(76,201,240,0.05)' : 'transparent',
            textTransform: 'uppercase', letterSpacing: '0.08em', fontSize: 10, cursor: 'pointer',
          }}>{t}</div>
        ))}
        <div style={{ marginLeft: 'auto', display: 'flex', alignItems: 'center', gap: 10, padding: '0 14px', color: 'var(--tm-ink-dim)' }}>
          <span className="tm-mono tm-faint" style={{ fontSize: 10 }}>⌘↵ submit</span>
          <button onClick={() => setCmdOpen(true)} style={{ background: 'transparent', border: '1px solid var(--tm-rule)', color: 'var(--tm-ink-dim)', padding: '1px 6px', borderRadius: 2, cursor: 'pointer', fontFamily: 'var(--tm-mono)', fontSize: 10 }}>⌘K</button>
        </div>
      </div>

      {/* Top banner */}
      <div style={{ padding: '14px 20px', borderBottom: '1px solid var(--tm-rule-2)', background: 'var(--tm-bg-2)' }}>
        <div style={{ display: 'flex', alignItems: 'baseline', gap: 10, marginBottom: 4 }}>
          <span style={{ fontSize: 9.5, letterSpacing: '0.18em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontFamily: 'var(--tm-mono)' }}>Compose Batch</span>
          <span style={{ color: 'var(--tm-cyan)', fontFamily: 'var(--tm-mono)', fontSize: 20 }}>NEW JOB</span>
          <span className="tm-mono tm-faint" style={{ fontSize: 11 }}>multi-block · shared config · single submission</span>
        </div>
        <div className="tm-mono" style={{ fontSize: 10.5, color: 'var(--tm-ink-dim)' }}>
          selected · <span style={{ color: 'var(--tm-cyan)' }}>{selectedBlocks.size} blocks</span> · <span style={{ color: 'var(--tm-lime)' }}>{totalPolicies.toLocaleString()} policies</span> · <span style={{ color: 'var(--tm-violet)' }}>{recipe}</span> · <span style={{ color: 'var(--tm-amber)' }}>{bases.size} bases</span> · <span style={{ color: 'var(--tm-orange)' }}>{measures.size} measures</span> · <span>{scenCount} scenarios</span>
        </div>
      </div>

      {/* Templates + recent */}
      <div style={{ padding: '10px 20px', borderBottom: '1px solid var(--tm-rule-2)', background: 'var(--tm-bg-2)', display: 'flex', gap: 14, alignItems: 'flex-start', flexWrap: 'wrap' }}>
        <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
          <span style={{ fontSize: 9.5, letterSpacing: '0.14em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontFamily: 'var(--tm-mono)' }}>Quick start · templates</span>
          <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
            {NJ_TEMPLATES.map(t => (
              <button key={t.id} onClick={() => applyTemplate(t)}
                style={{
                  border: '1px solid var(--tm-rule-2)', background: 'var(--tm-panel)',
                  padding: '5px 10px', fontFamily: 'var(--tm-mono)', fontSize: 10.5,
                  color: 'var(--tm-ink)', cursor: 'pointer', textAlign: 'left',
                }} title={`${t.scope} · by ${t.owner}`}>
                <span style={{ color: 'var(--tm-amber)', marginRight: 6 }}>❖</span>
                {t.label}
                <span className="tm-faint" style={{ marginLeft: 8, fontSize: 9.5 }}>{t.runs}</span>
              </button>
            ))}
          </div>
        </div>
        <div style={{ height: 34, width: 1, background: 'var(--tm-rule-2)', alignSelf: 'center' }} />
        <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
          <span style={{ fontSize: 9.5, letterSpacing: '0.14em', textTransform: 'uppercase', color: 'var(--tm-ink-faint)', fontFamily: 'var(--tm-mono)' }}>Recent</span>
          <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
            {NJ_RECENT.map(r => (
              <button key={r.id}
                style={{
                  border: '1px solid var(--tm-rule-2)', background: 'var(--tm-panel)',
                  padding: '5px 10px', fontFamily: 'var(--tm-mono)', fontSize: 10.5,
                  color: 'var(--tm-ink-dim)', cursor: 'pointer',
                }}>
                <span style={{ color: 'var(--tm-cyan)', marginRight: 6 }}>{r.id}</span>
                <span style={{ color: 'var(--tm-ink)' }}>{r.label}</span>
                <span className="tm-faint" style={{ marginLeft: 8, fontSize: 9.5 }}>{r.when}</span>
              </button>
            ))}
          </div>
        </div>
      </div>

      {/* Body — grid of sections */}
      <div style={{ flex: 1, minHeight: 0, overflow: 'auto', padding: 18, background: 'var(--tm-bg)' }}>
        <div style={{
          display: 'grid',
          gridTemplateColumns: '1.4fr 1fr',
          gridTemplateRows: 'auto auto auto auto',
          gap: 14,
        }}>
          {/* Blocks */}
          <div style={{ gridColumn: 'span 2' }}>
            <NJSection code="BLK" title="Blocks · multi-select"
              right={
                <span style={{ display: 'flex', gap: 6 }}>
                  <NJChip active={selectedBlocks.size === NJ_BLOCKS.length} onClick={() => setSelectedBlocks(new Set(NJ_BLOCKS.map(b => b.id)))}>all</NJChip>
                  <NJChip onClick={() => setSelectedBlocks(new Set())}>none</NJChip>
                  <span className="tm-mono tm-faint" style={{ fontSize: 10.5, alignSelf: 'center', marginLeft: 6 }}>{selectedBlocks.size} / {NJ_BLOCKS.length}</span>
                </span>
              }>
              <div style={{ display: 'grid', gridTemplateColumns: 'repeat(4, 1fr)', gap: 8 }}>
                {NJ_BLOCKS.map(b => {
                  const sel = selectedBlocks.has(b.id);
                  return (
                    <div key={b.id} onClick={() => toggle(selectedBlocks, setSelectedBlocks, b.id)}
                      style={{
                        border: sel ? '1px solid var(--tm-cyan)' : '1px solid var(--tm-rule-2)',
                        background: sel ? 'rgba(76,201,240,0.06)' : '#0a0b0d',
                        padding: '8px 10px', cursor: 'pointer',
                      }}>
                      <div style={{ display: 'flex', alignItems: 'center', gap: 6, marginBottom: 2 }}>
                        <span style={{
                          width: 12, height: 12, display: 'inline-flex', alignItems: 'center', justifyContent: 'center',
                          border: '1px solid ' + (sel ? 'var(--tm-cyan)' : 'var(--tm-rule-2)'),
                          background: sel ? 'var(--tm-cyan)' : 'transparent',
                          color: '#0a0b0d', fontFamily: 'var(--tm-mono)', fontSize: 9,
                        }}>{sel ? '✓' : ''}</span>
                        <span className="tm-mono" style={{ fontSize: 11.5, color: sel ? '#fff' : 'var(--tm-ink)', letterSpacing: '0.04em' }}>{b.id}</span>
                        <span style={{ marginLeft: 'auto', width: 6, height: 6, borderRadius: '50%', background: b.health === 'green' ? 'var(--tm-pos)' : 'var(--tm-amber)' }} />
                      </div>
                      <div className="tm-dim" style={{ fontSize: 10.5 }}>{b.name}</div>
                      <div className="tm-mono tm-faint" style={{ fontSize: 9.5, marginTop: 3 }}>
                        {b.policies.toLocaleString()} · {b.face}
                      </div>
                    </div>
                  );
                })}
              </div>
            </NJSection>
          </div>

          {/* Recipe + as-of */}
          <NJSection code="RCP" title="Assumption Recipe · Valuation Date">
            {njLabel('Recipe')}
            <div style={{ display: 'flex', flexDirection: 'column', gap: 4, marginBottom: 12 }}>
              {NJ_RECIPES.map(r => (
                <label key={r.id} style={{ display: 'flex', alignItems: 'center', gap: 10, cursor: 'pointer', padding: '4px 6px', border: '1px solid ' + (recipe === r.id ? 'var(--tm-violet)' : 'transparent'), background: recipe === r.id ? 'rgba(184,146,255,0.06)' : 'transparent' }}>
                  <input type="radio" checked={recipe === r.id} onChange={() => setRecipe(r.id)}
                    style={{ accentColor: '#b892ff' }} />
                  <span className="tm-mono" style={{ fontSize: 11, color: recipe === r.id ? 'var(--tm-violet)' : 'var(--tm-ink)' }}>{r.id}</span>
                  <span style={{ fontSize: 11, color: 'var(--tm-ink-dim)' }}>{r.label}</span>
                  <span className="tm-mono tm-faint" style={{ fontSize: 9.5, marginLeft: 'auto' }}>{r.published} · {r.by}</span>
                </label>
              ))}
            </div>
            {njLabel('Valuation date · as-of')}
            <div style={{ display: 'flex', gap: 8, alignItems: 'center' }}>
              <NJInput value={asOf} onChange={setAsOf} width={140} />
              <span className="tm-faint tm-mono" style={{ fontSize: 10 }}>quarter end · 2026-Q1</span>
            </div>
          </NJSection>

          {/* Outputs */}
          <NJSection code="OUT" title="Outputs · bases × measures"
            right={<span className="tm-mono tm-faint" style={{ fontSize: 10 }}>{bases.size} bases · {measures.size} measures</span>}>
            {njLabel('Reporting bases')}
            <div style={{ display: 'flex', gap: 6, marginBottom: 12 }}>
              {['STAT', 'GAAP', 'ECON'].map(b => (
                <NJChip key={b} active={bases.has(b)} onClick={() => toggle(bases, setBases, b)}
                  tone={b === 'STAT' ? 'cyan' : b === 'GAAP' ? 'violet' : 'orange'}>
                  {b}
                </NJChip>
              ))}
            </div>
            {njLabel('Measures')}
            <div style={{ display: 'grid', gridTemplateColumns: '1fr', gap: 8 }}>
              {['STAT', 'GAAP', 'ECON'].map(b => {
                if (!bases.has(b)) return null;
                const tone = b === 'STAT' ? 'cyan' : b === 'GAAP' ? 'violet' : 'orange';
                return (
                  <div key={b}>
                    <div style={{ fontSize: 9.5, color: `var(--tm-${tone})`, fontFamily: 'var(--tm-mono)', letterSpacing: '0.12em', marginBottom: 4 }}>{b}</div>
                    <div style={{ display: 'flex', gap: 4, flexWrap: 'wrap' }}>
                      {NJ_MEASURES_BY_BASIS[b].map(m => (
                        <NJChip key={m} active={measures.has(m)} onClick={() => toggle(measures, setMeasures, m)} tone={tone}>
                          {m}
                        </NJChip>
                      ))}
                    </div>
                  </div>
                );
              })}
            </div>
          </NJSection>

          {/* Scenarios */}
          <NJSection code="SCN" title="Scenario set">
            {njLabel('Mode')}
            <div style={{ display: 'flex', gap: 6, marginBottom: 12 }}>
              {['stochastic', 'deterministic', 'stress'].map(m => (
                <NJChip key={m} active={scenMode === m} onClick={() => setScenMode(m)}>{m}</NJChip>
              ))}
            </div>
            {scenMode === 'stochastic' && (
              <React.Fragment>
                {njLabel('Paths')}
                <div style={{ display: 'flex', gap: 6, marginBottom: 12 }}>
                  {['256', '512', '1024', '2048', '5000'].map(n => (
                    <NJChip key={n} active={scenCount === n} onClick={() => setScenCount(n)}>{n}</NJChip>
                  ))}
                </div>
                {njLabel('Generator · scenario set')}
                <NJInput value={scenSet} onChange={setScenSet} width={320} />
              </React.Fragment>
            )}
            {scenMode === 'deterministic' && (
              <React.Fragment>
                {njLabel('Scenario set')}
                <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                  {['NY-7 regulatory', 'AG-43 det-20', 'Internal-12', 'Custom…'].map(s => (
                    <NJChip key={s} active={scenSet === s} onClick={() => setScenSet(s)}>{s}</NJChip>
                  ))}
                </div>
              </React.Fragment>
            )}
            {scenMode === 'stress' && (
              <React.Fragment>
                {njLabel('Stresses')}
                <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                  {['rates +100bps', 'rates −100bps', 'lapse +200bps', 'mortality +5%', 'equity −30%', 'custom…'].map(s => (
                    <NJChip key={s} tone="amber">{s}</NJChip>
                  ))}
                </div>
              </React.Fragment>
            )}
          </NJSection>

          {/* Compute */}
          <NJSection code="CMP" title="Compute">
            {njLabel('Mode')}
            <div style={{ display: 'flex', gap: 6, marginBottom: 12 }}>
              {['GPU hybrid', 'GPU only', 'CPU'].map(m => (
                <NJChip key={m} active={computeMode === m} onClick={() => setComputeMode(m)}>{m}</NJChip>
              ))}
            </div>
            {njLabel('Priority')}
            <div style={{ display: 'flex', gap: 6, marginBottom: 12 }}>
              {[['low', 'slate'], ['normal', 'cyan'], ['high', 'amber'], ['critical', 'magenta']].map(([p, tone]) => (
                <NJChip key={p} active={priority === p} onClick={() => setPriority(p)} tone={tone}>{p}</NJChip>
              ))}
            </div>
            {njLabel('Worker pool')}
            <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
              {['rips-golf.sfo', 'rips-hotel.ord', 'rips-india.iad', 'auto-assign'].map(w => (
                <NJChip key={w} active={workerPool === w} onClick={() => setWorkerPool(w)}>{w}</NJChip>
              ))}
            </div>
          </NJSection>

          {/* Schedule */}
          <NJSection code="SCH" title="Schedule">
            {njLabel('When')}
            <div style={{ display: 'flex', gap: 6, marginBottom: 12 }}>
              {[['now', 'run now'], ['at', 'at time…'], ['recurring', 'recurring…']].map(([v, l]) => (
                <NJChip key={v} active={schedule === v} onClick={() => setSchedule(v)}>{l}</NJChip>
              ))}
            </div>
            {schedule === 'at' && (
              <React.Fragment>
                {njLabel('Run at')}
                <NJInput value={schedAt} onChange={setSchedAt} width={240} />
              </React.Fragment>
            )}
            {schedule === 'recurring' && (
              <React.Fragment>
                {njLabel('Cadence')}
                <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                  {['daily 02:00 UTC', 'weekly Mon 02:00', 'monthly 1st', 'quarter-close', 'cron…'].map(c => (
                    <NJChip key={c} tone="violet">{c}</NJChip>
                  ))}
                </div>
              </React.Fragment>
            )}
          </NJSection>

          {/* Notifications + reference */}
          <NJSection code="NTF" title="Notifications · reference">
            {njLabel('Notify on')}
            <div style={{ display: 'flex', gap: 16, marginBottom: 12, fontFamily: 'var(--tm-mono)', fontSize: 11 }}>
              <label style={{ display: 'flex', alignItems: 'center', gap: 6, cursor: 'pointer' }}>
                <input type="checkbox" checked={notifyDone} onChange={e => setNotifyDone(e.target.checked)} style={{ accentColor: '#2ec27e' }} />
                <span style={{ color: notifyDone ? 'var(--tm-pos)' : 'var(--tm-ink-dim)' }}>done</span>
              </label>
              <label style={{ display: 'flex', alignItems: 'center', gap: 6, cursor: 'pointer' }}>
                <input type="checkbox" checked={notifyWarn} onChange={e => setNotifyWarn(e.target.checked)} style={{ accentColor: '#f9c846' }} />
                <span style={{ color: notifyWarn ? 'var(--tm-amber)' : 'var(--tm-ink-dim)' }}>warn</span>
              </label>
              <label style={{ display: 'flex', alignItems: 'center', gap: 6, cursor: 'pointer' }}>
                <input type="checkbox" checked={notifyFail} onChange={e => setNotifyFail(e.target.checked)} style={{ accentColor: '#ff4d5a' }} />
                <span style={{ color: notifyFail ? 'var(--tm-neg)' : 'var(--tm-ink-dim)' }}>fail</span>
              </label>
            </div>
            {njLabel('Channels')}
            <div style={{ display: 'flex', gap: 6, marginBottom: 12 }}>
              {['slack', 'email', 'pager', 'webhook'].map(c => (
                <NJChip key={c} active={notifyChannels.has(c)} onClick={() => toggle(notifyChannels, setNotifyChannels, c)}>{c}</NJChip>
              ))}
            </div>
            {njLabel('Ticket / change ref')}
            <div style={{ display: 'flex', gap: 8, marginBottom: 10 }}>
              <NJInput value={ticket} onChange={setTicket} width={180} placeholder="VAL-2026-Q1" />
            </div>
            {njLabel('Comment')}
            <textarea value={comment} onChange={e => setComment(e.target.value)}
              placeholder="Reason for this run, reviewer, links…"
              style={{
                width: '100%', minHeight: 52, background: '#0a0b0d',
                border: '1px solid var(--tm-rule-2)', color: 'var(--tm-ink)',
                fontFamily: 'var(--tm-mono)', fontSize: 11, padding: 8, outline: 'none', resize: 'vertical',
              }} />
          </NJSection>
        </div>
      </div>

      {/* Submit bar */}
      <div style={{
        borderTop: '1px solid var(--tm-rule-2)', background: 'var(--tm-bg-2)',
        padding: '12px 20px', display: 'flex', alignItems: 'center', gap: 16,
      }}>
        <div style={{ display: 'flex', gap: 16, fontFamily: 'var(--tm-mono)', fontSize: 10.5, color: 'var(--tm-ink-dim)', flexWrap: 'wrap' }}>
          <span><span style={{ color: 'var(--tm-cyan)' }}>{selectedBlocks.size}</span> blocks</span>
          <span className="tm-faint">·</span>
          <span><span style={{ color: 'var(--tm-violet)' }}>{recipe}</span></span>
          <span className="tm-faint">·</span>
          <span><span style={{ color: 'var(--tm-amber)' }}>{bases.size}</span> bases · <span style={{ color: 'var(--tm-orange)' }}>{measures.size}</span> measures</span>
          <span className="tm-faint">·</span>
          <span><span style={{ color: 'var(--tm-lime)' }}>{scenMode}</span>{scenMode === 'stochastic' ? ` · ${scenCount}` : ''}</span>
          <span className="tm-faint">·</span>
          <span>{computeMode} · {priority}</span>
          <span className="tm-faint">·</span>
          <span>{schedule === 'now' ? 'run now' : schedule === 'at' ? `at ${schedAt}` : 'recurring'}</span>
        </div>
        <div style={{ marginLeft: 'auto', display: 'flex', gap: 8 }}>
          <button className="tm-btn tm-btn-ghost">DRY RUN</button>
          <button className="tm-btn tm-btn-ghost">SAVE AS TEMPLATE</button>
          <button className="tm-btn" style={{ minWidth: 120 }}>
            SUBMIT · <span style={{ opacity: 0.6, marginLeft: 4 }}>⌘↵</span>
          </button>
        </div>
      </div>

      <Footer />
      <CmdK open={cmdOpen} onClose={() => setCmdOpen(false)} items={items} />
    </div>
  );
}

Object.assign(window, { NewJobView });
