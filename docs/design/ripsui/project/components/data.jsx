// Synthetic but internally-consistent RIPS-ish data for the dashboard.
// One seeded RNG keeps things stable across reloads.

function mkRng(seed) {
  let s = seed >>> 0;
  return () => { s = (s * 1664525 + 1013904223) >>> 0; return s / 4294967296; };
}
const rng = mkRng(20260422);
const rand = (a, b) => a + rng() * (b - a);

// Generate a monotonic-ish walk
function walk(n, start = 100, vol = 0.02, drift = 0.002) {
  const out = [start];
  for (let i = 1; i < n; i++) out.push(out[i - 1] * (1 + drift + (rng() - 0.5) * vol));
  return out;
}

// Heat matrix: rows = scenarios, cols = time
function scenarioMatrix(rows, cols, baseline = 0) {
  const m = [];
  for (let r = 0; r < rows; r++) {
    const row = [];
    let v = baseline + (rng() - 0.5) * 0.5;
    for (let c = 0; c < cols; c++) {
      v += (rng() - 0.5) * 0.4;
      // Tail scenarios skew negative
      if (r < 3 || r > rows - 4) v -= 0.05;
      row.push(v);
    }
    m.push(row);
  }
  return m.sort((a, b) => a[a.length - 1] - b[b.length - 1]); // sorted by terminal value
}

// Stochastic fan paths
function fanPaths(n = 80, t = 40, start = 1.0) {
  const paths = [];
  for (let i = 0; i < n; i++) {
    const p = [start];
    let v = start;
    for (let k = 1; k < t; k++) {
      v *= 1 + 0.002 + (rng() - 0.5) * 0.035;
      p.push(v);
    }
    paths.push(p);
  }
  return paths;
}

const DATA = {
  generatedAt: '2026-04-22 14:08:17 EDT',
  cluster: {
    workers: 14,
    workersOnline: 12,
    gpuWorkers: 4,
    cpuCapacity: 248,
    cpuInUse: 187,
    gpuCapacity: 16,
    gpuInUse: 11,
    queueDepth: 7,
    throughput24h: 18423,
    ledgerRowsLast24h: 4_821_372_811,
    ledgerBytesLast24h: 812e9,
  },
  ledgerSpark: walk(48, 120, 0.04, 0.005),
  jobs: [
    { id: 'J-4821', name: 'Q2 STAT Val · IUL Block 17', basis: 'STAT', status: 'running', phase: '4/6 · Asset roll-forward', progress: 0.67, eta: '00:11:42', scenarios: '1,024 / 1,024', reserveMode: 'GPU hybrid', worker: 'wrk-07 · mtl', spark: walk(30, 80, 0.04, 0.002), owner: 'mjg', started: '13:21:44' },
    { id: 'J-4820', name: 'GAAP LDTI · Term Block 04', basis: 'GAAP', status: 'running', phase: '2/6 · Premium & charges', progress: 0.31, eta: '00:28:05', scenarios: '500 / 500', reserveMode: 'CPU', worker: 'wrk-02,04,11', spark: walk(30, 60, 0.05, 0.003), owner: 'ehk', started: '13:38:12' },
    { id: 'J-4819', name: 'CTE70 Inner Loop · VUL Block 09', basis: 'STAT', status: 'queued', phase: '— waiting for GPU slot', progress: 0, eta: '—', scenarios: '10,000 / 10,000', reserveMode: 'GPU', worker: '—', spark: null, owner: 'rgs', started: '13:44:03' },
    { id: 'J-4818', name: 'AIRG Outer · GUL Shadow', basis: 'STAT', status: 'running', phase: '5/6 · Reserve valuation', progress: 0.88, eta: '00:03:19', scenarios: '200 / 200', reserveMode: 'Hybrid', worker: 'wrk-01,03,05,08', spark: walk(30, 95, 0.03, 0.004), owner: 'mjg', started: '12:48:57' },
    { id: 'J-4817', name: 'Sensitivity · Mortality +10%', basis: 'BOTH', status: 'completed', phase: 'complete', progress: 1, eta: '—', scenarios: '64 / 64', reserveMode: 'CPU', worker: 'wrk-02', spark: walk(30, 100, 0.02, 0.002), owner: 'rgs', started: '11:02:18' },
    { id: 'J-4816', name: 'Reinsurance YRT · Block 22', basis: 'STAT', status: 'failed', phase: 'phase 3 · ALM diverged', progress: 0.42, eta: '—', scenarios: '1 / 1', reserveMode: 'CPU', worker: 'wrk-09', spark: walk(30, 50, 0.08, -0.005), owner: 'ehk', started: '10:14:07' },
    { id: 'J-4815', name: 'IUL Cap Refresh · Prod Snap', basis: 'STAT', status: 'completed', phase: 'complete', progress: 1, eta: '—', scenarios: '1 / 1', reserveMode: 'CPU', worker: 'wrk-06', spark: walk(30, 70, 0.02, 0.001), owner: 'mjg', started: '09:38:44' },
  ],
  workers: [
    { id: 'wrk-01', host: 'rips-alpha.ams', arch: 'x86_64 · 32c', gpu: null,      load: 0.72, mem: 0.58, jobs: 1, ping: 4,  ver: '1.14.2' },
    { id: 'wrk-02', host: 'rips-bravo.ams', arch: 'x86_64 · 64c', gpu: null,      load: 0.91, mem: 0.77, jobs: 2, ping: 3,  ver: '1.14.2' },
    { id: 'wrk-03', host: 'rips-gamma.ams', arch: 'x86_64 · 32c', gpu: null,      load: 0.61, mem: 0.44, jobs: 1, ping: 5,  ver: '1.14.2' },
    { id: 'wrk-04', host: 'rips-delta.nyc', arch: 'x86_64 · 64c', gpu: null,      load: 0.88, mem: 0.69, jobs: 2, ping: 21, ver: '1.14.2' },
    { id: 'wrk-05', host: 'rips-echo.nyc',  arch: 'x86_64 · 32c', gpu: null,      load: 0.54, mem: 0.38, jobs: 1, ping: 22, ver: '1.14.1' },
    { id: 'wrk-06', host: 'rips-foxtrot.nyc', arch: 'x86_64 · 32c', gpu: null,    load: 0.12, mem: 0.21, jobs: 0, ping: 20, ver: '1.14.2' },
    { id: 'wrk-07', host: 'rips-golf.sfo',   arch: 'arm64 · 16c',  gpu: 'Metal · M3 Ultra', load: 0.96, mem: 0.82, jobs: 1, ping: 78, ver: '1.14.2' },
    { id: 'wrk-08', host: 'rips-hotel.sfo',  arch: 'arm64 · 16c',  gpu: 'Metal · M3 Max',   load: 0.83, mem: 0.71, jobs: 1, ping: 80, ver: '1.14.2' },
    { id: 'wrk-09', host: 'rips-india.sfo',  arch: 'x86_64 · 64c', gpu: 'Vulkan · RTX 6000', load: 0.41, mem: 0.31, jobs: 1, ping: 77, ver: '1.14.2' },
    { id: 'wrk-10', host: 'rips-juliet.sfo', arch: 'x86_64 · 64c', gpu: 'Vulkan · RTX 6000', load: 0,    mem: 0.08, jobs: 0, ping: 999, ver: '1.14.1', offline: true },
    { id: 'wrk-11', host: 'rips-kilo.ams',   arch: 'x86_64 · 32c', gpu: null,     load: 0.67, mem: 0.52, jobs: 1, ping: 4,  ver: '1.14.2' },
    { id: 'wrk-12', host: 'rips-lima.fra',   arch: 'x86_64 · 32c', gpu: null,     load: 0.23, mem: 0.19, jobs: 0, ping: 11, ver: '1.14.2' },
    { id: 'wrk-13', host: 'rips-mike.fra',   arch: 'x86_64 · 32c', gpu: null,     load: 0,    mem: 0.05, jobs: 0, ping: 999, ver: '1.14.0', offline: true },
    { id: 'wrk-14', host: 'rips-nov.ams',    arch: 'x86_64 · 32c', gpu: null,     load: 0.55, mem: 0.41, jobs: 1, ping: 4,  ver: '1.14.2' },
  ],
  phases: ['Setup', 'Premium', 'Charges', 'Assets', 'ALM', 'Valuation'],
  // Active job phase progress
  activePhase: {
    name: 'Asset roll-forward',
    index: 3,
    sub: 'MBS prepayment · 0.82 CPR · 4,281 / 6,400 loans',
    timings: [
      { name: 'Setup',    ms: 3212 },
      { name: 'Premium',  ms: 5874 },
      { name: 'Charges',  ms: 4120 },
      { name: 'Assets',   ms: 9104, running: true },
      { name: 'ALM',      ms: 0 },
      { name: 'Valuation',ms: 0 },
    ],
  },
  heat: scenarioMatrix(64, 60, 0),
  fan: fanPaths(120, 48, 1.0),
  pnlByBasis: [
    { basis: 'STAT', label: 'Statutory',      reserve: 412.8, av: 284.1, delta: 2.4,  spark: walk(36, 400, 0.015, 0.001) },
    { basis: 'GAAP', label: 'GAAP LDTI',      reserve: 388.2, av: 284.1, delta: -1.1, spark: walk(36, 380, 0.018, -0.001) },
    { basis: 'TAX',  label: 'IRC §7702',      reserve: 352.7, av: 284.1, delta: 0.3,  spark: walk(36, 350, 0.012, 0.0005) },
  ],
  events: [
    { t: '14:08:17.412', lvl: 'info',  src: 'J-4818', msg: 'phase 5 · reserve: 42/200 scenarios' },
    { t: '14:08:16.918', lvl: 'info',  src: 'J-4821', msg: 'asset roll: MBS 2,104/6,400 · CPR 0.82' },
    { t: '14:08:16.201', lvl: 'warn',  src: 'J-4821', msg: 'direction change · S41010 · m=287 · sign flip' },
    { t: '14:08:15.810', lvl: 'info',  src: 'wrk-07', msg: 'GPU queue drained · 0.34s idle' },
    { t: '14:08:15.222', lvl: 'info',  src: 'J-4820', msg: 'premium · 88.2k policies · $412.3M collected' },
    { t: '14:08:14.803', lvl: 'info',  src: 'J-4818', msg: 'phase 5 · reserve: 40/200 scenarios' },
    { t: '14:08:14.117', lvl: 'error', src: 'J-4816', msg: 'ALM diverged @ m=142 · cash residual 1.2M · aborting' },
    { t: '14:08:13.892', lvl: 'info',  src: 'wrk-02', msg: 'batch 44 dispatched · 128 scenarios · ETA 210s' },
    { t: '14:08:13.104', lvl: 'info',  src: 'J-4821', msg: 'asset roll: MBS 2,080/6,400' },
    { t: '14:08:12.611', lvl: 'info',  src: 'J-4820', msg: 'premium walk OK · all bases balanced' },
    { t: '14:08:12.008', lvl: 'info',  src: 'wrk-08', msg: 'metal pipeline recompiled · 0.18s' },
    { t: '14:08:11.550', lvl: 'warn',  src: 'J-4818', msg: 'scenario 7 · tail · AV < floor · LNG triggered' },
    { t: '14:08:11.001', lvl: 'info',  src: 'J-4821', msg: 'asset roll: MBS 2,056/6,400' },
  ],
  // Block month results for strip
  blockMonths: Array.from({ length: 48 }, (_, i) => ({
    m: i + 1,
    av: 280 + Math.sin(i / 6) * 8 + rand(-2, 2),
    mv: 275 + Math.sin(i / 6) * 7 + rand(-2, 2),
    cf: 10 - i * 0.05 + rand(-1.5, 1.5),
    policies: 88200 - i * 180 + Math.floor(rand(-40, 40)),
    sparkAv: walk(8, 280 + rand(-5, 5), 0.01, 0),
  })),
};

window.DATA = DATA;
