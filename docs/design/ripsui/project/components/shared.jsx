// Shared terminal components for RIPS dashboard variations.
// Panels, sparklines, heat-strip, tiny charts, data rows, cmd-K.

// ── Sparkline ──────────────────────────────────────────────
function Sparkline({ data, width = 80, height = 18, color = 'currentColor', fill, strokeWidth = 1.25, dots = false }) {
  if (!data || data.length < 2) return null;
  const min = Math.min(...data);
  const max = Math.max(...data);
  const range = max - min || 1;
  const step = width / (data.length - 1);
  const points = data.map((v, i) => [i * step, height - ((v - min) / range) * height]);
  const d = points.map(([x, y], i) => (i === 0 ? `M${x},${y}` : `L${x},${y}`)).join(' ');
  const last = points[points.length - 1];
  return (
    <svg width={width} height={height} style={{ display: 'inline-block', verticalAlign: 'middle', overflow: 'visible' }}>
      {fill && <path d={`${d} L${width},${height} L0,${height} Z`} fill={fill} opacity="0.25" />}
      <path d={d} fill="none" stroke={color} strokeWidth={strokeWidth} strokeLinejoin="round" strokeLinecap="round" />
      {dots && <circle cx={last[0]} cy={last[1]} r={1.8} fill={color} />}
    </svg>
  );
}

// ── Bar sparkline ──────────────────────────────────────────
function SparkBars({ data, width = 80, height = 18, color = 'currentColor' }) {
  if (!data || data.length < 1) return null;
  const max = Math.max(...data.map(Math.abs)) || 1;
  const bw = width / data.length;
  return (
    <svg width={width} height={height} style={{ display: 'inline-block', verticalAlign: 'middle' }}>
      {data.map((v, i) => {
        const h = (Math.abs(v) / max) * (height / 2);
        const y = v >= 0 ? height / 2 - h : height / 2;
        return <rect key={i} x={i * bw + 0.5} y={y} width={Math.max(1, bw - 1)} height={Math.max(1, h)} fill={v >= 0 ? color : '#ff4d5a'} opacity={v >= 0 ? 0.85 : 0.85} />;
      })}
    </svg>
  );
}

// ── Heat strip: signature scenario fan ─────────────────────
// Each cell = one scenario's value at one time-step; color intensity = value.
function HeatStrip({ matrix, width, height, rowLabels, lo = '#0a2740', hi = '#4cc9f0', negHi = '#ff4d5a' }) {
  const rows = matrix.length;
  const cols = matrix[0]?.length || 0;
  const cw = width / cols;
  const rh = height / rows;
  const flat = matrix.flat();
  const max = Math.max(...flat.map(Math.abs)) || 1;
  return (
    <svg width={width} height={height} style={{ display: 'block' }}>
      {matrix.map((row, r) =>
        row.map((v, c) => {
          const t = Math.abs(v) / max;
          // lerp lo→hi in hex
          const col = v >= 0 ? mix(lo, hi, t) : mix(lo, negHi, t);
          return <rect key={`${r}-${c}`} x={c * cw} y={r * rh} width={cw + 0.5} height={rh + 0.5} fill={col} />;
        })
      )}
    </svg>
  );
}

function mix(a, b, t) {
  const pa = hexToRgb(a), pb = hexToRgb(b);
  const r = Math.round(pa[0] + (pb[0] - pa[0]) * t);
  const g = Math.round(pa[1] + (pb[1] - pa[1]) * t);
  const bl = Math.round(pa[2] + (pb[2] - pa[2]) * t);
  return `rgb(${r},${g},${bl})`;
}
function hexToRgb(h) {
  const x = h.replace('#', '');
  return [parseInt(x.slice(0, 2), 16), parseInt(x.slice(2, 4), 16), parseInt(x.slice(4, 6), 16)];
}

// ── Fan chart: stochastic reserve paths w/ percentile bands ──
function FanChart({ paths, width = 360, height = 120, accent = '#4cc9f0' }) {
  if (!paths || !paths.length) return null;
  const T = paths[0].length;
  const step = width / (T - 1);
  // Compute percentile bands
  const pct = (arr, p) => {
    const s = [...arr].sort((a, b) => a - b);
    const idx = (s.length - 1) * p;
    const lo = Math.floor(idx), hi = Math.ceil(idx);
    return s[lo] + (s[hi] - s[lo]) * (idx - lo);
  };
  const bands = [];
  for (let t = 0; t < T; t++) {
    const col = paths.map(p => p[t]);
    bands.push({
      p05: pct(col, 0.05), p25: pct(col, 0.25),
      p50: pct(col, 0.5), p75: pct(col, 0.75), p95: pct(col, 0.95),
    });
  }
  const all = bands.flatMap(b => [b.p05, b.p95]);
  const mn = Math.min(...all), mx = Math.max(...all);
  const rng = mx - mn || 1;
  const y = v => height - ((v - mn) / rng) * height;
  const band = (a, b) => {
    const top = bands.map((bd, i) => `${i === 0 ? 'M' : 'L'}${i * step},${y(bd[a])}`).join(' ');
    const bot = bands.map((bd, i) => `L${(T - 1 - i) * step},${y(bands[T - 1 - i][b])}`).reverse().join(' ');
    return `${top} ${bot} Z`;
  };
  const line = bands.map((bd, i) => `${i === 0 ? 'M' : 'L'}${i * step},${y(bd.p50)}`).join(' ');
  return (
    <svg width={width} height={height} style={{ display: 'block' }}>
      <path d={band('p05', 'p95')} fill={accent} opacity="0.1" />
      <path d={band('p25', 'p75')} fill={accent} opacity="0.22" />
      <path d={line} fill="none" stroke={accent} strokeWidth={1.5} />
    </svg>
  );
}

// ── Panel chrome ──────────────────────────────────────────
function Panel({ title, code, right, children, style, flex, pad = true }) {
  return (
    <div className="tm-panel" style={{ flex, ...style }}>
      <div className="tm-panel-head">
        <div className="tm-panel-title">
          {code && <span className="tm-code">{code}</span>}
          <span>{title}</span>
        </div>
        <div className="tm-panel-right">{right}</div>
      </div>
      <div className={pad ? 'tm-panel-body' : 'tm-panel-body tm-flush'}>{children}</div>
    </div>
  );
}

// ── Tag / chip ────────────────────────────────────────────
function Tag({ children, tone = 'slate', style }) {
  return <span className={`tm-tag tm-tag-${tone}`} style={style}>{children}</span>;
}

// ── Status dot ────────────────────────────────────────────
function Dot({ tone = 'lime', pulse }) {
  return <span className={`tm-dot tm-dot-${tone} ${pulse ? 'tm-dot-pulse' : ''}`} />;
}

// ── Delta number (colored ± with triangle) ────────────────
function Delta({ v, unit = '', digits = 2 }) {
  const up = v >= 0;
  return (
    <span className={up ? 'tm-pos' : 'tm-neg'}>
      {up ? '▲' : '▼'} {Math.abs(v).toFixed(digits)}{unit}
    </span>
  );
}

// ── Function key bar ──────────────────────────────────────
function Fkey({ k, label }) {
  return (
    <span className="tm-fkey">
      <kbd>{k}</kbd><span>{label}</span>
    </span>
  );
}

// ── Command palette ───────────────────────────────────────
function CmdK({ open, onClose, items }) {
  const [q, setQ] = React.useState('');
  const inputRef = React.useRef();
  const [sel, setSel] = React.useState(0);
  React.useEffect(() => {
    if (open) { setQ(''); setSel(0); setTimeout(() => inputRef.current?.focus(), 30); }
  }, [open]);
  const filtered = items.filter(it => (it.label + ' ' + (it.code || '') + ' ' + (it.hint || '')).toLowerCase().includes(q.toLowerCase()));
  if (!open) return null;
  return (
    <div className="tm-cmdk-backdrop" onClick={onClose}>
      <div className="tm-cmdk" onClick={e => e.stopPropagation()}>
        <div className="tm-cmdk-input">
          <span style={{ color: '#4cc9f0', fontFamily: 'var(--tm-mono)' }}>&gt;_</span>
          <input ref={inputRef} value={q} onChange={e => { setQ(e.target.value); setSel(0); }}
            onKeyDown={e => {
              if (e.key === 'Escape') onClose();
              if (e.key === 'ArrowDown') { setSel(s => Math.min(filtered.length - 1, s + 1)); e.preventDefault(); }
              if (e.key === 'ArrowUp') { setSel(s => Math.max(0, s - 1)); e.preventDefault(); }
              if (e.key === 'Enter') { filtered[sel]?.run?.(); onClose(); }
            }}
            placeholder="type a command or function code — e.g. JOB 4821, RUN CMP, WRK" />
          <kbd style={{ opacity: 0.5 }}>ESC</kbd>
        </div>
        <div className="tm-cmdk-list">
          {filtered.length === 0 && <div className="tm-cmdk-empty">no matches</div>}
          {filtered.map((it, i) => (
            <div key={i} className={`tm-cmdk-item ${i === sel ? 'tm-cmdk-sel' : ''}`} onMouseEnter={() => setSel(i)}>
              <span className="tm-cmdk-code">{it.code}</span>
              <span className="tm-cmdk-label">{it.label}</span>
              <span className="tm-cmdk-hint">{it.hint}</span>
            </div>
          ))}
        </div>
        <div className="tm-cmdk-foot">
          <span><kbd>↑↓</kbd> nav</span>
          <span><kbd>↵</kbd> run</span>
          <span><kbd>ESC</kbd> close</span>
        </div>
      </div>
    </div>
  );
}

// ── Export globals ─────────────────────────────────────────
Object.assign(window, {
  Sparkline, SparkBars, HeatStrip, FanChart, Panel, Tag, Dot, Delta, Fkey, CmdK, mix, hexToRgb,
});
