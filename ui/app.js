'use strict';

const MODELS = [
  { id: 'gemini-4-hydrogen-medium', short: 'Hydrogen' },
  { id: 'gemini-4-neon-medium', short: 'Neon' },
  { id: 'gpt-6-luna', short: 'Luna' },
  { id: 'claude-sonnet-5-5', short: 'Sonnet 5.5' },
  { id: 'claude-opus-5-5', short: 'Opus 5.5' },
  // LLM-free deterministic baselines (CONTROL with no model behind it)
  { id: 'no-llm-openalex-v1', short: 'No LLM (OpenAlex kw)', deterministic: true },
  // Stage 1 mechanisms applied to Sonnet 5.5's fixed CONTROL answers (CONTROL = those answers as-is)
  { id: 'stage1-sonnet-seeds-v1', short: 'Stage 1 (Sonnet seeds)' },
];

const state = {
  activeTab: 'questions',
  activeSubtab: 'ledger',
  model: 'gemini-4-hydrogen-medium',

  // Shared metadata
  benchmarks: [],
  theories: [],
  questions: [],

  // View 1: Leaderboard
  lbSigOnly: true,
  lbCertifiedOnly: false, // narrow runs and controls to the ones each benchmark's owner certified
  lbTopN: 'all',
  lbShowQuarantined: false,
  scorerOverrides: {}, // { [benchmark_id]: scorer_id }
  rankingCache: {},    // { [`${benchmark_id}::${scorer_id}::${model}`]: BenchmarkRanking }

  // Benchmarks & Controls filters
  bmFilter: { q: '', status: '', class: '', scorer: '', band: '', ctrl: '' },

  // View 1B: Dedicated Single-Benchmark View
  bvCategory: '',
  bvBenchmarkId: '',
  bvTheoryFilter: '', // optional theory_id filter (e.g. 'TH-052'); '' = all theories
  bvXAxis: 'tokens', // 'tokens' | 'agent_time_s'
  bvYScale: 'linear', // 'linear' | 'log'
  bvRenderSeq: 0, // only the newest Benchmark View render may paint (a slower, older response is dropped)

  // View 2: Benchmarks & Controls
  selectedBenchmarkId: null,

  // Scorers tab
  selectedScorerId: null,
  scorersData: [],
  scModel: null,

  // View 3: Theories & Coverage
  selectedTheoryId: null,

  // View 4B: Raw Runs Ledger
  runsQuestionId: '',
  runsScope: 'all', // 'all' | 'planned' | 'completed'
  runsBenchmarkId: '',
  runsArm: '',
  runsStatus: '',
  runsIncludeFailed: true,
  selectedRunId: null,
  runOutcomesFilter: 'all', // 'all' | 'failed' | 'passed'
  runsRenderSeq: 0,

  // Applying a URL (page load, Back/Forward): nothing writes the address bar back while it runs.
  routing: 0,

  // Live SSE
  sseEvents: [],
  sseEventCount: 0,
  sseRefreshTimer: null,
  sseRefreshInFlight: false,
  sseRefreshPending: false,
  sseWasDisconnected: false,

  // Questions tab view held in the URL: ?question=Q4 shows that one card, ?search=text filters the cards.
  qFocus: '',
  qSearch: '',

  // Collapsible Research Questions (persisted in localStorage)
  collapsedQuestions: (() => {
    try {
      const saved = JSON.parse(localStorage.getItem('tc_collapsed_questions') || '[]');
      return new Set(Array.isArray(saved) ? saved : []);
    } catch {
      return new Set();
    }
  })(),
};

function saveCollapsedQuestions() {
  try {
    localStorage.setItem('tc_collapsed_questions', JSON.stringify([...state.collapsedQuestions]));
  } catch {
    // ignore storage errors
  }
}

// --- Utilities ---

function esc(val) {
  if (val === null || val === undefined) return '';
  return String(val)
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');
}

function fmtNum(v, digits = 4) {
  if (v === null || v === undefined || Number.isNaN(Number(v))) return '—';
  return Number(v).toFixed(digits);
}

function fmtSigned(v, digits = 4) {
  if (v === null || v === undefined || Number.isNaN(Number(v))) return '—';
  const n = Number(v);
  const sign = n > 0 ? '+' : '';
  return `${sign}${n.toFixed(digits)}`;
}

function fmtTokens(n) {
  if (n === null || n === undefined) return '—';
  const num = Number(n);
  if (num >= 1_000_000) return `${(num / 1_000_000).toFixed(2)}M`;
  if (num >= 1_000) return `${(num / 1_000).toFixed(1)}k`;
  return String(num);
}

function fmtTime(sec) {
  if (sec === null || sec === undefined || Number.isNaN(Number(sec))) return '—';
  const s = Number(sec);
  if (s >= 60) {
    const mins = Math.floor(s / 60);
    const rem = Math.round(s % 60);
    return `${mins}m ${rem}s`;
  }
  return `${s.toFixed(1)}s`;
}

function fmtIsoShort(iso) {
  if (!iso) return '—';
  try {
    const d = new Date(iso);
    if (Number.isNaN(d.getTime())) return iso;
    return d.toISOString().replace('T', ' ').slice(0, 19);
  } catch {
    return iso;
  }
}

function statusClass(status) {
  const s = (status || '').toLowerCase();
  const known = new Set([
    'active', 'ok', 'accepted', 'passed',
    'quarantined', 'failed', 'rejected', 'timeout', 'invalid', 'error',
    'saturated', 'running', 'testing', 'retired', 'superseded',
  ]);
  return known.has(s) ? `status-${s}` : 'status-default';
}

function verdictPillHtml(verdict, compact = false, customTip = null) {
  if (verdict === 'SIGNIFICANT_GAIN') {
    return `<span class="verdict-pill verdict-gain" data-tip="${esc(customTip || 'SIGNIFICANT_GAIN: 90% confidence interval is strictly better than CONTROL (L > 0).')}">${compact ? 'GAIN' : 'SIGNIFICANT_GAIN'}</span>`;
  }
  if (verdict === 'SIGNIFICANT_HARM') {
    return `<span class="verdict-pill verdict-harm" data-tip="${esc(customTip || 'SIGNIFICANT_HARM: 90% confidence interval is strictly worse than CONTROL (U < 0).')}">${compact ? 'HARM' : 'SIGNIFICANT_HARM'}</span>`;
  }
  if (verdict === 'NOISE') {
    return `<span class="verdict-pill verdict-noise" data-tip="${esc(customTip || 'NOISE: 90% confidence interval straddles 0 — cannot separate this theory from CONTROL run-to-run variance yet.')}">${compact ? 'NOISE' : 'NOISE'}</span>`;
  }
  return `<span class="verdict-pill verdict-needs" data-tip="${esc(customTip || 'NEEDS_RUNS: Fewer than 2 valid runs in either CONTROL or this theory — collect at least N≥2 runs to evaluate.')}">NEEDS_RUNS</span>`;
}

function cvBadgeHtml(band, cvLabel) {
  const tips = {
    low: 'CV (Coefficient of Variation = SD / |mean| × 100%). Low (<5%): tight, repeatable CONTROL baseline — small real improvements stand out quickly.',
    moderate: 'CV (Coefficient of Variation = SD / |mean| × 100%). Moderate (5–15%): noticeable run-to-run jitter — needs N=3–5 replicates.',
    high: 'CV (Coefficient of Variation = SD / |mean| × 100%). High (>15%): noisy or bimodal CONTROL baseline — needs more runs or a large lift to clear noise.',
    missing: 'No valid CONTROL baseline runs recorded yet for this model.',
  };
  const tip = tips[band] || tips.low;
  if (band === 'missing') {
    return `<span class="cv-badge cv-missing" data-tip="${esc(tip)}">missing</span>`;
  }
  return `<span class="cv-badge cv-${esc(band)}" data-tip="${esc(tip)}">CV ${esc(cvLabel)}</span>`;
}

async function apiGet(path) {
  const res = await fetch(path, { cache: 'no-store', headers: { Accept: 'application/json' } });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) {
    // The v2 server's error envelope is {error: {code, kind, message}}; older routes answer {error: "text"}.
    const msg = data.error && typeof data.error === 'object' ? data.error.message : data.error;
    const err = new Error(msg || `GET ${path} failed (${res.status})`);
    err.status = res.status;
    throw err;
  }
  return data;
}

// GET /api/v1/runs pages: {runs, total, limit, offset, next} of at most 500 runs in the compact field set
// unless fields= asks for more. The viewer's run lists want every matching run, so this walks the pages with next.
// `fields` is explicit: 'all', or a comma-separated list.
async function fetchAllRuns(filters = {}, fields = 'all') {
  const runs = [];
  let offset = 0;
  for (;;) {
    const params = new URLSearchParams();
    for (const [k, v] of Object.entries(filters)) {
      if (v !== undefined && v !== null && v !== '') params.set(k, v);
    }
    params.set('fields', fields);
    params.set('limit', '500');
    params.set('offset', String(offset));
    const page = await apiGet(`/api/v1/runs?${params.toString()}`);
    runs.push(...(page.runs || []));
    const next = page.next;
    if (typeof next !== 'number' || next <= offset) return { runs, total: page.total ?? runs.length };
    offset = next;
  }
}

// Notes half typed on open plan decisions, by question/decision: the queue is drawn again whenever its plan changes.
const planDecisionNotes = new Map();
function keepPlanDecisionNote(input) {
  planDecisionNotes.set(input.dataset.planDecisionNote, input.value);
}

// Answers a plan decision with the option of the button pressed, and the person's note when they wrote one. A refusal is
// shown beside the buttons.
async function answerPlanDecision(btn) {
  const { planAnswerQ: qid, planAnswerId: did, planAnswerKey: key } = btn.dataset;
  const msgEl = btn.closest('.plan-decision-actions')?.querySelector('[data-plan-decision-msg]');
  const note = btn.closest('.plan-decision-card')?.querySelector('[data-plan-decision-note]')?.value.trim();
  if (msgEl) msgEl.textContent = '';
  btn.disabled = true;
  try {
    await apiPost(`/api/v1/questions/${encodeURIComponent(qid)}/plan/decisions/${encodeURIComponent(did)}/answer`, { answer_key: key, ...(note ? { answer_note: note } : {}) });
    planDecisionNotes.delete(`${qid}/${did}`);
    await renderRunsLedgerView();
  } catch (err) {
    if (msgEl) msgEl.textContent = err.message;
    btn.disabled = false;
  }
}

async function apiPost(path, body) {
  const res = await fetch(path, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
    body: JSON.stringify(body),
  });
  const data = await res.json().catch(() => ({}));
  if (data.ok === false) throw new Error(`${data.code}: ${data.reason}`);
  if (!res.ok) {
    throw new Error(data.error?.message || data.error || `POST ${path} failed (${res.status})`);
  }
  return data;
}

// --- On-the-Fly Non-Parametric Distribution Math & Scaled Histograms ---

function medianOf(vals) {
  if (!vals || vals.length === 0) return null;
  const s = [...vals].sort((a, b) => a - b);
  const m = Math.floor(s.length / 2);
  return s.length % 2 === 1 ? s[m] : 0.5 * (s[m - 1] + s[m]);
}

function fmtCompactNum(v) {
  if (v === null || v === undefined || Number.isNaN(Number(v))) return '—';
  const n = Number(v);
  const a = Math.abs(n);
  if (a >= 1000) return `${(n / 1000).toFixed(1)}k`;
  if (a >= 100) return n.toFixed(0);
  if (a >= 10) return n.toFixed(1);
  return n.toFixed(3);
}

/**
 * Leaderboard "N · median" cell. Voided (invalidated) runs are not failures and are not counted here.
 * Min and max are two plain numbers shown only from n=2; at n=1 they would just repeat the median.
 */
function leaderboardNCellHtml(n, median, vals) {
  const v = (vals || []).filter((x) => Number.isFinite(x));
  const med = median !== null && median !== undefined && Number.isFinite(median) ? median : null;
  const lines = [`<div>n=${Number(n) || 0}</div>`];
  if (med !== null) lines.push(`<div class="muted" style="font-size:11px;">median ${fmtCompactNum(med)}</div>`);
  if (v.length >= 2) {
    lines.push(`<div class="muted" style="font-size:11px;">min ${fmtCompactNum(Math.min(...v))} · max ${fmtCompactNum(Math.max(...v))}</div>`);
  }
  return `<td class="num">${lines.join('')}</td>`;
}

/** Leaderboard divergence cell: p and Cliff's delta only when computable (both arms n>=2), otherwise an empty cell. */
function leaderboardDivergenceCellHtml(dist) {
  if (!dist || dist.pValue === null || dist.pValue === undefined || dist.cliffsDelta === null || dist.cliffsDelta === undefined) {
    return '<td class="num"></td>';
  }
  const isDiffDist = dist.pValue <= 0.10 + 1e-9;
  const cls = isDiffDist ? (dist.cliffsDelta > 0 ? 'pos' : 'neg') : 'muted';
  const pStr = `p=${dist.pValue < 0.001 ? '<0.001' : dist.pValue.toFixed(2)}`;
  const tip = `Mann-Whitney U two-sided p=${dist.pValue.toFixed(4)} (chance samples came from same distribution as CONTROL). Cliff's delta=${fmtSigned(dist.cliffsDelta, 2)} (-1 to +1 dominance; +1 = every treatment run beat every control run).`;
  return `<td class="num" data-tip="${esc(tip)}"><div class="${cls}">${pStr} · Cliff's δ=${fmtSigned(dist.cliffsDelta, 2)}</div><div class="muted" style="font-size:11px;">${isDiffDist ? 'Different dist' : 'Overlaps ctrl'}</div></td>`;
}

/**
 * Exact two-sample Mann-Whitney U + Cliff's delta + KS D computed on the fly from raw sample arrays.
 * Answers: "Are we sampling from a different distribution than CONTROL?"
 */
function compareDistributions(ctrlVals, armVals, direction = 'higher') {
  const c = (ctrlVals || []).filter((x) => Number.isFinite(x));
  const t = (armVals || []).filter((x) => Number.isFinite(x));
  const n1 = t.length;
  const n2 = c.length;
  if (n1 === 0 || n2 === 0) {
    return { cliffsDelta: null, pValue: null, ksD: null };
  }

  let wins = 0;
  let ties = 0;
  for (const tv of t) {
    for (const cv of c) {
      if (tv > cv) wins += 1;
      else if (tv === cv) ties += 1;
    }
  }
  const uRaw = wins + 0.5 * ties;
  const totalPairs = n1 * n2;
  const rawDelta = (2 * uRaw) / totalPairs - 1;
  const cliffsDelta = direction === 'lower' ? -rawDelta : rawDelta;

  const allPts = [...new Set([...c, ...t])].sort((a, b) => a - b);
  let ksD = 0;
  for (const x of allPts) {
    const fc = c.filter((v) => v <= x).length / n2;
    const ft = t.filter((v) => v <= x).length / n1;
    ksD = Math.max(ksD, Math.abs(ft - fc));
  }

  let pValue = null;
  if (n1 >= 2 && n2 >= 2) {
    const N = n1 + n2;
    if (N <= 18) {
      const combined = [...t, ...c];
      const sorted = [...combined].sort((a, b) => a - b);
      const ranks = combined.map((val) => {
        const first = sorted.indexOf(val) + 1;
        const last = sorted.lastIndexOf(val) + 1;
        return 0.5 * (first + last);
      });
      const obsRankSum = ranks.slice(0, n1).reduce((a, b) => a + b, 0);
      const meanRankSum = (n1 * (N + 1)) / 2;
      const obsDist = Math.abs(obsRankSum - meanRankSum) - 1e-9;

      let totalComb = 0;
      let extreme = 0;
      function choose(start, k, sum) {
        if (k === 0) {
          totalComb += 1;
          if (Math.abs(sum - meanRankSum) >= obsDist) extreme += 1;
          return;
        }
        for (let i = start; i <= N - k; i++) {
          choose(i + 1, k - 1, sum + ranks[i]);
        }
      }
      choose(0, n1, 0);
      pValue = totalComb > 0 ? extreme / totalComb : 1.0;
    } else {
      const meanU = totalPairs / 2;
      const sdU = Math.sqrt((n1 * n2 * (N + 1)) / 12);
      const z = sdU > 0 ? Math.max(0, Math.abs(uRaw - meanU) - 0.5) / sdU : 0;
      const a1 = 0.254829592, a2 = -0.284496736, a3 = 1.421413741, a4 = -1.453152027, a5 = 1.061405429, p = 0.3275911;
      const x = z / Math.SQRT2;
      const k = 1 / (1 + p * x);
      const erfc = (((((a5 * k + a4) * k + a3) * k + a2) * k + a1) * k) * Math.exp(-x * x);
      pValue = Math.min(1, Math.max(0, erfc));
    }
  }

  return { cliffsDelta, pValue, ksD };
}

/**
 * Shared-scale inline SVG histogram comparable across all rows of a benchmark.
 */
function renderScaledHistogramSvg(values, scaleMin, scaleMax, ctrlMedian, color, nFailed = 0, width = 200) {
  const height = 34;
  const padX = 6;
  const padTop = 4;
  const padBot = 5;
  const innerW = width - padX * 2;
  const innerH = height - padTop - padBot;
  const numBins = 16;

  const vals = (values || []).filter((x) => Number.isFinite(x));
  if (vals.length === 0) {
    return `<svg class="whisker-svg" width="${width}" height="${height}" viewBox="0 0 ${width} ${height}">
      <line x1="${padX}" y1="${height - padBot}" x2="${width - padX}" y2="${height - padBot}" stroke="#223047" stroke-width="1"/>
      <text x="${width / 2}" y="${height / 2 + 2}" fill="#607491" font-size="10" text-anchor="middle">no samples</text>
    </svg>`;
  }

  const span = scaleMax - scaleMin;
  const safeMin = span > 1e-9 ? scaleMin : scaleMin - 0.5;
  const safeSpan = span > 1e-9 ? span : 1.0;

  const bins = new Array(numBins).fill(0);
  for (const v of vals) {
    let idx = Math.floor(((v - safeMin) / safeSpan) * numBins);
    if (idx < 0) idx = 0;
    if (idx >= numBins) idx = numBins - 1;
    bins[idx] += 1;
  }
  const maxBin = Math.max(1, ...bins);
  const binW = innerW / numBins;

  const barsSvg = bins
    .map((cnt, i) => {
      if (cnt === 0) return '';
      const h = Math.max(4, (cnt / maxBin) * innerH);
      const x = padX + i * binW + 0.75;
      const y = height - padBot - h;
      const w = Math.max(2, binW - 1.5);
      return `<rect x="${x.toFixed(1)}" y="${y.toFixed(1)}" width="${w.toFixed(1)}" height="${h.toFixed(1)}" rx="1.5" fill="${color}" fill-opacity="0.72" stroke="${color}" stroke-width="0.75"/>`;
    })
    .join('');

  let ctrlRefSvg = '';
  if (ctrlMedian !== null && ctrlMedian !== undefined && Number.isFinite(ctrlMedian)) {
    const cx = padX + ((ctrlMedian - safeMin) / safeSpan) * innerW;
    const clampedCx = Math.max(padX, Math.min(width - padX, cx));
    ctrlRefSvg = `<line x1="${clampedCx.toFixed(1)}" y1="1" x2="${clampedCx.toFixed(1)}" y2="${height - 1}" stroke="#94a3b8" stroke-dasharray="2,2" stroke-width="1.2" opacity="0.75"/>`;
  }

  const tip = `n=${vals.length}${nFailed > 0 ? ` (+${nFailed} fail)` : ''} · range=[${fmtCompactNum(vals[0])} – ${fmtCompactNum(vals[vals.length - 1])}] · samples=[${vals.map((v) => fmtCompactNum(v)).join(', ')}]`;

  return `<svg class="whisker-svg" width="${width}" height="${height}" viewBox="0 0 ${width} ${height}" role="img" aria-label="${esc(tip)}">
    <title>${esc(tip)}</title>
    <line x1="${padX}" y1="${height - padBot}" x2="${width - padX}" y2="${height - padBot}" stroke="#223047" stroke-width="1"/>
    ${ctrlRefSvg}
    ${barsSvg}
  </svg>`;
}

// --- Shared Metadata Loader ---

async function loadMetadata() {
  const [benchRes, theoryRes, qRes] = await Promise.all([
    apiGet('/api/v1/benchmarks'),
    apiGet('/api/v1/theories'),
    apiGet('/api/v1/questions').catch(() => ({ questions: [] })),
  ]);
  state.benchmarks = benchRes.benchmarks || [];
  state.theories = theoryRes.theories || [];
  state.questions = qRes.questions || [];
  populateFilterSelects();
}

// A benchmark whose build is unfinished says so: "active" alone reads as ready to use, so it gives way to that.
function benchStatusHtml(b) {
  const status = `<span class="status-pill ${statusClass(b.status)}">${esc(b.status)}</span>`;
  if (!b.still_being_built) return status;
  const building = `<span class="status-pill status-testing" title="${esc(b.still_being_built)}">still being built</span>`;
  return b.status === 'active' ? building : status + building;
}

function formatCategoryLabel(cat) {
  if (!cat) return 'Uncategorized';
  const labels = {
    continuous_opt: 'Continuous Opt',
    literature_discovery: 'Literature Discovery',
    oracle_conformance: 'Oracle Conformance',
    spec_fidelity: 'Spec Fidelity',
  };
  if (labels[cat]) return labels[cat];
  return String(cat).replace(/_/g, ' ').replace(/\b\w/g, (c) => c.toUpperCase());
}

function populateLocalModelSelects() {
  const sels = document.querySelectorAll?.('.local-model-select') || [];
  const optsHtml = MODELS.map((m) => `<option value="${esc(m.id)}">${esc(m.id)}</option>`).join('');
  for (const sel of sels) {
    sel.innerHTML = optsHtml;
  }
  ensureModelOption(state.model);
}

function populateBvBenchmarkSelect(preserveCurrent = true) {
  const catSel = document.getElementById('bv-category-select');
  const bvSel = document.getElementById('bv-benchmark-select');
  if (!bvSel) return;

  const allBenches = state.benchmarks || [];
  const cats = [...new Set(allBenches.map((b) => b.type || 'uncategorized'))].sort();
  if (catSel) {
    const counts = {};
    for (const b of allBenches) {
      const c = b.type || 'uncategorized';
      counts[c] = (counts[c] || 0) + 1;
    }
    catSel.innerHTML =
      `<option value="">All Categories (${allBenches.length})</option>` +
      cats.map((c) => `<option value="${esc(c)}">${esc(formatCategoryLabel(c))} (${counts[c]})</option>`).join('');
    if (state.bvCategory && !cats.includes(state.bvCategory)) state.bvCategory = '';
    catSel.value = state.bvCategory;
  }

  const filtered = state.bvCategory
    ? allBenches.filter((b) => (b.type || 'uncategorized') === state.bvCategory)
    : allBenches;
  const sorted = [...filtered].sort((a, b) => {
    const aAct = a.status === 'active' ? 0 : 1;
    const bAct = b.status === 'active' ? 0 : 1;
    if (aAct !== bAct) return aAct - bAct;
    return a.benchmark_id.localeCompare(b.benchmark_id);
  });

  const prevBv = preserveCurrent ? (state.bvBenchmarkId || bvSel.value) : '';
  bvSel.innerHTML = sorted
    .map((b) => {
      const tag = b.status && b.status !== 'active' ? ` [${b.status}]` : '';
      return `<option value="${esc(b.benchmark_id)}">${esc(b.benchmark_id)} (${esc(b.version)})${esc(tag)}</option>`;
    })
    .join('');

  const prevInFiltered = Boolean(prevBv) && sorted.some((b) => b.benchmark_id === prevBv);
  const prevKnownAnywhere = Boolean(prevBv) && allBenches.some((b) => b.benchmark_id === prevBv);
  if (prevInFiltered) {
    bvSel.value = prevBv;
  } else if (sorted.some((b) => b.benchmark_id === 'frontier-spec-ab')) {
    bvSel.value = 'frontier-spec-ab';
  } else if (sorted.length > 0) {
    bvSel.value = sorted[0].benchmark_id;
  }
  // A benchmark a link named that the ledger does not have stays named, so the view can say "no such benchmark".
  if (!(state.bvBenchmarkId && !prevKnownAnywhere)) state.bvBenchmarkId = bvSel.value;
}

function populateFilterSelects() {
  populateLocalModelSelects();
  populateBvBenchmarkSelect(true);

  // Runs Question Select
  const runsQSel = document.getElementById('runs-question');
  if (runsQSel) {
    const prevRunsQ = state.runsQuestionId;
    runsQSel.innerHTML =
      `<option value="">All Questions</option>` +
      (state.questions || [])
        .map((q) => `<option value="${esc(q.question_id)}">${esc(q.question_id)}${q.title ? ` — ${esc(q.title.slice(0, 48))}` : ''}</option>`)
        .join('');
    runsQSel.value = prevRunsQ;
  }

  // Runs Benchmark Select
  const runsBenchSel = document.getElementById('runs-benchmark-select');
  const prevRunsBench = state.runsBenchmarkId;
  runsBenchSel.innerHTML =
    `<option value="">All Benchmarks</option>` +
    state.benchmarks
      .map((b) => `<option value="${esc(b.benchmark_id)}">${esc(b.benchmark_id)}</option>`)
      .join('');
  runsBenchSel.value = prevRunsBench;

  // Runs Arm Select
  const runsArmSel = document.getElementById('runs-arm-select');
  const prevRunsArm = state.runsArm;
  runsArmSel.innerHTML =
    `<option value="">All Arms</option>` +
    `<option value="CONTROL">CONTROL</option>` +
    state.theories
      .map((t) => `<option value="${esc(t.theory_id)}">${esc(t.theory_id)}</option>`)
      .join('');
  runsArmSel.value = prevRunsArm;
}

// --- View 1: Leaderboard ---

// The Questions view's pooled logit lift of one question (lead order, per-theory pooled lift and studies), computed by the
// ledger so the view and question_answer agree. Follows the certified-only toggle like the rankings.
async function fetchQuestionPooledLift(questionId) {
  const certifiedOnly = state.lbCertifiedOnly === true;
  return apiGet(`/api/v1/questions/${encodeURIComponent(questionId)}/pooled-lift${certifiedOnly ? '?certified_only=true' : ''}`);
}

// Where each theory of a question stands (GET /api/v1/questions/{id}): its rank, its standing, how many of the
// question's benchmarks it was tested on, and what to run next. The ledger works all of this out.
async function fetchQuestion(questionId) {
  const certifiedOnly = state.lbCertifiedOnly === true;
  return apiGet(`/api/v1/questions/${encodeURIComponent(questionId)}${certifiedOnly ? '?certified_only=true' : ''}`);
}

const STANDING_CLASS = {
  Established: 'standing-established',
  'Promising lead': 'standing-promising',
  Mixed: 'standing-mixed',
  'No effect': 'standing-none',
  Harmful: 'standing-harmful',
  'Needs runs': 'standing-needs',
};

// A theory's row in the ledger's answer. A linked theory with no run on the question's benchmarks has none there: it needs
// runs on all of them. Null when the answer has no standings (the read failed, or an older ledger).
function theoryStanding(question, theoryId) {
  if (!question || !Array.isArray(question.theories) || !Array.isArray(question.baselines)) return null;
  const row = question.theories.find((t) => t.theory_id === theoryId);
  if (row) return row.standing && row.coverage ? row : null;
  const ids = question.baselines.map((b) => b.benchmark_id);
  const model = question.baselines[0] && question.baselines[0].model;
  return {
    theory_id: theoryId,
    standing: 'Needs runs',
    standing_reason: `No runs${model ? ` on ${model}` : ''} on this question's benchmarks yet.`,
    coverage: { tested: 0, of: ids.length, untested_on: ids },
    next_step: null,
  };
}

// The standing cell of a theory row: the standing, how much of the question it was tested on, and where to run it next.
// The whole next step is in the expanded part (standingDetailHtml).
function standingHtml(t) {
  const { tested, of, untested_on: untested = [] } = t.coverage;
  const coverTip = untested.length ? `Not tested on: ${untested.join(', ')}` : 'Tested on every benchmark of the question';
  const next = t.next_step && untested.length
    ? `<span class="standing-next" title="${esc(t.next_step)}">Next: ${esc(untested[0])}</span>`
    : '';
  return `<div class="q-standing"><span class="standing-pill ${STANDING_CLASS[t.standing] || 'standing-needs'}" title="${esc(t.standing_reason || '')}">${esc(t.standing)}</span>
    <span class="standing-cover" title="${esc(coverTip)}">Tested on ${tested} of ${of}</span>${next}</div>`;
}

// pooledHtml is empty for a theory the pooled lift does not know.
function standingDetailHtml(t, pooledHtml) {
  const line = (label, html) => `<div><dt>${label}</dt><dd>${html}</dd></div>`;
  return `<dl class="q-standing-detail">
    ${line('Standing', `${esc(t.standing)}. ${esc(t.standing_reason || '')}`)}
    ${t.next_step ? line('Next step', esc(t.next_step)) : ''}
    ${pooledHtml ? line('Pooled verdict', pooledHtml) : ''}
  </dl>`;
}

async function fetchBenchmarkRanking(benchId, scorerId, model) {
  const certifiedOnly = state.lbCertifiedOnly === true;
  const key = `${benchId}::${scorerId}::${model}${certifiedOnly ? '::certified' : ''}`;
  const body = { scorer_id: scorerId, model };
  if (certifiedOnly) body.certified_only = true;
  const data = await apiPost(`/api/v1/benchmarks/${encodeURIComponent(benchId)}/score`, body);
  state.rankingCache[key] = data;
  return data;
}

// Certification. Every run counts by default; a leaderboard row says how many of its runs the benchmark's owner
// certified and who reproduced the theory, and a baseline with uncertified controls is flagged.
function certifiedRunsHtml(row) {
  const c = Number(row && row.certified_runs) || 0;
  const n = row && row.n_treatment !== null && row.n_treatment !== undefined ? Number(row.n_treatment) : null;
  const cls = c === 0 ? 'cert-none' : n !== null && c < n ? 'cert-part' : 'cert-all';
  const label = n !== null ? `${c} of ${n} runs certified` : `${c} certified`;
  const title = c === 0 ? 'No run of this theory is certified yet; it still ranks' : 'Runs the benchmark owner certified';
  return `<span class="cert-pill ${cls}" title="${esc(title)}">${esc(label)}</span>`;
}

// A person the ledger knows: a readable name (the display name recorded from their sign-in, else the user id) with
// the user id on hover. Empty when nobody is on record (a single-user ledger records no owner or submitter).
function personHtml(id, name, label = '') {
  if (!id) return '';
  const lead = label ? `<span class="person-label">${esc(label)}</span> ` : '';
  return `<span class="person-chip" title="${esc(id)}">${lead}${esc(name || id)}</span>`;
}

// The submitter line of a run's tooltip (a score point or a run): name and, when it differs, the id.
function submitterTip(r) {
  if (!r || !r.submitted_by) return '';
  const name = r.submitted_by_name || r.submitted_by;
  return `\nSubmitted by: ${name}${name !== r.submitted_by ? ` (${r.submitted_by})` : ''}`;
}

// A name for a user id from a list of {id, name} (a leaderboard row's submitters); the id when it is not there.
function nameFrom(people, id) {
  const p = (Array.isArray(people) ? people : []).find((x) => x && x.id === id);
  return (p && p.name) || id;
}

// Who submitted a leaderboard row's runs.
function submittersHtml(list) {
  const people = Array.isArray(list) ? list.filter((p) => p && p.id) : [];
  if (people.length === 0) return '';
  return `<span class="submitters-line"><span class="person-label">submitted by</span> ${people.map((p) => personHtml(p.id, p.name)).join(' ')}</span>`;
}

function reproducedByHtml(list, submitters) {
  const who = Array.isArray(list) ? list.filter(Boolean) : [];
  if (who.length === 0) return '';
  const names = who.map((id) => {
    const name = nameFrom(submitters, id);
    return name === id ? esc(id) : `<span title="${esc(id)}">${esc(name)}</span>`;
  });
  return `<span class="repro-pill" title="Runs of this theory submitted by someone other than its author">reproduced by ${names.join(', ')}</span>`;
}

function uncertifiedControlsHtml(ids, controlN) {
  const list = Array.isArray(ids) ? ids : [];
  if (list.length === 0) return '';
  const of = controlN !== null && controlN !== undefined ? ` of ${controlN}` : '';
  return `<span class="cert-pill cert-none" title="Uncertified controls count in the baseline: ${esc(list.join(', '))}">${list.length}${of} controls uncertified</span>`;
}

function uncertifiedBadgeHtml(k) {
  return k > 0 ? `<span class="cert-pill cert-none" title="Controls the benchmark owner has not certified; they count in the baseline">+${k} uncertified</span>` : '';
}

// Controls: one benchmark across models, in one call (GET /benchmarks/{id}/controls: {benchmark_id, version, scorer_id, models:[...]}).
async function fetchBenchmarkControls(benchId, opts = {}) {
  const qs = [];
  if (opts.model) qs.push(`model=${encodeURIComponent(opts.model)}`);
  if (opts.certifiedOnly) qs.push('certified_only=true');
  return apiGet(`/api/v1/benchmarks/${encodeURIComponent(benchId)}/controls${qs.length ? '?' + qs.join('&') : ''}`);
}

// One model's control stats from a summary, shaped like a stats row (benchmark_id carried on it); null when the model is absent.
function controlsForModel(summary, model) {
  const row = ((summary && summary.models) || []).find((m) => m.model === model);
  return row ? { ...row, benchmark_id: summary.benchmark_id } : null;
}

// Every model's controls on one benchmark, with how many of each model's controls are uncertified: the summary
// over all controls minus the summary over the certified ones.
async function fetchBenchmarkControlsByModel(benchId, certifiedOnly) {
  const all = await fetchBenchmarkControls(benchId, { certifiedOnly });
  const cert = certifiedOnly ? all : await fetchBenchmarkControls(benchId, { certifiedOnly: true }).catch(() => null);
  const out = {};
  for (const m of all.models || []) {
    const certN = cert ? ((cert.models || []).find((x) => x.model === m.model) || {}).n_ok || 0 : m.n_ok;
    out[m.model] = { ...m, benchmark_id: all.benchmark_id, n_uncertified: Math.max(0, (m.n_ok || 0) - certN) };
  }
  return out;
}

async function renderLeaderboard() {
  const container = document.getElementById('leaderboard-cards');
  const metaEl = document.getElementById('lb-summary-meta');
  container.innerHTML = `<div class="empty-state">Loading leaderboard for <code>${esc(state.model)}</code>…</div>`;

  try {
    const visibleBenchmarks = state.benchmarks.filter((b) =>
      state.lbShowQuarantined ? true : b.status === 'active'
    );

    if (visibleBenchmarks.length === 0) {
      metaEl.textContent = '0 benchmarks';
      container.innerHTML = `<div class="empty-state">No benchmarks match the current filter.</div>`;
      return;
    }

    const [rankings, ctrlRes] = await Promise.all([
      Promise.all(
        visibleBenchmarks.map(async (b) => {
          const chosenScorer = state.scorerOverrides[b.benchmark_id] || b.official_scorer;
          try {
            const r = await fetchBenchmarkRanking(b.benchmark_id, chosenScorer, state.model);
            return { bench: b, ranking: r, error: null };
          } catch (err) {
            return { bench: b, ranking: null, error: err.message };
          }
        })
      ),
      Promise.all(
        visibleBenchmarks.map((b) =>
          fetchBenchmarkControls(b.benchmark_id, { model: state.model, certifiedOnly: state.lbCertifiedOnly })
            .then((d) => controlsForModel(d, state.model))
            .catch(() => null)
        )
      ),
    ]);

    const ctrlByBench = {};
    visibleBenchmarks.forEach((b, i) => {
      if (ctrlRes[i]) ctrlByBench[b.benchmark_id] = ctrlRes[i];
    });

    // Sort benchmark cards: benchmarks with matching theories first (most matches first),
    // then benchmarks with any scored theories, then empty/unrun benchmarks at the bottom.
    const matchCountOf = (entry) => {
      const all = (entry.ranking && entry.ranking.rankings) || [];
      if (state.lbSigOnly) {
        return all.filter((r) => r.verdict === 'SIGNIFICANT_GAIN').length;
      }
      return all.length;
    };
    const totalScoredOf = (entry) => ((entry.ranking && entry.ranking.rankings) || []).length;

    rankings.sort((a, b) => {
      const ma = matchCountOf(a);
      const mb = matchCountOf(b);
      if (mb !== ma) return mb - ma;
      const ta = totalScoredOf(a);
      const tb = totalScoredOf(b);
      if (tb !== ta) return tb - ta;
      return a.bench.benchmark_id.localeCompare(b.bench.benchmark_id);
    });

    metaEl.textContent = `${visibleBenchmarks.length} benchmark${visibleBenchmarks.length === 1 ? '' : 's'} · ${state.model}`;
    container.innerHTML = rankings
      .map(({ bench, ranking, error }) => buildLeaderboardCardHtml(bench, ranking, error, ctrlByBench[bench.benchmark_id] || null))
      .join('');
  } catch (err) {
    container.innerHTML = `<div class="error-banner">${esc(err.message)}</div>`;
  }
}

function buildLeaderboardCardHtml(bench, ranking, error, ctrlStat = null, opts = {}) {
  const showAll = Boolean(opts.showAll);
  const chosenScorer = state.scorerOverrides[bench.benchmark_id] || bench.official_scorer;
  const scorers = bench.scorers || [];
  const scorerOpts = scorers.length > 0
    ? scorers
        .map(
          (s) =>
            `<option value="${esc(s.scorer_id)}" ${s.scorer_id === chosenScorer ? 'selected' : ''}>${esc(s.scorer_id)}${s.scorer_id === bench.official_scorer ? ' ★' : ''}</option>`
        )
        .join('')
    : `<option value="${esc(bench.official_scorer)}" selected>${esc(bench.official_scorer)} ★</option>`;

  const isPreview = ranking ? !ranking.is_official_scorer : chosenScorer !== bench.official_scorer;
  const dirLabel = ranking
    ? ranking.direction === 'lower'
      ? '↓ lower is better'
      : '↑ higher is better'
    : '';
  const ctrlN = ranking ? ranking.control_n : 0;
  const ctrlVals = (ranking && ranking.control_values) || (ctrlStat && ctrlStat.values) || [];
  const ctrlMed = ranking && ranking.control_median !== null && ranking.control_median !== undefined
    ? ranking.control_median
    : medianOf(ctrlVals);
  const ctrlMedText = ctrlMed !== null ? fmtCompactNum(ctrlMed) : '—';

  let bodyHtml = '';
  if (error) {
    bodyHtml = `<div class="empty-state">Failed to score: ${esc(error)}</div>`;
  } else if (!ranking || !ranking.rankings || ranking.rankings.length === 0) {
    bodyHtml = `<div class="empty-state">No scored theory runs for <code>${esc(state.model)}</code> on <code>${esc(bench.version)}</code>.</div>`;
  } else {
    let rows = ranking.rankings;
    if (!showAll && state.lbSigOnly) {
      rows = rows.filter((r) => r.verdict === 'SIGNIFICANT_GAIN');
    }
    if (!showAll && state.lbTopN !== 'all') {
      rows = rows.slice(0, Number(state.lbTopN));
    }

    if (rows.length === 0) {
      bodyHtml = `<div class="empty-state">No theories match the active filter (${state.lbSigOnly ? 'Significant Gains Only' : 'All'}). Uncheck "Significant Gains Only" to see all ${ranking.rankings.length} theories.</div>`;
    } else {
      const allVals = [...ctrlVals];
      for (const r of rows) {
        if (Array.isArray(r.treatment_values)) allVals.push(...r.treatment_values);
      }
      const scaleMin = allVals.length > 0 ? Math.min(...allVals) : 0;
      const scaleMax = allVals.length > 0 ? Math.max(...allVals) : 1;

      const ctrlMin = ctrlVals.length > 0 ? Math.min(...ctrlVals) : null;
      const ctrlMax = ctrlVals.length > 0 ? Math.max(...ctrlVals) : null;
      const ctrlRangeText = ctrlMin !== null ? `[${fmtCompactNum(ctrlMin)} – ${fmtCompactNum(ctrlMax)}]` : '—';
      const ctrlTokText = ctrlStat && ctrlStat.median_tokens ? `${fmtTokens(ctrlStat.median_tokens)} (1.00×)` : '1.00×';
      const ctrlTimeText = ctrlStat && ctrlStat.median_agent_time_s ? fmtTime(ctrlStat.median_agent_time_s) : '—';

      const ctrlRowHtml = `<tr style="background:rgba(148,163,184,0.08);font-weight:600;">
        <td class="num muted">—</td>
        <td>
          <div class="theory-cell">
            <span class="theory-id">[CONTROL]</span>
            <span class="theory-name">Baseline</span>
          </div>
        </td>
        <td>
          ${renderScaledHistogramSvg(ctrlVals, scaleMin, scaleMax, ctrlMed, '#94a3b8', 0)}
          <div class="num muted" style="display:flex;justify-content:space-between;width:200px;font-size:10px;margin-top:1px;">
            <span>${fmtCompactNum(scaleMin)}</span>
            <span>shared axis</span>
            <span>${fmtCompactNum(scaleMax)}</span>
          </div>
        </td>
        <td class="num">
          <div>n=${ctrlN}</div>
          <div class="muted" style="font-size:11px;">${ctrlRangeText}</div>
          ${uncertifiedControlsHtml(ranking.uncertified_controls, ctrlN)}
        </td>
        <td class="num muted">
          <div>Reference</div>
          <div style="font-size:11px;">δ = 0.00</div>
        </td>
        <td><span class="mini-chip">CONTROL</span></td>
        <td class="num num-col">${ctrlTokText}</td>
        <td class="num num-col">${ctrlTimeText}</td>
        <td class="num-col muted">—</td>
      </tr>`;

      const trHtml = ctrlRowHtml + rows
        .map((r) => {
          const vals = r.treatment_values || [];

          const dist = compareDistributions(ctrlVals, vals, ranking.direction);
          const barColor =
            r.verdict === 'SIGNIFICANT_GAIN'
              ? '#22c55e'
              : r.verdict === 'SIGNIFICANT_HARM'
                ? '#f87171'
                : r.verdict === 'NOISE'
                  ? '#f59e0b'
                  : '#64748b';

          const nCell = leaderboardNCellHtml(r.n_treatment, r.treatment_median, vals);
          const divCell = leaderboardDivergenceCellHtml(dist);

          const tokRatio =
            r.token_ratio !== null && r.token_ratio !== undefined
              ? `${Number(r.token_ratio).toFixed(2)}×`
              : '—';

          return `<tr>
            <td class="num muted">${r.rank}</td>
            <td>
              <div class="theory-cell" style="cursor:pointer;" data-open-theory-flyover="${esc(r.theory_id)}" title="Click to open full theory card &amp; logs">
                <span class="theory-id">${esc(r.theory_id)} <span style="font-size:11px;opacity:0.7;">↗</span></span>
                <span class="theory-name">${esc(r.name)}</span>
                <span class="cert-line">${certifiedRunsHtml(r)} ${reproducedByHtml(r.reproduced_by, r.submitters)}</span>
                ${submittersHtml(r.submitters)}
              </div>
            </td>
            <td>${renderScaledHistogramSvg(vals, scaleMin, scaleMax, ctrlMed, barColor, 0)}</td>
            ${nCell}
            ${divCell}
            <td>${verdictPillHtml(r.verdict)}</td>
            <td class="num num-col">${tokRatio}</td>
            <td class="num num-col">${fmtTime(r.mean_agent_time_s)}</td>
          </tr>`;
        })
        .join('');

      bodyHtml = `<div class="table-scroll">
        <table class="data-table">
          <thead>
            <tr>
              <th>#</th>
              <th>Theory</th>
              <th><span class="th-help" data-help="16-bin histogram sharing the exact same [${fmtCompactNum(scaleMin)} → ${fmtCompactNum(scaleMax)}] X-axis and offset across every row. Dashed line = CONTROL center.">Histogram (${fmtCompactNum(scaleMin)} → ${fmtCompactNum(scaleMax)})</span></th>
              <th><span class="th-help" data-help="Number of valid runs and their median. Voided (invalidated) runs are not counted. Min and max appear only from n=2.">N · median</span></th>
              <th><span class="th-help" data-help="Mann-Whitney U two-sided p-value (p ≤ 0.10 = ≥90% confident different distribution from CONTROL) and Cliff's delta (-1 to +1; +1.00 = every treatment run beat every control run). Blank until both arms have at least 2 runs.">Divergence (p · Cliff's δ)</span></th>
              <th><span class="th-help" data-help="Statistical CI90 verdict vs CONTROL: SIGNIFICANT_GAIN, SIGNIFICANT_HARM, NOISE, or NEEDS_RUNS.">Verdict</span></th>
              <th class="num-col"><span class="th-help" data-help="Token cost relative to CONTROL (1.00× = same as control).">Tokens</span></th>
              <th class="num-col"><span class="th-help" data-help="Wall-clock agent run time.">Agent Time</span></th>
            </tr>
          </thead>
          <tbody>${trHtml}</tbody>
        </table>
      </div>`;
    }
  }

  return `<article class="bench-card" data-bench-card="${esc(bench.benchmark_id)}">
    <div class="bench-card-header">
      <div class="bench-title-group">
        <span class="bench-id" ${showAll ? '' : `style="cursor:pointer;text-decoration:underline dotted;" data-open-benchmark-view="${esc(bench.benchmark_id)}" title="Open dedicated Benchmark View with Score vs. Cost scatter plot"`}>${esc(bench.benchmark_id)}${showAll ? '' : ' <span style="font-size:11px;opacity:0.7;">↗</span>'}</span>
        <span class="mini-chip">${esc(bench.version)}</span>
        ${benchStatusHtml(bench)}
        <span class="mini-chip">${esc(bench.type)}</span>
        ${dirLabel ? `<span class="dir-pill">${esc(dirLabel)}</span>` : ''}
        ${personHtml(bench.owner, bench.owner_name, 'owner')}
      </div>
      <div class="bench-controls-group">
        <span class="ctrl-baseline-pill">
          <span>[CONTROL]</span>
          <strong>n=${ctrlN}</strong>
          ${ranking && !ranking.certified_only ? uncertifiedControlsHtml(ranking.uncertified_controls, ctrlN) : ''}
          ${ctrlStat && (ctrlStat.median_tokens || ctrlStat.median_agent_time_s) ? `<span class="muted" title="median per control run">· per run ~ ${[ctrlStat.median_tokens ? fmtTokens(ctrlStat.median_tokens) + ' tok' : '', ctrlStat.median_agent_time_s ? fmtTime(ctrlStat.median_agent_time_s) : ''].filter(Boolean).join(' · ')}</span>` : ''}
        </span>
        <span class="scorer-control">
          <label for="scorer-sel-${esc(bench.benchmark_id)}">Scorer</label>
          <select id="scorer-sel-${esc(bench.benchmark_id)}" data-scorer-bench="${esc(bench.benchmark_id)}">${scorerOpts}</select>
          ${scorerLinkHtml(chosenScorer, 'how it is scored ↗')}
        </span>
        ${isPreview ? `<span class="preview-badge">Previewing ${esc(chosenScorer)}</span>` : ''}
      </div>
    </div>
    ${bench.description ? `<div style="padding:8px 16px;font-size:12.5px;color:var(--text-muted);border-bottom:1px solid var(--border-subtle);background:rgba(11,15,23,0.3);line-height:1.45;">${esc(bench.description)}</div>` : ''}
    ${bodyHtml}
  </article>`;
}

function renderProgressRangeBarSvg(values, ctrlMed, color, width = 180) {
  const height = 22;
  const padX = 4;
  const barY = 5;
  const barH = 12;
  const innerW = width - padX * 2;
  const vals = (values || []).filter((x) => Number.isFinite(x)).map((x) => Math.max(0, Math.min(1, x)));
  if (vals.length === 0) {
    return `<svg width="${width}" height="${height}" viewBox="0 0 ${width} ${height}" style="display:block;">
      <rect x="${padX}" y="${barY}" width="${innerW}" height="${barH}" rx="4" fill="#1e293b"/>
    </svg>`;
  }
  const minV = Math.min(...vals);
  const maxV = Math.max(...vals);
  const medV = medianOf(vals);
  const xOf = (v) => padX + v * innerW;

  const minW = Math.max(0, minV * innerW);
  const spanX = xOf(minV);
  const spanW = Math.max(0, (maxV - minV) * innerW);

  let ctrlSvg = '';
  if (ctrlMed !== null && ctrlMed !== undefined && Number.isFinite(ctrlMed)) {
    const cx = xOf(Math.max(0, Math.min(1, ctrlMed)));
    ctrlSvg = `<line x1="${cx.toFixed(1)}" y1="1" x2="${cx.toFixed(1)}" y2="${height - 1}" stroke="#e2e8f0" stroke-dasharray="2,2" stroke-width="1.3" opacity="0.85"/>`;
  }

  const tip = `Saturation progress: ${(minV * 100).toFixed(1)}% – ${(maxV * 100).toFixed(1)}% (median ${(medV * 100).toFixed(1)}%, n=${vals.length})${ctrlMed !== null && ctrlMed !== undefined ? ` · CONTROL ${(ctrlMed * 100).toFixed(1)}%` : ''}`;

  return `<svg width="${width}" height="${height}" viewBox="0 0 ${width} ${height}" style="display:block;" role="img" aria-label="${esc(tip)}">
    <title>${esc(tip)}</title>
    <rect x="${padX}" y="${barY}" width="${innerW}" height="${barH}" rx="4" fill="#1e293b" stroke="#29384f" stroke-width="0.75"/>
    ${minW > 0.5 ? `<rect x="${padX}" y="${barY}" width="${minW.toFixed(1)}" height="${barH}" rx="4" fill="${color}" fill-opacity="0.85"/>` : ''}
    ${spanW > 0.5 ? `<rect x="${spanX.toFixed(1)}" y="${barY}" width="${spanW.toFixed(1)}" height="${barH}" rx="2" fill="${color}" fill-opacity="0.32" stroke="${color}" stroke-width="1" stroke-dasharray="2,1"/>` : ''}
    ${ctrlSvg}
  </svg>`;
}

// --- Questions tab: one-card links and the text filter ---
// The view lives in the query string, so a link reproduces it and a reload keeps it: ?question=Q4 opens that one
// question card, ?search=text filters the cards. A one-card link carries no search.

function questionRouteFromUrl(href) {
  const u = new URL(href, 'http://localhost/');
  return { question: (u.searchParams.get('question') || '').trim(), search: u.searchParams.get('search') || '' };
}

// The absolute URL of a questions view, built on the current page's URL (other query parameters kept, hash dropped).
function questionsUrl({ question = '', search = '' } = {}, href) {
  const u = new URL(href);
  u.searchParams.delete('question');
  u.searchParams.delete('search');
  if (question) u.searchParams.set('question', question);
  else if (search) u.searchParams.set('search', search);
  u.hash = '';
  return u.toString();
}

function questionLink(qid, href) {
  return questionsUrl({ question: qid }, href);
}

// Case-insensitive match of the filter text on the question's id, title and question text.
function questionMatches(q, text) {
  const t = String(text || '').trim().toLowerCase();
  if (!t) return true;
  return [q.question_id, q.title, q.question].some((v) => v !== null && v !== undefined && String(v).toLowerCase().includes(t));
}

// The question a one-card link names: the exact id, else the id ignoring case; null when there is none.
function findQuestion(questions, qid) {
  const list = questions || [];
  return list.find((q) => q.question_id === qid)
    || list.find((q) => String(q.question_id).toLowerCase() === String(qid).toLowerCase())
    || null;
}

function questionsCountText(shown, total, search) {
  const noun = total === 1 ? 'question' : 'questions';
  return String(search || '').trim() ? `${shown} of ${total} ${noun}` : `${total} ${noun}`;
}

function noSuchQuestionHtml(qid) {
  return `<div class="empty-state">No such question: <code>${esc(qid)}</code>. <a href="?" data-q-show-all>Show all questions</a></div>`;
}

// The page URL, or '' outside a browser (the .cjs fixtures run app.js without one).
function currentHref() {
  return typeof location !== 'undefined' && location && location.href ? location.href : '';
}

// --- Shareable URLs for every tab ---
// Each tab and what it shows live in the query string, the same convention as the question links, so a link
// reproduces the view, a reload keeps it, and Back/Forward step through it:
//   ?question=Q4 | ?search=text                       Questions, the default tab (no tab= needed)
//   ?tab=leaderboard&model=M
//   ?tab=benchmark&model=M&benchmark=B[&theory=TH][&scorer=S][&x=agent_time_s][&y=log]   Benchmark View (theory = filter)
//   ?tab=benchmarks&model=M[&benchmark=B]             Benchmarks & Controls, with B's detail open
//   ?tab=theories&model=M[&theory=TH]                 Theories, with TH's card open
//   ?tab=scorers&model=M[&scorer=S]
//   ?tab=runs&model=M[&benchmark=B][&arm=A][&status=S][&run=R]
// model is the global MODEL selector. A theory card opened on another tab (not Benchmark View, where theory= is the
// filter) is kept as theory= too. Parameters that are not ours survive.
const TABS = ['questions', 'leaderboard', 'benchmark', 'benchmarks', 'theories', 'scorers', 'runs', 'tokens'];
const ROUTE_KEYS = ['tab', 'model', 'question', 'search', 'benchmark', 'theory', 'scorer', 'x', 'y', 'arm', 'status', 'scope', 'run'];
const DEFAULT_MODEL = MODELS[0].id;

// The view a URL names. Unknown tab -> questions; every other key is '' when absent.
function routeFromUrl(href) {
  const u = new URL(href, 'http://localhost/');
  const route = {};
  for (const k of ROUTE_KEYS) route[k] = k === 'search' ? u.searchParams.get(k) || '' : (u.searchParams.get(k) || '').trim();
  if (!TABS.includes(route.tab)) route.tab = 'questions';
  return route;
}

// The absolute URL of a route on the current page's URL (our keys rewritten, other parameters kept, hash dropped).
function appUrl(route, href) {
  const u = new URL(href);
  for (const k of ROUTE_KEYS) u.searchParams.delete(k);
  const r = route || {};
  if (r.tab && r.tab !== 'questions' && TABS.includes(r.tab)) u.searchParams.set('tab', r.tab);
  for (const k of ROUTE_KEYS.slice(1)) {
    if (k === 'search' && r.question) continue; // a one-card link carries no search
    const v = r[k];
    if (v !== undefined && v !== null && v !== '') u.searchParams.set(k, String(v));
  }
  u.hash = '';
  return u.toString();
}

// The Benchmark View's own route (also its copy link).
function benchmarkViewRoute() {
  return {
    tab: 'benchmark',
    model: state.model,
    benchmark: state.bvBenchmarkId,
    theory: state.bvTheoryFilter,
    scorer: state.scorerOverrides[state.bvBenchmarkId] || '',
    x: state.bvXAxis !== 'tokens' ? state.bvXAxis : '',
    y: state.bvYScale !== 'linear' ? state.bvYScale : '',
  };
}

// The route of what is on screen now.
function routeFromState() {
  const tab = state.activeTab;
  if (tab === 'benchmark') return benchmarkViewRoute();
  const route = { tab };
  // Questions are across all models: the model is only named there when it is not the default.
  if (tab !== 'questions' || state.model !== DEFAULT_MODEL) route.model = state.model;
  if (tab === 'questions') {
    route.question = state.qFocus;
    route.search = state.qFocus ? '' : state.qSearch;
  } else if (tab === 'benchmarks') {
    route.benchmark = state.selectedBenchmarkId || '';
  } else if (tab === 'scorers') {
    route.scorer = state.selectedScorerId || '';
  } else if (tab === 'runs') {
    route.question = state.runsQuestionId;
    route.benchmark = state.runsBenchmarkId;
    route.arm = state.runsArm;
    route.status = state.runsStatus;
    if (state.runsScope && state.runsScope !== 'all') route.scope = state.runsScope;
    route.run = state.selectedRunId || '';
  }
  if (state.selectedTheoryId) route.theory = state.selectedTheoryId;
  return route;
}

// Writes what is on screen into the address bar: push for a move (a tab, a selection), replace while typing a filter.
// Quiet while a URL is being applied, so loading a link or going Back never adds a history entry.
function syncUrl(push = false) {
  if (state.routing) return;
  const href = currentHref();
  if (!href || typeof history === 'undefined') return;
  const next = appUrl(routeFromState(), href);
  if (next === href) return;
  if (push) history.pushState(null, '', next);
  else history.replaceState(null, '', next);
}

// The Questions tab's name for it.
function syncQuestionsUrl(push = false) {
  syncUrl(push);
}

// An absolute link to a route, for a copy-link button ('' where there is no URL support, as in some .cjs fixtures).
function entityLink(route) {
  if (typeof URL === 'undefined') return '';
  return appUrl(route, currentHref() || 'http://localhost/');
}

function copyLinkButtonHtml(url, what) {
  if (!url) return '';
  return `<button type="button" class="ghost-btn q-copy-link" data-copy-link="${esc(url)}" title="Copy a link to this ${esc(what)}">Copy link</button>`;
}

// The entity a link names: the exact id, else the id ignoring case; null when there is none.
function findById(list, key, id) {
  const all = list || [];
  return all.find((x) => x[key] === id) || all.find((x) => String(x[key]).toLowerCase() === String(id).toLowerCase()) || null;
}

function noSuchHtml(kind, id, hint = '') {
  return `<div class="empty-state">No such ${esc(kind)}: <code>${esc(id)}</code>.${hint ? ' ' + esc(hint) : ''}</div>`;
}

// Keep every local model selector (and optional global stub in tests) synced to the active model.
function ensureModelOption(model) {
  if (!model) return;
  const targets = [];
  const globalSel = document.getElementById('global-model-select');
  if (globalSel) targets.push(globalSel);
  for (const id of ['lb-model-select', 'bv-model-select', 'runs-model-select']) {
    const el = document.getElementById(id);
    if (el) targets.push(el);
  }
  const known = MODELS.some((m) => m.id === model);
  for (const sel of targets) {
    const opts = sel.options ? [...sel.options] : [];
    if (sel.options && !opts.some((o) => o.value === model)) {
      sel.insertAdjacentHTML?.('beforeend', `<option value="${esc(model)}">${esc(model)}${known ? '' : ' (not in the model list)'}</option>`);
    }
    sel.value = model;
  }
}

function setSelectValue(id, value) {
  const sel = document.getElementById(id);
  if (sel) sel.value = value;
}

// Runs fn with URL writes off for its synchronous part only: a slow render after it must not swallow the URL
// writes of clicks the user makes meanwhile.
function quietly(fn) {
  state.routing += 1;
  try {
    return fn();
  } finally {
    state.routing -= 1;
  }
}

// Shows the view a URL names: the tab, the model and the selection. Used on load and on Back/Forward.
async function applyRoute(route) {
  {
    if (route.model) {
      state.model = route.model;
      ensureModelOption(route.model);
    }
    state.qFocus = route.tab === 'questions' ? route.question : '';
    state.qSearch = route.tab === 'questions' && !route.question ? route.search : '';
    if (route.tab === 'benchmark') {
      if (route.benchmark) state.bvBenchmarkId = route.benchmark;
      state.bvTheoryFilter = route.theory;
      if (route.scorer && state.bvBenchmarkId) state.scorerOverrides[state.bvBenchmarkId] = route.scorer;
      state.bvXAxis = route.x === 'agent_time_s' ? 'agent_time_s' : 'tokens';
      state.bvYScale = route.y === 'log' ? 'log' : 'linear';
      setSelectValue('bv-x-axis', state.bvXAxis);
      setSelectValue('bv-y-scale', state.bvYScale);
    } else if (route.tab === 'runs') {
      state.runsQuestionId = route.question || '';
      state.runsBenchmarkId = route.benchmark;
      state.runsArm = route.arm;
      state.runsStatus = route.status;
      state.runsScope = ['all', 'planned', 'completed'].includes(route.scope) ? route.scope : 'all';
      setSelectValue('runs-question', state.runsQuestionId);
      setSelectValue('runs-benchmark-select', state.runsBenchmarkId);
      setSelectValue('runs-arm-select', state.runsArm);
      setSelectValue('runs-status-select', state.runsStatus);
      setSelectValue('runs-scope', state.runsScope);
    } else if (route.tab === 'scorers') {
      state.selectedScorerId = route.scorer || null;
    }
    await quietly(() => switchTab(route.tab));
    if (route.tab === 'benchmarks' && route.benchmark) {
      state.selectedBenchmarkId = route.benchmark;
      await renderBenchmarkDetailPane(route.benchmark);
      syncFlyoverBackdrop();
    }
    if (route.tab === 'runs' && route.run) {
      state.selectedRunId = route.run;
      await renderRunOutcomesPane(route.run);
      syncFlyoverBackdrop();
    }
    if (route.tab !== 'benchmark' && route.theory) await quietly(() => openTheoryFlyover(route.theory));
  }
}

// Back and Forward show the view the URL names.
async function onPopState() {
  await applyRoute(routeFromUrl(currentHref()));
}

// A flyover the user closed leaves the URL.
function dismissFlyovers() {
  closeAllDetailFlyovers();
  syncUrl(true);
}

// Shows the cards that match the filter and the "N of M questions" count; the filter bar is hidden on a one-card view.
function applyQuestionSearch() {
  const bar = document.getElementById('q-filters');
  const input = document.getElementById('q-f-text');
  const count = document.getElementById('q-f-count');
  const none = document.getElementById('q-f-none');
  const setHidden = (node, hide) => node && node.classList[hide ? 'add' : 'remove']('hidden');
  setHidden(bar, Boolean(state.qFocus));
  if (input && input.value !== state.qSearch) input.value = state.qSearch;
  if (state.qFocus) return;
  const questions = state.questions || [];
  const matched = new Set(questions.filter((q) => questionMatches(q, state.qSearch)).map((q) => q.question_id));
  document.querySelectorAll('#questions-list [data-question-card]').forEach((card) => {
    setHidden(card, !matched.has(card.dataset.questionCard));
  });
  if (count) count.textContent = questionsCountText(matched.size, questions.length, state.qSearch);
  setHidden(none, !(questions.length > 0 && matched.size === 0));
}

async function openQuestion(qid) {
  state.qFocus = qid || '';
  if (state.activeTab !== 'questions') {
    await switchTab('questions');
    syncQuestionsUrl(true);
    return;
  }
  syncQuestionsUrl(true);
  await renderQuestionsView();
}

// The opening of a question card: its header (id, title, status, benchmark count, owner, BEST bar, copy link) and the full question text.
// The text sits outside the foldable body, so a folded card still shows what the question asks.
function questionCardHeadHtml(q, { isCollapsed = false, nBenches = 0, bestHeaderHtml = '', baselineChipHtml = '', planLinkHtml = '' } = {}) {
  return `<article class="bench-card${isCollapsed ? ' question-collapsed' : ''}" data-question-card="${esc(q.question_id)}">
          <div class="bench-card-header" data-toggle-question="${esc(q.question_id)}" style="cursor:pointer;" title="${isCollapsed ? 'Click to expand question' : 'Click to fold question'}">
            <div class="bench-title-group">
              <span class="q-chevron" style="display:inline-block;width:14px;color:var(--text-muted);font-size:13px;user-select:none;">${isCollapsed ? '▸' : '▾'}</span>
              <a class="bench-id q-open-link" href="?question=${encodeURIComponent(q.question_id)}" data-open-question="${esc(q.question_id)}" title="Show only this question">${esc(q.question_id)}</a>
              <span style="font-weight:650;font-size:14.5px;">${esc(q.title)}</span>
              <span class="status-pill ${statusClass(q.status)}">${esc(q.status)}</span>
              <span class="mini-chip">${nBenches} benchmark${nBenches === 1 ? '' : 's'}</span>
              ${baselineChipHtml}
              ${personHtml(q.owner, q.owner_name, 'owner')}
              <button type="button" class="ghost-btn q-copy-link" data-copy-question-link="${esc(q.question_id)}" title="Copy a link to this question">Copy link</button>
              ${planLinkHtml}
            </div>
            <div class="bench-controls-group">
              ${bestHeaderHtml}
            </div>
          </div>
          ${q.question ? `<div class="question-text">${esc(q.question)}</div>` : ''}`;
}

// The benchmark links of a question card sit below the fold: first thing in the expandable body, under the question
// text, so a folded card keeps a quiet header. Each chip opens that benchmark in Benchmark View.
function questionBenchmarksHtml(benchChips) {
  if (!benchChips) return '';
  return `<div class="q-benchmarks"><span class="q-benchmarks-label">Benchmarks</span>${benchChips}</div>`;
}

// A question's theory row leads with the method's title (the id is the tooltip and heads the expanded part), then its
// links: the paper (the theory's reference_url, its citation as the tooltip) and the code (the latest treatment run's
// code_ref, linked to that commit at its path: the ledger's url, e.g. github.com/<repo>/tree/<commit>/<path>, so code in
// a monorepo opens its own folder). A link that has no target is left out.
const httpUrl = (u) => (typeof u === 'string' && /^https?:\/\//i.test(u.trim()) ? u.trim() : '');
function theoryLinksHtml(theory, code) {
  const link = (href, label, tip) =>
    `<a class="q-link" href="${esc(href)}" target="_blank" rel="noopener noreferrer" title="${esc(tip)}" onclick="event.stopPropagation()">${label} ↗</a>`;
  const parts = [];
  const paper = httpUrl(theory && theory.reference_url);
  if (paper) parts.push(link(paper, 'Paper', (theory.reference_citation || paper)));
  const codeUrl = httpUrl(code && code.url);
  if (codeUrl) parts.push(link(codeUrl, 'Code', `${code.repo || ''}@${code.commit || ''}${code.path ? ` ${code.path}` : ''}`));
  return parts.length ? `<span class="q-theory-links">${parts.join('')}</span>` : '';
}

// The expanded part of a theory row opens with its id and the models it ran on (below the fold, not under its name).
function rowModelsHtml(label, modelIds, chipHtml) {
  const chips = modelIds.map(chipHtml).join('');
  return `<div class="q-row-models"><span class="theory-id">${esc(label)}</span>${chips}</div>`;
}

// The newest ok run with code, per theory (and the controls), from run rows {theory_id, arm, created_at, code_ref}.
// A run's code_ref without a link (a host the ledger does not know) is not a link target and is skipped.
function latestCodeRefs(runs) {
  const byTheory = {};
  let control = null;
  const newer = (a, b) => !b || String(a.created_at) > String(b.created_at);
  for (const r of runs || []) {
    const c = r.code_ref;
    if (!c || !c.url) continue;
    const entry = { repo: c.repo, commit: c.commit, path: c.path || null, url: c.url, created_at: r.created_at };
    if (r.arm === 'CONTROL' || !r.theory_id) {
      if (newer(entry, control)) control = entry;
    } else if (newer(entry, byTheory[r.theory_id])) {
      byTheory[r.theory_id] = entry;
    }
  }
  return { byTheory, control };
}

// One read of every run's code for the Questions view, kept a minute (a failed read just means no Code links).
async function loadRunCode() {
  if (state.runCode && Date.now() - state.runCode.at < 60000) return state.runCode;
  let found = { byTheory: {}, control: null };
  try {
    const { runs } = await fetchAllRuns({ status: 'ok' }, 'run_id,theory_id,arm,created_at,code_ref');
    found = latestCodeRefs(runs);
  } catch (_e) { /* no Code links this time */ }
  state.runCode = { ...found, at: Date.now() };
  return state.runCode;
}

// --- View 1A: Research Questions (Normalized Log-Gap 0-100 Progress) ---

function quantileOf(xs, q) {
  if (!xs || xs.length === 0) return 0;
  const s = [...xs].sort((a, b) => a - b);
  const pos = q * (s.length - 1);
  const lo = Math.floor(pos);
  const hi = Math.ceil(pos);
  return s[lo] + (s[hi] - s[lo]) * (pos - lo);
}

// Non-parametric Epanechnikov KDE on [0, 1] (zero Gaussian assumptions).
function empiricalKde01(values, gridN = 56) {
  if (!values || values.length === 0) return [];
  const s = [...values].sort((a, b) => a - b);
  const iqr = quantileOf(s, 0.75) - quantileOf(s, 0.25);
  const range = s[s.length - 1] - s[0];
  const bw = Math.max(0.018, Math.min(0.08, (iqr > 0 ? iqr * 0.75 : range * 0.35) || 0.025));
  const lo = Math.max(0, s[0] - bw);
  const hi = Math.min(1, s[s.length - 1] + bw);
  const pts = [];
  let maxD = 0;
  for (let i = 0; i <= gridN; i++) {
    const x = lo + (hi - lo) * (i / gridN);
    let d = 0;
    for (const v of s) {
      const u = (x - v) / bw;
      if (Math.abs(u) < 1) d += 0.75 * (1 - u * u);
    }
    if (d > maxD) maxD = d;
    pts.push([x, d]);
  }
  return pts.map(([x, d]) => [x, maxD > 0 ? d / maxD : 0]);
}

function splitViolinConfidenceStyle(verdict, pVal) {
  const p = pVal !== null && pVal !== undefined && Number.isFinite(pVal) ? pVal : 0.5;
  const conf = Math.max(0, Math.min(1, -Math.log10(Math.max(p, 1e-4)) / 3));
  if (verdict === 'SIGNIFICANT_GAIN') return { color: '#22c55e', opacity: 0.35 + 0.45 * conf };
  if (verdict === 'SIGNIFICANT_HARM') return { color: '#ef4444', opacity: 0.35 + 0.45 * conf };
  if (verdict === 'NEEDS_RUNS') return { color: '#64748b', opacity: 0.24 };
  return { color: '#f59e0b', opacity: 0.18 + 0.14 * conf };
}

// Compute tightest shared (maxLeft, maxRight) span around CONTROL median so every row in a group
// stays CONTROL-aligned on the same vertical line with zero wasted dead space.
function controlAlignedSpan(ctrlMeds) {
  const valid = (ctrlMeds || []).filter((v) => Number.isFinite(v)).map((v) => Math.max(0, Math.min(1, v)));
  if (valid.length === 0) return { maxLeft: 0.5, maxRight: 0.5 };
  const pad = 0.04;
  const maxLeft = Math.min(1.04, Math.max(...valid) + pad);
  const maxRight = Math.min(1.04, Math.max(...valid.map((v) => 1 - v)) + pad);
  return { maxLeft, maxRight };
}

// Control-aligned compact split violin: top half = treatment/experiments, bottom half = CONTROL.
// Every bar is 0..100% slid horizontally so CONTROL median lands on the shared vertical line.
function renderControlAlignedSplitViolinSvg(ctrlVals, trVals, trColor, trOpacity, W = 520, height = 44, span = null) {
  const midY = height / 2;
  const maxAmp = height * 0.44;
  const ctrlMed = ctrlVals.length > 0 ? medianOf(ctrlVals) : 0.5;
  const effSpan = span && Number.isFinite(span.maxLeft) && Number.isFinite(span.maxRight)
    ? span
    : controlAlignedSpan([ctrlMed]);
  const totalSpan = Math.max(0.2, effSpan.maxLeft + effSpan.maxRight);
  const ctrlFrac = effSpan.maxLeft / totalSpan;
  const toX = (v) => W * (ctrlFrac + (Math.max(0, Math.min(1, v)) - ctrlMed) / totalSpan);
  const x0 = toX(0);
  const x1 = toX(1);
  const xCtrl = W * ctrlFrac;

  let svg = `<svg style="display:block;width:100%;overflow:visible;" viewBox="0 0 ${W} ${height}" height="${height}">`;
  const stepPx = (0.25 / totalSpan) * W;
  for (const gx of [xCtrl - 2 * stepPx, xCtrl - stepPx, xCtrl + stepPx, xCtrl + 2 * stepPx, xCtrl + 3 * stepPx]) {
    if (gx > 4 && gx < W - 4) {
      svg += `<line x1="${gx.toFixed(1)}" y1="0" x2="${gx.toFixed(1)}" y2="${height}" stroke="rgba(148,163,184,0.12)" stroke-dasharray="2,3" />`;
    }
  }
  svg += `<rect x="${x0.toFixed(1)}" y="3" width="${Math.max(1, x1 - x0).toFixed(1)}" height="${height - 6}" rx="4" fill="rgba(15,23,42,0.55)" stroke="rgba(148,163,184,0.28)" stroke-width="1" />`;
  svg += `<rect x="${x0.toFixed(1)}" y="3.5" width="${Math.max(0, xCtrl - x0).toFixed(1)}" height="${height - 7}" rx="3" fill="rgba(100,116,139,0.14)" />`;
  svg += `<line x1="${x0.toFixed(1)}" y1="${midY}" x2="${x1.toFixed(1)}" y2="${midY}" stroke="rgba(148,163,184,0.18)" stroke-width="0.75" />`;

  // TOP HALF: Treatment / All-experiments empirical distribution
  if (trVals && trVals.length > 0) {
    const pts = empiricalKde01(trVals);
    if (pts.length > 1) {
      const topPts = pts.map(([v, d]) => `${toX(v).toFixed(1)},${(midY - d * maxAmp).toFixed(1)}`).join(' ');
      svg += `<polygon points="${toX(pts[0][0]).toFixed(1)},${midY} ${topPts} ${toX(pts[pts.length - 1][0]).toFixed(1)},${midY}" fill="${trColor}" fill-opacity="${trOpacity.toFixed(2)}" stroke="${trColor}" stroke-opacity="${Math.min(1, trOpacity + 0.3).toFixed(2)}" stroke-width="1" />`;
    }
    if (trVals.length >= 2) {
      const q25 = toX(quantileOf(trVals, 0.25));
      const q75 = toX(quantileOf(trVals, 0.75));
      const tMed = toX(medianOf(trVals));
      svg += `<line x1="${q25.toFixed(1)}" y1="${midY - 3.5}" x2="${q75.toFixed(1)}" y2="${midY - 3.5}" stroke="${trColor}" stroke-width="2.2" stroke-linecap="round" />`;
      svg += `<circle cx="${tMed.toFixed(1)}" cy="${midY - 3.5}" r="2.5" fill="#ffffff" stroke="${trColor}" stroke-width="1.3" />`;
    }
    trVals.forEach((v, i) => {
      const jy = midY - 3.5 - ((i * 5) % 6) * 1.05;
      svg += `<circle cx="${toX(v).toFixed(1)}" cy="${jy.toFixed(1)}" r="1.6" fill="${trColor}" fill-opacity="${Math.min(0.95, trOpacity + 0.25).toFixed(2)}" />`;
    });
  }

  // BOTTOM HALF: CONTROL empirical distribution
  if (ctrlVals && ctrlVals.length > 0) {
    const pts = empiricalKde01(ctrlVals);
    if (pts.length > 1) {
      const botPts = pts.map(([v, d]) => `${toX(v).toFixed(1)},${(midY + d * maxAmp).toFixed(1)}`).join(' ');
      svg += `<polygon points="${toX(pts[0][0]).toFixed(1)},${midY} ${botPts} ${toX(pts[pts.length - 1][0]).toFixed(1)},${midY}" fill="#94a3b8" fill-opacity="0.38" stroke="#cbd5e1" stroke-opacity="0.65" stroke-width="0.9" />`;
    }
    if (ctrlVals.length >= 2) {
      const q25 = toX(quantileOf(ctrlVals, 0.25));
      const q75 = toX(quantileOf(ctrlVals, 0.75));
      svg += `<line x1="${q25.toFixed(1)}" y1="${midY + 3.5}" x2="${q75.toFixed(1)}" y2="${midY + 3.5}" stroke="#e2e8f0" stroke-width="2" stroke-linecap="round" opacity="0.7" />`;
    }
    ctrlVals.forEach((v, i) => {
      const jy = midY + 3 + ((i * 7) % 6) * 1.05;
      svg += `<circle cx="${toX(v).toFixed(1)}" cy="${jy.toFixed(1)}" r="1.5" fill="#cbd5e1" fill-opacity="0.65" />`;
    });
  }

  svg += `<line x1="${xCtrl}" y1="0" x2="${xCtrl}" y2="${height}" stroke="#f8fafc" stroke-width="1.6" stroke-opacity="0.9" />`;
  svg += `</svg>`;
  return svg;
}

// Compact empirical KDE violin + individual run dots on a shared [lo, hi] scale for Benchmarks & Controls.
function renderControlDistributionViolinSvg(vals, lo, hi, color, failedN = 0, W = 190, H = 30) {
  const clean = (vals || []).filter((v) => Number.isFinite(v));
  if (clean.length === 0) return '<span class="muted">—</span>';
  const span = hi > lo ? hi - lo : Math.max(Math.abs(lo) * 0.1, 1);
  const padX = 8;
  const innerW = W - 2 * padX;
  const xOf = (v) => padX + Math.max(0, Math.min(1, (v - lo) / span)) * innerW;
  const norm01 = clean.map((v) => Math.max(0, Math.min(1, (v - lo) / span)));
  const med = medianOf(clean);
  const medX = xOf(med);
  const baseY = 6;
  const maxH = H - baseY - 4;
  let densityPath = '';
  if (clean.length >= 2 && hi > lo) {
    const pts = empiricalKde01(norm01, 48);
    if (pts.length > 1) {
      const dParts = [`M ${(padX + pts[0][0] * innerW).toFixed(1)} ${baseY}`];
      for (const [nx, ny] of pts) {
        const px = padX + nx * innerW;
        const py = baseY + ny * maxH;
        dParts.push(`L ${px.toFixed(1)} ${py.toFixed(1)}`);
      }
      dParts.push(`L ${(padX + pts[pts.length - 1][0] * innerW).toFixed(1)} ${baseY} Z`);
      densityPath = `<path d="${dParts.join(' ')}" fill="${color}" fill-opacity="0.32" stroke="${color}" stroke-opacity="0.75" stroke-width="1"/>`;
    }
  }
  const dots = clean
    .map((v) => `<circle cx="${xOf(v).toFixed(1)}" cy="${(baseY + 5).toFixed(1)}" r="2.4" fill="${color}" fill-opacity="0.9"/>`)
    .join('');
  const tip = `n=${clean.length}${failedN ? ` (+${failedN} failed)` : ''} · median ${fmtCompactNum(med)} · [${fmtCompactNum(Math.min(...clean))} – ${fmtCompactNum(Math.max(...clean))}]`;
  return `<svg width="${W}" height="${H}" viewBox="0 0 ${W} ${H}" style="display:block;overflow:visible;" data-tip="${esc(tip)}">
    <line x1="${padX}" y1="${baseY}" x2="${W - padX}" y2="${baseY}" stroke="#334155" stroke-width="1"/>
    ${densityPath}
    ${dots}
    <line x1="${medX.toFixed(1)}" y1="2" x2="${medX.toFixed(1)}" y2="${H - 2}" stroke="#f8fafc" stroke-width="1.6"/>
  </svg>`;
}

// Relative blended $/token price factors for estimating cross-model dollar cost multiples.
// Within the same model, price factors cancel out so the ratio is the exact median token multiple.
const MODEL_PRICE_REL = {
  'claude-sonnet-5-5': 1.0,
  'claude-opus-5-5': 5.0,
  'gemini-4-hydrogen-medium': 0.25,
  'gemini-4-neon-medium': 1.0,
  'gpt-6-luna': 1.0,
  'no-llm-openalex-v1': 0.0,
  'stage1-sonnet-seeds-v1': 0.0,
};

function modelPriceFactor(modelId) {
  if (!modelId) return 1.0;
  if (Object.prototype.hasOwnProperty.call(MODEL_PRICE_REL, modelId)) return MODEL_PRICE_REL[modelId];
  const m = String(modelId).toLowerCase();
  if (m.includes('opus')) return 5.0;
  if (m.includes('hydrogen') || m.includes('flash') || m.includes('haiku')) return 0.25;
  if (m.includes('no-llm') || m.includes('stage1-')) return 0.0;
  return 1.0;
}

function medianCostMultiple(trTokens, trModel, ctrlTokens, ctrlModel) {
  const cToks = (ctrlTokens || []).filter((v) => Number.isFinite(v) && v > 0);
  if (cToks.length === 0) return null;
  const cPrice = modelPriceFactor(ctrlModel);
  if (cPrice <= 0) return null;
  const tPrice = modelPriceFactor(trModel);
  if (tPrice === 0) return 0;
  const tToks = (trTokens || []).filter((v) => Number.isFinite(v) && v > 0);
  if (tToks.length === 0) return null;
  const trMed = medianOf(tToks) * tPrice;
  const ctrlMed = medianOf(cToks) * cPrice;
  return ctrlMed > 0 ? trMed / ctrlMed : null;
}

function formatCostMultipleHtml(mult, isCrossModel = false) {
  if (mult === null || mult === undefined || !Number.isFinite(mult)) {
    return '<span class="muted">—</span>';
  }
  const label = mult === 0 ? '0×' : mult >= 10 ? `${mult.toFixed(0)}×` : `${mult.toFixed(1)}×`;
  let color = '#e2e8f0';
  if (mult < 0.85) color = '#86efac';
  else if (mult > 2.5) color = '#fca5a5';
  else if (mult > 1.25) color = '#fcd34d';
  const tip = isCrossModel
    ? `Estimated median dollar cost multiple vs question CONTROL (${label}), combining median tokens with relative model $/token pricing.`
    : `Median cost multiple vs CONTROL (${label}, same model = exact median token ratio).`;
  return `<span class="num" style="font-weight:650;color:${color};white-space:nowrap;" data-tip="${esc(tip)}">${label}${isCrossModel ? '<span class="muted" style="font-size:10px;font-weight:400;"> est</span>' : ''}</span>`;
}

async function fetchQuestionPlan(qid) {
  try {
    const resp = await fetch(`/api/v1/questions/${encodeURIComponent(qid)}/plan`);
    if (!resp.ok) return null;
    return await resp.json();
  } catch {
    return null;
  }
}

// Compact one-line link in the Question card header that navigates to the Runs panel filtered for that question.
function questionPlanLinkHtml(qid, plan) {
  const href = `?tab=runs&question=${encodeURIComponent(qid)}`;
  if (!plan || !Array.isArray(plan.nodes) || plan.nodes.length === 0) {
    return `<a class="ghost-btn q-plan-runs-link no-plan" href="${esc(href)}" data-open-question-runs="${esc(qid)}" title="View runs for ${esc(qid)}">View Runs →</a>`;
  }
  const activeNodes = plan.nodes.filter((n) => n.status !== 'done' && n.status !== 'skipped');
  let running = 0;
  let queued = 0;
  for (const n of activeNodes) {
    for (const t of n.run_targets || []) {
      const obs = t.observed || {};
      running += Number(obs.running) || 0;
      queued += Number(obs.remaining) || 0;
    }
  }
  const openDecisions = (plan.decisions || []).filter((d) => d.status === 'open').length;
  const sum = plan.summary || {};
  const total = sum.total_nodes || plan.nodes.length;
  const done = (sum.by_status || {}).done || 0;

  let summary = '';
  if (running > 0 || queued > 0) {
    const parts = [];
    if (running > 0) parts.push(`${running} running`);
    if (queued > 0) parts.push(`${queued} queued`);
    summary = parts.join(' · ');
  } else {
    summary = `${done}/${total} steps`;
  }
  const decBadge =
    openDecisions > 0
      ? `<span class="q-plan-decision-badge">${openDecisions} decision${openDecisions === 1 ? '' : 's'}</span>`
      : '';
  return `<a class="ghost-btn q-plan-runs-link" href="${esc(href)}" data-open-question-runs="${esc(qid)}" title="Open experiment plan &amp; runs for ${esc(qid)}"><span>Plan &amp; Runs · ${esc(summary)} →</span>${decBadge}</a>`;
}

// Compact Planned Queue status bars + open decision cards rendered in the Runs panel.
function runsPlannedQueueHtml(plans, { questionId = '', benchmarkId = '', arm = '', scope = 'all' } = {}) {
  if (scope === 'completed') return '';
  const list = (plans || []).filter((p) => p && Array.isArray(p.nodes) && p.nodes.length > 0);
  const targetItems = [];
  const decisionItems = [];

  for (const plan of list) {
    const qid = plan.question_id || '';
    for (const n of plan.nodes) {
      if (n.status === 'done' || n.status === 'skipped') continue;
      for (const t of n.run_targets || []) {
        if (benchmarkId && t.benchmark_id !== benchmarkId) continue;
        if (arm && t.arm !== arm) continue;
        targetItems.push({ qid, node: n, target: t });
      }
    }
    for (const d of plan.decisions || []) {
      if (d.status === 'open') {
        decisionItems.push({ qid, decision: d });
      }
    }
  }

  if (targetItems.length === 0 && decisionItems.length === 0) {
    if (scope === 'planned') {
      return `<div class="runs-plan-queue" data-runs-planned-queue>
        <div class="runs-plan-queue-head">
          <div class="runs-plan-queue-title"><strong>Planned Queue</strong>${questionId ? `<span class="mini-chip">${esc(questionId)}</span>` : ''}</div>
        </div>
        <div class="runs-plan-queue-empty">No planned runs in queue${questionId ? ` for ${esc(questionId)}` : ''}.</div>
      </div>`;
    }
    return '';
  }

  let totalRunning = 0;
  let totalRemaining = 0;
  for (const item of targetItems) {
    const obs = item.target.observed || {};
    totalRunning += Number(obs.running) || 0;
    totalRemaining += Number(obs.remaining) || 0;
  }

  const summaryParts = [];
  if (totalRunning > 0) summaryParts.push(`${totalRunning} running`);
  if (totalRemaining > 0) summaryParts.push(`${totalRemaining} queued`);
  summaryParts.push(`${targetItems.length} target${targetItems.length === 1 ? '' : 's'}`);

  const showQuestionChip = !questionId;
  const targetsHtml =
    targetItems.length > 0
      ? `<div class="plan-targets">
          ${targetItems
            .map(({ qid, node, target: t }) => {
              const obs = t.observed || { ok: 0, running: 0, failed: 0, remaining: t.target_n || 0 };
              const tN = Math.max(1, Number(t.target_n) || 1);
              const okCount = Number(obs.ok) || 0;
              const runCount = Number(obs.running) || 0;
              const remCount = Number(obs.remaining) || 0;
              const failCount = Number(obs.failed) || 0;
              const okPct = Math.min(100, Math.round((okCount / tN) * 100));
              const runPct = Math.min(100 - okPct, Math.round((runCount / tN) * 100));
              const smoke = (t.gates && t.gates.smoke) || 'not_required';
              const canary = (t.gates && t.gates.canary) || 'not_required';
              const gateChips = [];
              if (smoke !== 'not_required') {
                gateChips.push(`<span class="plan-gate-pill plan-gate-${esc(smoke)}">smoke: ${esc(smoke)}</span>`);
              }
              if (canary !== 'not_required') {
                gateChips.push(`<span class="plan-gate-pill plan-gate-${esc(canary)}">canary: ${esc(canary)}</span>`);
              }
              const extra = [];
              if (runCount > 0) extra.push(`${runCount} running`);
              if (remCount > 0) extra.push(`${remCount} remaining`);
              if (failCount > 0) extra.push(`${failCount} failed`);
              return `<div class="plan-target-row" data-plan-target="${esc(t.target_id || '')}" data-plan-q="${esc(qid)}">
                <div class="plan-target-meta">
                  ${showQuestionChip && qid ? `<span class="mini-chip">${esc(qid)}</span>` : ''}
                  <strong>${esc(t.arm)}</strong>
                  <span class="muted">@ ${esc(t.benchmark_id)}</span>
                  <span class="mono muted" style="font-size:10.5px;">${esc(node.node_id)}</span>
                  ${gateChips.join(' ')}
                </div>
                <div class="plan-target-bar-wrap">
                  <div class="plan-target-bar">
                    <div class="plan-target-fill${remCount === 0 ? ' complete' : ''}" style="width:${okPct}%;"></div>
                    ${runPct > 0 ? `<div class="plan-target-fill-running" style="width:${runPct}%;"></div>` : ''}
                  </div>
                  <span class="plan-target-count num">${okCount}/${t.target_n}${extra.length ? ` (${esc(extra.join(', '))})` : ''}</span>
                </div>
              </div>`;
            })
            .join('')}
        </div>`
      : '';

  const decisionsHtml =
    decisionItems.length > 0
      ? `<div class="plan-decisions">
          ${decisionItems
            .map(({ qid, decision: d }) => {
              const opts = Array.isArray(d.options) ? d.options : [];
              const btns = opts
                .map((o) => {
                  const isRec = d.recommended && d.recommended === o.key;
                  return `<button type="button" class="plan-decision-btn${isRec ? ' recommended' : ''}" data-plan-answer-q="${esc(qid)}" data-plan-answer-id="${esc(d.decision_id)}" data-plan-answer-key="${esc(o.key)}" title="${esc(o.text || o.label)}">${esc(o.label || o.key)}${isRec ? ' ★' : ''}</button>`;
                })
                .join('');
              const noteKey = `${qid}/${d.decision_id}`;
              return `<div class="plan-decision-card" data-plan-decision="${esc(d.decision_id)}">
                <div class="plan-decision-head">
                  <span class="plan-decision-badge">Decision Needed</span>
                  ${showQuestionChip && qid ? `<span class="mini-chip">${esc(qid)}</span>` : ''}
                  <span class="mono muted">${esc(d.decision_id)} · ${esc(d.node_id)}</span>
                </div>
                <div class="plan-decision-prompt">${esc(d.question_text)}</div>
                <input type="text" class="plan-decision-note" data-plan-decision-note="${esc(noteKey)}" placeholder="Add a note (optional)" aria-label="Note for ${esc(d.decision_id)} (optional)" value="${esc(planDecisionNotes.get(noteKey) || '')}">
                <div class="plan-decision-actions">${btns}<span class="plan-decision-msg muted" data-plan-decision-msg="${esc(d.decision_id)}"></span></div>
              </div>`;
            })
            .join('')}
        </div>`
      : '';

  return `<div class="runs-plan-queue" data-runs-planned-queue>
    <div class="runs-plan-queue-head">
      <div class="runs-plan-queue-title">
        <strong>Planned Queue</strong>
        ${questionId ? `<a class="mini-chip" href="?question=${encodeURIComponent(questionId)}" data-open-question="${esc(questionId)}" title="Open ${esc(questionId)} in Questions view">${esc(questionId)}</a>` : ''}
      </div>
      <div class="muted">${esc(summaryParts.join(' · '))}</div>
    </div>
    ${targetsHtml}
    ${decisionsHtml}
  </div>`;
}

// Match a run to a question by explicit tags.question OR by benchmark_id membership in the question's benchmark_ids.
function runMatchesQuestion(run, questionId, questions) {
  if (!questionId) return true;
  if (!run) return false;
  const qLower = String(questionId).toLowerCase();
  const tagQ = run.tags && run.tags.question;
  if (tagQ !== undefined && tagQ !== null && String(tagQ).toLowerCase() === qLower) return true;
  const qObj = findQuestion(questions, questionId);
  if (qObj && Array.isArray(qObj.benchmark_ids) && qObj.benchmark_ids.includes(run.benchmark_id)) return true;
  return false;
}

// Sort runs for the ledger: currently running pinned to the very top, then newest first within each group.
function sortRunsForLedger(runs) {
  return [...(runs || [])].sort((a, b) => {
    const aRunning = a && a.status === 'running' ? 0 : 1;
    const bRunning = b && b.status === 'running' ? 0 : 1;
    if (aRunning !== bRunning) return aRunning - bRunning;
    const aTime = String((a && a.created_at) || '');
    const bTime = String((b && b.created_at) || '');
    if (aTime !== bTime) return bTime.localeCompare(aTime);
    return String((b && b.run_id) || '').localeCompare(String((a && a.run_id) || ''));
  });
}

async function renderQuestionsView() {
  const container = document.getElementById('questions-list');
  const metaEl = document.getElementById('questions-meta');
  // A one-card link (?question=Q4) narrows the view to that question; an id that names none says so.
  const focused = state.qFocus ? findQuestion(state.questions, state.qFocus) : null;
  if (focused) state.qFocus = focused.question_id;
  const shownQuestions = state.qFocus ? (focused ? [focused] : []) : (state.questions || []);
  const allQuestionsBtn = `<button type="button" class="ghost-btn" data-q-show-all style="font-size:11.5px;padding:3px 9px;">← All questions</button>`;
  applyQuestionSearch();
  if (state.qFocus && !focused) {
    metaEl.innerHTML = allQuestionsBtn;
    container.innerHTML = noSuchQuestionHtml(state.qFocus);
    return;
  }
  if (!state.questions || state.questions.length === 0) {
    metaEl.textContent = '0 questions';
    container.innerHTML = `<div class="empty-state">No research questions defined yet. Create one via <code>POST /api/v1/questions</code>.</div>`;
    return;
  }

  if (!container.querySelector('.bench-card')) {
    container.innerHTML = `<div class="empty-state">Computing normalized Log-Gap (0–100) progress across all models…</div>`;
  }

  try {
    const modelShort = (mid) => {
      const m = MODELS.find((x) => x.id === mid);
      return m ? m.short : mid;
    };
    const modelChipHtml = (mid) =>
      `<span class="mini-chip" style="font-size:10.5px;padding:1px 6px;border-color:rgba(56,189,248,0.35);color:#bae6fd;background:rgba(56,189,248,0.08);">${esc(modelShort(mid))}</span>`;

    // Gather all unique benchmarks referenced by any question, across ALL models
    const benchIds = [...new Set(shownQuestions.flatMap((q) => q.benchmark_ids || []))];
    const logGapByKey = {}; // `${bid}::${mid}` -> { bench, modelId, isLogGap, ranking }
    const fetchJobs = [];
    for (const bid of benchIds) {
      const b = state.benchmarks.find((x) => x.benchmark_id === bid);
      if (!b) continue;
      const hasLogGap = (b.scorers || []).some((s) => s.scorer_id === 'log_gap_score');
      const sid = hasLogGap ? 'log_gap_score' : b.official_scorer;
      for (const m of MODELS) {
        fetchJobs.push(
          fetchBenchmarkRanking(bid, sid, m.id)
            .then((ranking) => {
              logGapByKey[`${bid}::${m.id}`] = { bench: b, modelId: m.id, isLogGap: hasLogGap, ranking };
            })
            .catch(() => {
              logGapByKey[`${bid}::${m.id}`] = { bench: b, modelId: m.id, isLogGap: hasLogGap, ranking: null };
            })
        );
      }
    }
    await Promise.all(fetchJobs);
    // Each shown question's standings, pooled logit lift and active experiment plan.
    const answerByQ = {};
    const liftByQ = {};
    const planByQ = {};
    await Promise.all([
      ...shownQuestions.map((q) =>
        fetchQuestion(q.question_id)
          .then((d) => { answerByQ[q.question_id] = d; })
          .catch(() => { answerByQ[q.question_id] = null; })
      ),
      ...shownQuestions.map((q) =>
        fetchQuestionPooledLift(q.question_id)
          .then((d) => { liftByQ[q.question_id] = d; })
          .catch(() => { liftByQ[q.question_id] = null; })
      ),
      ...shownQuestions.map((q) =>
        fetchQuestionPlan(q.question_id)
          .then((p) => { planByQ[q.question_id] = p; })
          .catch(() => { planByQ[q.question_id] = null; })
      ),
    ]);
    const runCode = await loadRunCode();

    metaEl.innerHTML = state.qFocus
      ? `<span>Question ${esc(state.qFocus)} · all models</span> <span style="margin-left:10px;">${allQuestionsBtn}</span>`
      : `<span>${state.questions.length} research question${state.questions.length === 1 ? '' : 's'} · all models</span>
      <button type="button" class="ghost-btn" data-q-fold-all style="margin-left:10px;font-size:11.5px;padding:3px 9px;">Fold All</button>
      <button type="button" class="ghost-btn" data-q-expand-all style="margin-left:4px;font-size:11.5px;padding:3px 9px;">Expand All</button>`;

    keepAgentFocus();
    container.innerHTML = shownQuestions
      .map((q) => {
        const rawQBenches = q.benchmark_ids || [];
        const qTheories = q.theory_ids || [];
        const qLift = liftByQ[q.question_id];
        const qAnswer = answerByQ[q.question_id];
        const hasStandings = theoryStanding(qAnswer, '') !== null;
        // The question's own theories: linked to it, proposed for it, or with a run recorded for it. An older ledger's
        // theory_ids leave out the last kind, so the ranked ones are added.
        const rowTheories = hasStandings ? [...new Set([...qTheories, ...qAnswer.theories.map((t) => t.theory_id)])] : qTheories;
        const liftTheory = (tid) => (qLift && (qLift.theories || []).find((t) => t.theory_id === tid)) || null;

        // Compute each benchmark's difficulty = lowest CONTROL progress (0% = hardest, 100% = easiest).
        // Prefer the server's normalized 0..1 control_median_hardest when pooled-lift includes the benchmark
        // (covers both log_gap_score and bounded/data_dependent official scorers like theories_extracted).
        const liftBenchById = {};
        for (const bo of (qLift && qLift.benchmark_order) || []) {
          liftBenchById[bo.benchmark_id] = bo;
        }
        const benchCtrlMed = {};
        const benchCtrlIsProgress = {};
        for (const bid of rawQBenches) {
          const lbo = liftBenchById[bid];
          if (lbo && Number.isFinite(lbo.control_median_hardest)) {
            benchCtrlMed[bid] = lbo.control_median_hardest;
            benchCtrlIsProgress[bid] = true;
            continue;
          }
          let hardest = Infinity;
          let isProg = false;
          for (const m of MODELS) {
            const entry = logGapByKey[`${bid}::${m.id}`];
            const ranking = entry && entry.ranking;
            if (!ranking || !ranking.control_n) continue;
            if (entry.isLogGap) isProg = true;
            const cVals = (ranking.control_values || []).filter((v) => Number.isFinite(v));
            const cMed = ranking.control_median !== null && ranking.control_median !== undefined ? ranking.control_median : medianOf(cVals);
            if (Number.isFinite(cMed) && cMed < hardest) hardest = cMed;
          }
          benchCtrlMed[bid] = hardest;
          benchCtrlIsProgress[bid] = isProg;
        }
        // Sort benchmarks hardest (closest to 0% control progress) -> easiest (closest to 100%)
        const qBenches = [...rawQBenches].sort((a, b) => {
          const da = benchCtrlMed[a];
          const db = benchCtrlMed[b];
          if (da !== db) return da - db;
          return a.localeCompare(b);
        });

        // Only active benchmarks contribute to the aggregate progress bar & header chips (quarantined/saturated shown in footer only)
        const activeQBenches = qBenches.filter((bid) => {
          const b = state.benchmarks.find((x) => x.benchmark_id === bid);
          return !b || b.status === 'active';
        });
        const activeQSet = new Set(activeQBenches);

        const benchChips = activeQBenches
          .map((bid) => {
            const d = benchCtrlMed[bid];
            const pctHint = Number.isFinite(d)
              ? (benchCtrlIsProgress[bid] ? ` · CONTROL ${(d * 100).toFixed(0)}%` : ` · CONTROL ${fmtCompactNum(d)}`)
              : '';
            return `<button type="button" class="mini-chip" style="cursor:pointer;" data-open-benchmark-view="${esc(bid)}" title="Open Benchmark View for ${esc(bid)}${pctHint}">${esc(bid)} ↗</button>`;
          })
          .join('');

        // Question's declared baseline (control) model: all CONTROL violins & comparisons anchor to this model.
        const baselineModel = (qLift && qLift.baseline_model) || (q.baseline && q.baseline.model) || null;
        const baselineChipHtml = baselineModel
          ? `<span class="mini-chip" style="border-color:rgba(56,189,248,0.45);background:rgba(56,189,248,0.12);color:#bae6fd;" title="Declared control model for ${esc(q.question_id)} (${esc(baselineModel)}). All theories on this question are compared against this control model.">CONTROL · ${esc(modelShort(baselineModel))}</span>`
          : '';
        const qModelChipHtml = (mid) => {
          if (!baselineModel || mid === baselineModel) return modelChipHtml(mid);
          return `<span class="mini-chip" style="font-size:10.5px;padding:1px 6px;border-color:rgba(192,132,252,0.55);background:rgba(168,85,247,0.18);color:#e9d5ff;" title="Non-baseline model (${esc(mid)}) — compared against question control model ${esc(baselineModel)}">${esc(modelShort(mid))}</span>`;
        };
        const baseCtrlValsFor = (bid, fallbackMid) => {
          if (baselineModel) {
            const be = logGapByKey[`${bid}::${baselineModel}`];
            const bv = (be && be.ranking && be.ranking.control_values || []).filter((v) => Number.isFinite(v));
            if (bv.length > 0) return bv;
          }
          const fe = logGapByKey[`${bid}::${fallbackMid}`];
          return (fe && fe.ranking && fe.ranking.control_values || []).filter((v) => Number.isFinite(v));
        };
        const baseCtrlTokensFor = (bid, fallbackMid) => {
          const pickModel = (mid) => {
            const e = logGapByKey[`${bid}::${mid}`];
            const pts = (e && e.ranking && e.ranking.points) || [];
            const toks = pts.filter((p) => p.arm === 'CONTROL' && p.status === 'ok' && Number.isFinite(p.tokens) && p.tokens > 0).map((p) => p.tokens);
            return toks.length ? { toks, model: mid } : null;
          };
          return (baselineModel && pickModel(baselineModel)) || pickModel(fallbackMid) || { toks: [], model: baselineModel || fallbackMid };
        };

        // Tight shared CONTROL-aligned span across this question's benchmarks (eliminates left/right dead space).
        const qBenchCtrlMeds = Object.values(benchCtrlMed).filter((v) => Number.isFinite(v));
        const qSpan = controlAlignedSpan(qBenchCtrlMeds);

        // Collect CONTROL baselines (restricted to baselineModel when declared), sorted hardest -> easiest
        const ctrlNormVals = [];
        const ctrlModelsSet = new Set();
        const ctrlDetailObjs = [];
        for (const bid of qBenches) {
          const lbo = liftBenchById[bid];
          for (const m of MODELS) {
            if (baselineModel && m.id !== baselineModel) continue;
            const entry = logGapByKey[`${bid}::${m.id}`];
            const ranking = entry && entry.ranking;
            if (!ranking || !ranking.control_n) continue;
            ctrlModelsSet.add(m.id);
            const cVals = (ranking.control_values || []).filter((v) => Number.isFinite(v));
            const cMed = ranking.control_median !== null && ranking.control_median !== undefined ? ranking.control_median : medianOf(cVals);
            if (entry.isLogGap && activeQSet.has(bid)) {
              for (const v of cVals) ctrlNormVals.push(v);
            } else if (!entry.isLogGap && activeQSet.has(bid) && lbo && Number.isFinite(lbo.control_median_hardest)) {
              ctrlNormVals.push(lbo.control_median_hardest);
            }
            const minPct = cVals.length ? (Math.min(...cVals) * 100).toFixed(0) : '—';
            const maxPct = cVals.length ? (Math.max(...cVals) * 100).toFixed(0) : '—';
            const pctRange = minPct === maxPct ? `${minPct}%` : `${minPct}–${maxPct}%`;
            ctrlDetailObjs.push({
              sortKey: Number.isFinite(cMed) ? cMed : Infinity,
              bid,
              html: `<tr>
              <td><button type="button" class="diff-link-btn" data-open-benchmark-view="${esc(bid)}" data-open-benchmark-model="${esc(m.id)}">${esc(bid)} ↗</button></td>
              <td>${qModelChipHtml(m.id)}</td>
              <td style="min-width:290px;">
                <div style="display:flex;align-items:center;gap:8px;">
                  <div style="flex:1;min-width:220px;">${entry.isLogGap && cVals.length ? renderControlAlignedSplitViolinSvg(cVals, [], '#94a3b8', 0, 340, 38, qSpan) : ''}</div>
                  <span class="num muted" style="font-size:11px;white-space:nowrap;">${entry.isLogGap ? pctRange : fmtCompactNum(cMed)}</span>
                </div>
              </td>
              <td class="num muted">0.00 (ref)</td>
              <td><span class="mini-chip">CONTROL</span></td>
              <td class="num">n=${ranking.control_n}</td>
            </tr>`,
            });
          }
        }
        ctrlDetailObjs.sort((a, b) => a.sortKey - b.sortKey || a.bid.localeCompare(b.bid));
        const ctrlDetailRows = ctrlDetailObjs.map((x) => x.html);
        const ctrlAvg01 = ctrlNormVals.length > 0 ? medianOf(ctrlNormVals) : null;
        const summarySpan = controlAlignedSpan(ctrlAvg01 !== null ? [ctrlAvg01] : qBenchCtrlMeds);
        const ctrlModels = [...ctrlModelsSet];

        const theoryRowObjs = rowTheories
          .map((tid) => {
            const th = state.theories.find((t) => t.theory_id === tid);
            const tname = th ? th.name : tid;

            // The pooled logit lift, its studies and the lead order come from the ledger (GET
            // /api/v1/questions/{id}/pooled-lift, the same service function as question_answer).
            const lift = liftTheory(tid);
            const studies = (lift && lift.studies) || [];
            const studyOf = (bid, mid) => studies.find((s) => s.benchmark_id === bid && s.model === mid) || null;
            const countNorm = studies.length;
            let nGain = 0;
            let nHarm = 0;
            let nNoise = 0;
            let nNeeds = 0;
            const theoryModelsSet = new Set();
            const detailMeta = [];

            for (const bid of qBenches) {
              let foundAnyModelForBench = false;
              for (const m of MODELS) {
                const entry = logGapByKey[`${bid}::${m.id}`];
                const ranking = entry && entry.ranking;
                const row = ranking && (ranking.rankings || []).find((r) => r.theory_id === tid);
                if (!row) continue;
                foundAnyModelForBench = true;
                theoryModelsSet.add(m.id);

                if (row.verdict === 'SIGNIFICANT_GAIN') nGain += 1;
                else if (row.verdict === 'SIGNIFICANT_HARM') nHarm += 1;
                else if (row.verdict === 'NOISE') nNoise += 1;
                else nNeeds += 1;

                const vals = row.treatment_values || [];
                const ctrlVals = (ranking && ranking.control_values) || [];
                const med = row.treatment_median !== null && row.treatment_median !== undefined ? row.treatment_median : medianOf(vals);
                const ctrlMed = ranking.control_median !== null && ranking.control_median !== undefined ? ranking.control_median : medianOf(ctrlVals);

                // The study's logit lift and pooled weight are the ledger's (question_pooled_lift), not computed here.
                const study = studyOf(bid, m.id);
                const logitDelta = study ? study.delta : null;
                detailMeta.push({ bid, modelId: m.id, entry, ranking, row, vals, med, ctrlMed, study, logitDelta });
              }
              if (!foundAnyModelForBench) {
                detailMeta.push({ bid, modelId: null, row: null });
              }
            }

            const pooled = lift && lift.pooled ? lift.pooled : null;
            const theoryModels = [...theoryModelsSet];

            // Sort drill-down rows hardest (lowest CONTROL progress) -> easiest (closest to 100%)
            detailMeta.sort((a, b) => {
              const ka = Number.isFinite(a.ctrlMed) ? a.ctrlMed : benchCtrlMed[a.bid];
              const kb = Number.isFinite(b.ctrlMed) ? b.ctrlMed : benchCtrlMed[b.bid];
              if (ka !== kb) return ka - kb;
              return a.bid.localeCompare(b.bid);
            });

            // Split drill-down into: (1) active benchmarks with runs, (2) active not-yet-run, (3) quarantined/saturated
            const activeRunMeta = detailMeta.filter((m) => m.row && activeQSet.has(m.bid));
            const theoryTrVals = [];
            const theoryCtrlVals = [];
            const theoryCostMults = [];
            let theoryHasCrossModelCost = false;
            for (const m of activeRunMeta) {
              const pts = (m.ranking && m.ranking.points) || [];
              const trToks = pts.filter((p) => p.theory_id === tid && p.status === 'ok' && Number.isFinite(p.tokens) && p.tokens > 0).map((p) => p.tokens);
              const ctrlInfo = baseCtrlTokensFor(m.bid, m.modelId);
              const cm = medianCostMultiple(trToks, m.modelId, ctrlInfo.toks, ctrlInfo.model);
              m.costMult = cm;
              m.isCrossModelCost = Boolean(ctrlInfo.model && m.modelId && ctrlInfo.model !== m.modelId);
              if (cm !== null) {
                theoryCostMults.push(cm);
                if (m.isCrossModelCost) theoryHasCrossModelCost = true;
              }
              if (!m.entry || !m.entry.isLogGap) continue;
              for (const v of m.vals || []) if (Number.isFinite(v)) theoryTrVals.push(v);
              for (const v of baseCtrlValsFor(m.bid, m.modelId)) theoryCtrlVals.push(v);
            }
            const theoryMedianCostMult = theoryCostMults.length > 0 ? medianOf(theoryCostMults) : null;
            const notRunBids = detailMeta.filter((m) => !m.row && activeQSet.has(m.bid)).map((m) => m.bid);
            const excludedBids = [...new Set(detailMeta.filter((m) => !activeQSet.has(m.bid)).map((m) => m.bid))];

            const detailRows = activeRunMeta
              .map((m) => {
                const { bid, modelId, entry, ranking, row, vals, med, ctrlMed, study, logitDelta, costMult, isCrossModelCost } = m;
                const wPct = study && Number.isFinite(study.weight_pct) ? `${study.weight_pct.toFixed(0)}%` : '—';
                const lCls = logitDelta > 0 ? 'pos' : logitDelta < 0 ? 'neg' : 'muted';
                const ctrlVals = baseCtrlValsFor(bid, modelId);
                // Cross-model study (e.g. Opus compared against Sonnet question CONTROL): derive verdict/confidence from pooled-lift study CI90.
                let effVerdict = row.verdict;
                let effP = row.p_value;
                if ((!ranking || !ranking.control_n) && study && Number.isFinite(study.delta) && Number.isFinite(study.variance) && study.variance > 0) {
                  const se = Math.sqrt(study.variance);
                  const lo = study.delta - 1.6449 * se;
                  const hi = study.delta + 1.6449 * se;
                  effVerdict = lo > 0 ? 'SIGNIFICANT_GAIN' : hi < 0 ? 'SIGNIFICANT_HARM' : 'NOISE';
                  effP = effVerdict === 'NOISE' ? 0.4 : 0.01;
                }
                const st = splitViolinConfidenceStyle(effVerdict, effP);
                const minPct = vals.length ? (Math.min(...vals) * 100).toFixed(0) : '—';
                const maxPct = vals.length ? (Math.max(...vals) * 100).toFixed(0) : '—';
                const pctRange = minPct === maxPct ? `${minPct}%` : `${minPct}–${maxPct}%`;
                return `<tr>
                  <td><button type="button" class="diff-link-btn" data-open-benchmark-view="${esc(bid)}" data-open-benchmark-model="${esc(modelId)}" data-open-benchmark-theory="${esc(tid)}">${esc(bid)} ↗</button></td>
                  <td>${qModelChipHtml(modelId)}</td>
                  <td style="min-width:340px;width:40%;">
                    <div style="display:flex;align-items:center;gap:8px;">
                      <div style="flex:1;min-width:270px;">${entry.isLogGap && ctrlVals.length ? renderControlAlignedSplitViolinSvg(ctrlVals, vals, st.color, st.opacity, 380, 38, qSpan) : (entry.isLogGap ? renderProgressRangeBarSvg(vals, ctrlMed, st.color, 150) : '')}</div>
                      <span class="num muted" style="font-size:11px;white-space:nowrap;">${entry.isLogGap ? pctRange : fmtCompactNum(med)}</span>
                    </div>
                  </td>
                  <td class="num ${lCls}">${logitDelta !== null ? `${fmtSigned(logitDelta, 2)} logit` : '—'}</td>
                  <td class="num">${formatCostMultipleHtml(costMult, isCrossModelCost)}</td>
                  <td class="num muted">${wPct}</td>
                  <td>${verdictPillHtml(effVerdict, true)}</td>
                  <td class="num">n=${row.n_treatment}${row.n_failed ? ` <span class="ctrl-failed">(+${row.n_failed})</span>` : ''}</td>
                </tr>`;
              })
              .join('');

            const detailFooters = [];
            if (notRunBids.length > 0) {
              const links = notRunBids
                .map((bid) => `<button type="button" class="diff-link-btn" style="padding:1px 6px;font-size:11px;" data-open-benchmark-view="${esc(bid)}" data-open-benchmark-theory="${esc(tid)}">${esc(bid)}</button>`)
                .join(' ');
              detailFooters.push(`<div style="display:flex;align-items:center;gap:6px;flex-wrap:wrap;margin-top:8px;font-size:11.5px;color:var(--text-muted);"><span>Not yet run:</span> ${links}</div>`);
            }
            if (excludedBids.length > 0) {
              const links = excludedBids
                .map((bid) => `<button type="button" class="diff-link-btn" style="padding:1px 6px;font-size:11px;opacity:0.65;" data-open-benchmark-view="${esc(bid)}" data-open-benchmark-theory="${esc(tid)}">${esc(bid)}</button>`)
                .join(' ');
              detailFooters.push(`<div style="display:flex;align-items:center;gap:6px;flex-wrap:wrap;margin-top:6px;font-size:11.5px;color:var(--text-muted);opacity:0.8;"><span>Quarantined / saturated (excluded):</span> ${links}</div>`);
            }
            const detailFooterHtml = detailFooters.join('');

            const aggMin = lift && Number.isFinite(lift.treatment_min) ? lift.treatment_min : null;
            const aggMax = lift && Number.isFinite(lift.treatment_max) ? lift.treatment_max : null;
            const ctrlMed01 = ctrlNormVals.length > 0 ? medianOf(ctrlNormVals) : null;
            const aggMid = aggMin !== null && aggMax !== null ? 0.5 * (aggMin + aggMax) : -1;
            // The question's ranking (rank 1 leads); a theory it did not list goes last, in the order of the pooled lift.
            const stands = theoryStanding(qAnswer, tid);
            const rank = stands && Number.isFinite(stands.rank) ? stands.rank : Infinity;
            const liftRank = lift && Number.isFinite(lift.rank) ? lift.rank : Infinity;
            const barStyle = splitViolinConfidenceStyle(pooled ? pooled.verdict : 'NEEDS_RUNS', pooled && pooled.verdict === 'SIGNIFICANT_GAIN' ? 0.01 : (pooled && pooled.verdict === 'SIGNIFICANT_HARM' ? 0.01 : 0.4));
            const barCol = barStyle.color;
            const barOp = barStyle.opacity;
            const aggRangeText =
              aggMin !== null && aggMax !== null
                ? (Math.round(aggMin * 100) === Math.round(aggMax * 100)
                    ? `${(aggMin * 100).toFixed(0)}%`
                    : `${(aggMin * 100).toFixed(0)}–${(aggMax * 100).toFixed(0)}%`)
                : '—';

            const metaCellHtml = pooled
              ? (() => {
                  const lCls = pooled.verdict === 'SIGNIFICANT_GAIN' ? 'pos' : pooled.verdict === 'SIGNIFICANT_HARM' ? 'neg' : 'muted';
                  const i2Text = pooled.k >= 2 ? ` · I²=${pooled.i2_pct.toFixed(0)}%` : '';
                  const tip = `DerSimonian-Laird Random-Effects pooled logit lift across ${pooled.k} within-model (benchmark × model) study/studies: ${fmtSigned(pooled.delta, 2)} (CI90 [${fmtSigned(pooled.ci90[0], 2)}, ${fmtSigned(pooled.ci90[1], 2)}]). Weight w_j = 1 / (v_j + τ²). I²=${pooled.i2_pct.toFixed(0)}%.`;
                  return `<td class="num" data-tip="${esc(tip)}">
                    <div class="${lCls}"><strong>${fmtSigned(pooled.delta, 2)}</strong> <span style="font-size:11px;">[${fmtSigned(pooled.ci90[0], 2)}, ${fmtSigned(pooled.ci90[1], 2)}]</span></div>
                    <div class="muted" style="font-size:11px;">${pooled.k} stud${pooled.k === 1 ? 'y' : 'ies'}${i2Text}</div>
                  </td>`;
                })()
              : `<td class="num muted">—</td>`;

            const cov = lift && lift.coverage ? lift.coverage : null;
            const covTotal = cov && Number.isFinite(cov.total) ? cov.total : activeQBenches.length;
            const covCovered = cov && Number.isFinite(cov.covered) ? cov.covered : 0;
            const fullCoverage = cov ? Boolean(cov.full) : Boolean(pooled && pooled.verdict !== 'NEEDS_RUNS');

            const tallyParts = [];
            if (!pooled) {
              const denom = covTotal > 0 ? covTotal : qBenches.length;
              const needsTip = denom > 0
                ? `NEEDS_RUNS: 0/${denom} active benchmarks covered — collect at least N≥2 runs on each active benchmark to evaluate.`
                : null;
              tallyParts.push(verdictPillHtml('NEEDS_RUNS', true, needsTip));
              if (denom > 0) {
                tallyParts.push(`<span class="mini-chip muted" title="Active benchmark coverage (powered studies n≥2)">0 / ${denom}</span>`);
              }
            } else if (!fullCoverage) {
              const needsTip = covTotal > 0
                ? `NEEDS_RUNS: ${covCovered}/${covTotal} active benchmarks covered (n≥2) — collect at least N≥2 runs on all ${covTotal} active benchmarks for a question-level verdict.`
                : null;
              tallyParts.push(verdictPillHtml(pooled.verdict, true, needsTip));
              if (nGain) tallyParts.push(`<span class="mini-chip" style="color:#86efac;">${nGain}G</span>`);
              if (nHarm) tallyParts.push(`<span class="mini-chip" style="color:#fca5a5;">${nHarm}H</span>`);
              if (nNoise) tallyParts.push(`<span class="mini-chip">${nNoise}N</span>`);
              if (covTotal > 0) {
                tallyParts.push(`<span class="mini-chip muted" title="Active benchmark coverage (powered studies n≥2)">${covCovered} / ${covTotal}</span>`);
              }
            } else {
              tallyParts.push(verdictPillHtml(pooled.verdict, true));
              if (nGain) tallyParts.push(`<span class="mini-chip" style="color:#86efac;">${nGain}G</span>`);
              if (nHarm) tallyParts.push(`<span class="mini-chip" style="color:#fca5a5;">${nHarm}H</span>`);
              if (nNoise) tallyParts.push(`<span class="mini-chip">${nNoise}N</span>`);
            }
            const tallyHtml = tallyParts.join(' ');

            const rowKey = `${q.question_id}::${tid}`;
            const html = `<tr class="clickable" data-toggle-q-row="${esc(rowKey)}" title="Click row to expand/collapse per-benchmark results">
              <td style="max-width:320px;">
                <div style="display:flex;align-items:flex-start;gap:8px;">
                  <span class="row-chevron" style="display:inline-block;width:12px;margin-top:2px;color:var(--text-muted);font-size:12px;user-select:none;">▸</span>
                  <div style="min-width:0;flex:1;">
                    <div class="q-theory-line">
                      <span class="theory-id" style="font-size:11.5px;flex-shrink:0;cursor:pointer;" data-open-theory-flyover="${esc(tid)}" title="Open ${esc(tid)} card, hypothesis, paper &amp; logs">${esc(tid)}</span>
                      <span class="q-theory-title" style="cursor:pointer;" data-open-theory-flyover="${esc(tid)}" title="${esc(tid)} · open theory card, hypothesis, paper &amp; logs">${esc(tname)}</span>
                      ${theoryLinksHtml(th, runCode.byTheory[tid])}
                    </div>
                  </div>
                </div>
              </td>
              <td class="num" style="min-width:340px;width:38%;">
                ${aggMin !== null
                  ? `<div style="display:flex;align-items:center;gap:8px;">
                      <div style="flex:1;min-width:270px;">${theoryTrVals.length && theoryCtrlVals.length ? renderControlAlignedSplitViolinSvg(theoryCtrlVals, theoryTrVals, barCol, barOp, 380, 38, summarySpan) : renderProgressRangeBarSvg([aggMin, aggMax], ctrlMed01, barCol, 165)}</div>
                      <span style="font-size:11.5px;white-space:nowrap;">${aggRangeText}</span>
                    </div>`
                  : `<span class="muted">—</span>`}
              </td>
              ${metaCellHtml}
              <td class="num">${formatCostMultipleHtml(theoryMedianCostMult, theoryHasCrossModelCost)}</td>
              <td>${stands ? standingHtml(stands) : `<div style="display:flex;gap:5px;flex-wrap:wrap;align-items:center;">${tallyHtml}</div>`}</td>
              <td class="num-col"><span class="ghost-btn row-studies-btn" style="font-size:11.5px;padding:3px 8px;">▸ ${countNorm}</span></td>
            </tr>
            <tr class="hidden" data-q-detail="${esc(rowKey)}" style="background:rgba(11,15,23,0.55);">
              <td colspan="6" style="padding:10px 18px 14px;border-left:2px solid rgba(56,189,248,0.35);">
                ${rowModelsHtml(tid, theoryModels, qModelChipHtml)}
                ${stands ? standingDetailHtml(stands, lift ? tallyHtml : '') : ''}
                ${detailRows
                  ? `<table class="data-table" style="font-size:12px;">
                      <thead>
                        <tr>
                          <th>Benchmark</th>
                          <th>Model</th>
                          <th>Control-Aligned Distribution (Top = Theory · Bottom = CONTROL)</th>
                          <th>Logit Lift</th>
                          <th>Cost</th>
                          <th><span class="th-help" data-help="DerSimonian-Laird inverse-variance weight w_j = 1 / (v_j + τ²) — tighter and higher-N (benchmark × model) studies get more weight, capped by heterogeneity τ².">Weight</span></th>
                          <th>Verdict</th>
                          <th>Samples</th>
                        </tr>
                      </thead>
                      <tbody>${detailRows}</tbody>
                    </table>`
                  : `<div class="muted" style="font-size:12px;">No active benchmark runs recorded yet.</div>`}
                ${detailFooterHtml}
              </td>
            </tr>`;
            return { tid, min: aggMin, max: aggMax, mid: aggMid, rank, liftRank, col: barCol, op: barOp, trVals: theoryTrVals, ctrlVals: theoryCtrlVals, html };
          });

        const byRank = (a, b) => (a === b ? 0 : a < b ? -1 : 1);
        theoryRowObjs.sort((a, b) => byRank(a.rank, b.rank) || byRank(a.liftRank, b.liftRank));
        const bestTheory = theoryRowObjs.find((o) => o.min !== null && o.max !== null) || null;
        const rowsHtml = theoryRowObjs.map((o) => o.html).join('');

        const bestHeaderHtml = bestTheory
          ? `<div style="display:inline-flex;align-items:center;gap:8px;padding:4px 10px;border-radius:var(--radius-sm);background:var(--bg-input);border:1px solid var(--border);" data-tip="Leading theory on ${esc(q.question_id)} (${esc(bestTheory.tid)}): top = theory distribution, bottom = CONTROL distribution, aligned on CONTROL median.">
              <span class="muted" style="font-size:11px;text-transform:uppercase;letter-spacing:0.04em;">Best</span>
              <span class="mono" style="font-size:12px;font-weight:700;color:${bestTheory.col};">${esc(bestTheory.tid)}</span>
              <div style="width:170px;">${bestTheory.trVals.length && bestTheory.ctrlVals.length ? renderControlAlignedSplitViolinSvg(bestTheory.ctrlVals, bestTheory.trVals, bestTheory.col, bestTheory.op, 180, 28) : renderProgressRangeBarSvg([bestTheory.min, bestTheory.max], ctrlAvg01, bestTheory.col, 130)}</div>
              <span class="num" style="font-size:12px;font-weight:650;">${Math.round(bestTheory.min * 100) === Math.round(bestTheory.max * 100) ? `${(bestTheory.min * 100).toFixed(0)}%` : `${(bestTheory.min * 100).toFixed(0)}–${(bestTheory.max * 100).toFixed(0)}%`}</span>
            </div>`
          : (ctrlAvg01 !== null
              ? `<div style="display:inline-flex;align-items:center;gap:8px;padding:4px 10px;border-radius:var(--radius-sm);background:var(--bg-input);border:1px solid var(--border);">
                  <span class="muted" style="font-size:11px;text-transform:uppercase;">Control</span>
                  <div style="width:170px;">${renderControlAlignedSplitViolinSvg(ctrlNormVals, [], '#94a3b8', 0, 180, 28)}</div>
                  <span class="num" style="font-size:12px;">${(ctrlAvg01 * 100).toFixed(0)}%</span>
                </div>`
              : '');

        const ctrlRowKey = `${q.question_id}::CONTROL`;

        // A one-card link always opens its card, whatever this browser folded before.
        const isCollapsed = !state.qFocus && state.collapsedQuestions.has(q.question_id);

function questionBenchmarkCorrelationsHtml(corr, ladder) {
  const pairs = (corr && corr.pairs) || [];
  const perBench = (corr && corr.per_benchmark) || [];
  const corrByBench = new Map(perBench.map((b) => [b.benchmark_id, b]));
  const rowsData = (ladder && ladder.rows) || [];
  if (rowsData.length === 0 && pairs.length === 0) return '';

  const fmtR = (v) => (v === null || v === undefined ? 'n/a' : `${v >= 0 ? '+' : ''}${Number(v).toFixed(2)}`);
  const statusStyle = (st) => {
    if (st === 'inverted') return 'background:rgba(239,68,68,0.16);color:#fca5a5;border:1px solid rgba(239,68,68,0.4);';
    if (st === 'aligned') return 'background:rgba(34,197,94,0.14);color:#86efac;border:1px solid rgba(34,197,94,0.35);';
    return 'background:rgba(245,158,11,0.14);color:#fcd34d;border:1px solid rgba(245,158,11,0.35);';
  };

  const ladderSpan = controlAlignedSpan(rowsData.map((r) => r.ctrlMed));
  const ctrlPctPos = ((ladderSpan.maxLeft / Math.max(0.2, ladderSpan.maxLeft + ladderSpan.maxRight)) * 100).toFixed(1);
  const rulerRowHtml = `<div style="display:grid;grid-template-columns:185px minmax(260px,1fr) 185px;align-items:center;gap:12px;padding-bottom:6px;border-bottom:1px solid rgba(148,163,184,0.16);margin-bottom:4px;">
      <span class="muted" style="font-size:10.5px;text-transform:uppercase;letter-spacing:0.05em;font-weight:650;">Control-Aligned Variance</span>
      <div style="position:relative;height:14px;font-size:10px;color:var(--text-muted);">
        ${Number(ctrlPctPos) > 18 ? '<span style="position:absolute;left:0;">◄ solved by CONTROL</span>' : ''}
        <span style="position:absolute;left:${ctrlPctPos}%;transform:translateX(-50%);color:#f8fafc;font-weight:700;letter-spacing:0.04em;white-space:nowrap;">CONTROL (median)</span>
        <span style="position:absolute;right:0;">headroom ahead ►</span>
      </div>
      <span class="muted" style="font-size:10.5px;text-align:right;">Ctrl (IQR) · Align</span>
    </div>`;

  const ladderRowsHtml = rowsData
    .map((r) => {
      const c = corrByBench.get(r.bid);
      const ctrlPct = Math.round((r.ctrlMed || 0) * 100);
      const iqrHalfPct = Math.round((r.ctrlIqr || 0) * 50);
      const alignBadge = c
        ? `<span class="mini-chip" style="padding:1px 5px;font-size:10.5px;${statusStyle(c.status)}" title="${esc(r.bid)}: Spearman rank correlation with other benchmarks ρ=${fmtR(c.mean_spearman)} across ${c.pair_count} pair(s) (${c.aligned_count} aligned, ${c.weak_count} weak, ${c.inverted_count} inverted)">align ${fmtR(c.mean_spearman)}</span>`
        : `<span class="muted" style="font-size:10.5px;">—</span>`;
      const svg = renderControlAlignedSplitViolinSvg(r.ctrlVals, r.trVals, '#38bdf8', 0.45, 520, 44, ladderSpan);
      const tip = `${r.bid}: CONTROL median ${ctrlPct}% (IQR ±${iqrHalfPct}%, n=${r.ctrlVals.length}) · ${r.trVals.length} experiment run(s) · ${Math.max(0, 100 - ctrlPct)}% headroom ahead${c ? ` · align ${fmtR(c.mean_spearman)} (${c.status})` : ''}`;
      return `<div style="display:grid;grid-template-columns:185px minmax(260px,1fr) 185px;align-items:center;gap:12px;padding:3px 0;" title="${esc(tip)}">
        <button type="button" class="diff-link-btn" style="text-align:left;font-size:11.5px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;" data-open-benchmark-view="${esc(r.bid)}">${esc(r.bid)} ↗</button>
        <div>${svg}</div>
        <div style="display:flex;align-items:center;justify-content:flex-end;gap:6px;font-variant-numeric:tabular-nums;">
          <span class="num muted" style="font-size:11px;">${ctrlPct}% <span style="font-size:10px;">(±${iqrHalfPct}%)</span></span>
          ${alignBadge}
        </div>
      </div>`;
    })
    .join('');

  const pairRows = pairs
    .map((p) => {
      const relStyle = statusStyle(p.relation === 'weak' || p.relation === 'flat' ? 'mixed' : p.relation);
      return `<tr>
        <td class="mono">${esc(p.benchmark_a)}</td>
        <td class="mono">${esc(p.benchmark_b)}</td>
        <td class="num">n=${p.shared_n}</td>
        <td class="num mono">${fmtR(p.spearman)}</td>
        <td class="num mono">${fmtR(p.pearson)}</td>
        <td><span class="mini-chip" style="${relStyle}">${esc(p.relation)}</span></td>
      </tr>`;
    })
    .join('');

  const pairTableHtml = pairs.length > 0
    ? `<details style="margin-top:8px;padding-top:6px;border-top:1px solid rgba(148,163,184,0.14);">
        <summary class="muted" style="cursor:pointer;font-size:11px;">Pairwise benchmark alignment · ${pairs.length} pair${pairs.length === 1 ? '' : 's'} (n ≥ ${corr.min_shared_n || 3}) · top cyan = all experiments, bottom grey = CONTROL</summary>
        <div class="table-scroll" style="margin-top:8px;">
          <table class="data-table">
            <thead>
              <tr>
                <th>Benchmark A</th>
                <th>Benchmark B</th>
                <th class="num-col">Shared Pairs</th>
                <th class="num-col">Spearman ρ</th>
                <th class="num-col">Pearson r</th>
                <th>Alignment</th>
              </tr>
            </thead>
            <tbody>${pairRows}</tbody>
          </table>
        </div>
      </details>`
    : `<div class="muted" style="margin-top:6px;font-size:10.5px;">Top cyan = all experiment runs (empirical spread) · bottom grey = CONTROL runs · outer box = 0–100% scale slid to CONTROL.</div>`;

  return `<div class="detail-section" style="margin:6px 0 12px;padding:10px 14px;border:1px solid var(--border);border-radius:var(--radius-sm);background:rgba(15,23,42,0.4);">
    ${rulerRowHtml}
    ${ladderRowsHtml}
    ${pairTableHtml}
  </div>`;
}

        // Build per-benchmark empirical distribution rows (CONTROL restricted to baselineModel when declared).
        const ladderRows = [];
        for (const bid of activeQBenches) {
          const ctrlVals = [];
          const trVals = [];
          for (const m of MODELS) {
            const entry = logGapByKey[`${bid}::${m.id}`];
            const ranking = entry && entry.ranking;
            if (!entry || !entry.isLogGap || !ranking) continue;
            if (!baselineModel || m.id === baselineModel) {
              for (const v of ranking.control_values || []) {
                if (Number.isFinite(v)) ctrlVals.push(v);
              }
            }
            for (const r of ranking.rankings || []) {
              if (!qTheories.includes(r.theory_id)) continue;
              for (const v of r.treatment_values || []) {
                if (Number.isFinite(v)) trVals.push(v);
              }
            }
          }
          if (ctrlVals.length === 0) continue;
          const ctrlMed = medianOf(ctrlVals);
          const ctrlIqr = quantileOf(ctrlVals, 0.75) - quantileOf(ctrlVals, 0.25);
          ladderRows.push({ bid, ctrlVals, trVals, ctrlMed, ctrlIqr });
        }
        ladderRows.sort((a, b) => a.ctrlMed - b.ctrlMed || a.bid.localeCompare(b.bid));
        const ladderMaster = null;

        const planLinkHtml = questionPlanLinkHtml(q.question_id, planByQ[q.question_id]);

        return `${questionCardHeadHtml(q, { isCollapsed, nBenches: qBenches.length, bestHeaderHtml, baselineChipHtml, planLinkHtml })}
          <div class="question-body${isCollapsed ? ' hidden' : ''}">
          ${focused ? agentBoxHtml(`question:${q.question_id}`) : ''}
          ${questionBenchmarksHtml(benchChips)}
          ${questionBenchmarkCorrelationsHtml(qLift && qLift.benchmark_correlations, { master: ladderMaster, rows: ladderRows })}
          <div class="table-scroll">
            <table class="data-table">
              <thead>
                <tr>
                  <th>Competing Theory</th>
                  <th><span class="th-help" data-help="Control-aligned empirical distribution on 0–100% Log-Gap scale: top = theory runs (colored by verdict), bottom = CONTROL runs, aligned on CONTROL median.">Distribution (Top = Theory · Bottom = CONTROL)</span></th>
                  <th><span class="th-help" data-help="DerSimonian-Laird Random-Effects pooled logit lift vs same-model CONTROL across (benchmark × model) studies: w_j = 1 / (v_j + τ²). Reports I² heterogeneity across benchmarks and models.">Meta Lift (Logit · CI90)</span></th>
                  <th class="num"><span class="th-help" data-help="Median dollar cost multiple vs question CONTROL (e.g. 0.5× = half as expensive, 2.0× = twice as expensive). Within the same model this is the exact median token ratio; across models it applies relative $/token pricing.">Cost</span></th>
                  <th>${hasStandings
                    ? `<span class="th-help" data-help="What the theory's results add up to over the question's benchmarks. Established: a clear gain on every one. Promising lead: a clear gain where tested, not yet tested on all. Mixed: a gain on some, not on others. No effect: tested on all, no clear gain or harm. Harmful: a clear harm and no gain. Needs runs: too little tested to say.">Standing</span>`
                    : 'Pooled Verdict'}</th>
                  <th class="num-col">Studies</th>
                </tr>
              </thead>
              <tbody>
                <tr class="${ctrlDetailRows.length > 0 ? 'clickable' : ''}" ${ctrlDetailRows.length > 0 ? `data-toggle-q-row="${esc(ctrlRowKey)}" title="Click row to expand/collapse per-benchmark CONTROL baselines"` : ''} style="background:rgba(148,163,184,0.08);font-weight:600;">
                  <td style="max-width:320px;">
                    <div style="display:flex;align-items:flex-start;gap:8px;">
                      <span class="row-chevron" style="display:inline-block;width:12px;margin-top:2px;color:var(--text-muted);font-size:12px;user-select:none;">${ctrlDetailRows.length > 0 ? '▸' : ''}</span>
                      <div>
                        <div class="q-theory-line"><span class="theory-id">[CONTROL]</span> <span class="muted" style="font-weight:400;">Baseline</span>${theoryLinksHtml(null, runCode.control)}</div>
                      </div>
                    </div>
                  </td>
                  <td class="num" style="min-width:340px;width:38%;">
                    ${ctrlNormVals.length > 0
                      ? `<div style="display:flex;align-items:center;gap:8px;">
                          <div style="flex:1;min-width:270px;">${renderControlAlignedSplitViolinSvg(ctrlNormVals, [], '#94a3b8', 0, 380, 38, summarySpan)}</div>
                          <span style="font-size:11.5px;white-space:nowrap;">${Math.round(Math.min(...ctrlNormVals) * 100) === Math.round(Math.max(...ctrlNormVals) * 100) ? `${(Math.min(...ctrlNormVals) * 100).toFixed(0)}%` : `${(Math.min(...ctrlNormVals) * 100).toFixed(0)}–${(Math.max(...ctrlNormVals) * 100).toFixed(0)}%`}</span>
                        </div>`
                      : '—'}
                  </td>
                  <td class="num muted">0.00 (ref)</td>
                  <td class="num muted">1.0×</td>
                  <td class="muted">Reference (${activeQBenches.length} active)</td>
                  <td class="num-col">${ctrlDetailRows.length > 0 ? `<span class="ghost-btn row-studies-btn" style="font-size:11.5px;padding:3px 8px;">▸ ${ctrlDetailRows.length}</span>` : '<span class="muted">—</span>'}</td>
                </tr>
                ${ctrlDetailRows.length > 0 ? `<tr class="hidden" data-q-detail="${esc(ctrlRowKey)}" style="background:rgba(11,15,23,0.55);">
                  <td colspan="6" style="padding:10px 18px 14px;">
                    ${rowModelsHtml('[CONTROL]', ctrlModels, modelChipHtml)}
                    <table class="data-table" style="font-size:12px;">
                      <thead>
                        <tr>
                          <th>Benchmark</th>
                          <th>Model</th>
                          <th>Baseline Distribution (Bottom = CONTROL)</th>
                          <th>Lift</th>
                          <th>Arm</th>
                          <th>Samples</th>
                        </tr>
                      </thead>
                      <tbody>${ctrlDetailRows.join('')}</tbody>
                    </table>
                  </td>
                </tr>` : ''}
                ${rowsHtml || '<tr><td colspan="6" class="empty-state">No theories linked to this question yet.</td></tr>'}
              </tbody>
            </table>
          </div>
          </div>
        </article>`;
      })
      .join('');
    mountAgentBoxes(container);
    applyQuestionSearch();
  } catch (err) {
    container.innerHTML = `<div class="error-banner">${esc(err.message)}</div>`;
  }
}

// --- View 1B: Dedicated Single-Benchmark View (Scatter Plot + Full Leaderboard) ---

const SCATTER_PALETTE = [
  '#22c55e', '#38bdf8', '#a78bfa', '#f59e0b',
  '#f472b6', '#fb923c', '#2dd4bf', '#f87171',
  '#818cf8', '#a3e635',
];

function renderScatterPlotHtml(bench, ranking, xAxis, yScale) {
  const pts = (ranking && ranking.points) || [];
  const validPts = pts.filter((p) => p.status === 'ok' && p.score !== null && p.score !== undefined);
  const failedPts = pts.filter((p) => p.status !== 'ok' || p.score === null || p.score === undefined);

  if (pts.length === 0) {
    return `<div class="bench-card-header">
      <div class="bench-title-group"><span class="bench-id">Score vs. ${xAxis === 'tokens' ? 'Tokens' : 'Agent Time'}</span></div>
    </div>
    <div class="empty-state">No runs recorded for <code>${esc(bench.benchmark_id)}</code> on <code>${esc(state.model)}</code>.</div>`;
  }

  // Assign deterministic colors per arm (CONTROL is always slate)
  const armNames = [];
  if (pts.some((p) => p.arm === 'CONTROL')) armNames.push('CONTROL');
  const theoryArms = [...new Set(pts.filter((p) => p.arm !== 'CONTROL').map((p) => p.arm))].sort();
  armNames.push(...theoryArms);

  const armColor = { CONTROL: '#cbd5e1' };
  theoryArms.forEach((a, idx) => {
    armColor[a] = SCATTER_PALETTE[idx % SCATTER_PALETTE.length];
  });

  const W = 880;
  const H = 310;
  const padL = 68;
  const padR = 26;
  const padT = 26;
  const padB = 42;
  const plotW = W - padL - padR;
  const plotH = H - padT - padB;

  const getX = (p) => (xAxis === 'tokens' ? Number(p.tokens || 0) : Number(p.agent_time_s || 0));
  const xVals = pts.map(getX).filter((v) => Number.isFinite(v));
  const rawXMin = xVals.length ? Math.min(...xVals) : 0;
  const rawXMax = xVals.length ? Math.max(...xVals) : 1;
  const xPad = Math.max((rawXMax - rawXMin) * 0.08, rawXMax * 0.05 || 1);
  const xMin = Math.max(0, rawXMin - xPad);
  const xMax = rawXMax + xPad;

  const yVals = validPts.map((p) => Number(p.score)).filter((v) => Number.isFinite(v));
  const useLog = yScale === 'log' && yVals.length > 0 && yVals.every((v) => v > 0);
  const yTransform = (v) => (useLog ? Math.log10(Math.max(v, 1e-9)) : v);
  const ytVals = yVals.map(yTransform);
  const rawYMin = ytVals.length ? Math.min(...ytVals) : 0;
  const rawYMax = ytVals.length ? Math.max(...ytVals) : 1;
  const yPad = Math.max((rawYMax - rawYMin) * 0.12, 0.05);
  const yMin = rawYMin - yPad;
  const yMax = rawYMax + yPad;

  const sx = (v) => padL + ((v - xMin) / Math.max(xMax - xMin, 1e-9)) * plotW;
  const sy = (v) => padT + plotH - ((yTransform(v) - yMin) / Math.max(yMax - yMin, 1e-9)) * plotH;

  // Grid & axis ticks
  const yTicks = [0, 0.25, 0.5, 0.75, 1].map((f) => {
    const yt = yMin + f * (yMax - yMin);
    const val = useLog ? Math.pow(10, yt) : yt;
    const py = padT + plotH - f * plotH;
    return `<line x1="${padL}" y1="${py.toFixed(1)}" x2="${W - padR}" y2="${py.toFixed(1)}" stroke="#1e293b" stroke-width="1"/>
      <text x="${padL - 8}" y="${(py + 4).toFixed(1)}" fill="#94a3b8" font-size="11" font-family="monospace" text-anchor="end">${esc(fmtCompactNum(val))}</text>`;
  }).join('');

  const xTicks = [0, 0.25, 0.5, 0.75, 1].map((f) => {
    const val = xMin + f * (xMax - xMin);
    const px = padL + f * plotW;
    const label = xAxis === 'tokens' ? fmtTokens(Math.round(val)) : fmtTime(val);
    return `<line x1="${px.toFixed(1)}" y1="${padT}" x2="${px.toFixed(1)}" y2="${H - padB}" stroke="#1e293b" stroke-width="1"/>
      <text x="${px.toFixed(1)}" y="${H - padB + 16}" fill="#94a3b8" font-size="11" font-family="monospace" text-anchor="middle">${esc(label)}</text>`;
  }).join('');

  // Control median crosshair
  const ctrlPts = validPts.filter((p) => p.arm === 'CONTROL');
  let crosshairSvg = '';
  if (ctrlPts.length > 0) {
    const cxMed = medianOf(ctrlPts.map(getX));
    const cyMed = medianOf(ctrlPts.map((p) => Number(p.score)));
    const cx = sx(cxMed);
    const cy = sy(cyMed);
    crosshairSvg = `
      <line x1="${cx.toFixed(1)}" y1="${padT}" x2="${cx.toFixed(1)}" y2="${H - padB}" stroke="#64748b" stroke-dasharray="4,3" stroke-width="1.2" opacity="0.7"/>
      <line x1="${padL}" y1="${cy.toFixed(1)}" x2="${W - padR}" y2="${cy.toFixed(1)}" stroke="#64748b" stroke-dasharray="4,3" stroke-width="1.2" opacity="0.7"/>
    `;
  }

  // Better-corner cue
  const isLowerBetter = ranking.direction === 'lower';
  const cueY = isLowerBetter ? H - padB - 10 : padT + 14;
  const cornerCue = `<text x="${padL + 8}" y="${cueY}" fill="#22c55e" font-size="11" font-weight="600" opacity="0.85">★ Better &amp; Cheaper (${isLowerBetter ? '↓ score, ← cost' : '↑ score, ← cost'})</text>`;

  // Dots for valid runs
  const dotsSvg = validPts.map((p) => {
    const cx = sx(getX(p));
    const cy = sy(Number(p.score));
    const col = armColor[p.arm] || '#38bdf8';
    const isCtrl = p.arm === 'CONTROL';
    const tip = `${p.arm} · ${p.run_id}\nScore: ${fmtCompactNum(p.score)}\nTokens: ${fmtTokens(p.tokens)} · Time: ${fmtTime(p.agent_time_s)}${submitterTip(p)}`;
    const clickAttr = p.theory_id ? `data-open-theory-flyover="${esc(p.theory_id)}" style="cursor:pointer;"` : '';
    if (isCtrl) {
      return `<circle cx="${cx.toFixed(1)}" cy="${cy.toFixed(1)}" r="6" fill="#0b0f17" stroke="${col}" stroke-width="2.5" ${clickAttr}><title>${esc(tip)}</title></circle>`;
    }
    return `<circle cx="${cx.toFixed(1)}" cy="${cy.toFixed(1)}" r="6" fill="${col}" fill-opacity="0.88" stroke="#0b0f17" stroke-width="1.4" ${clickAttr}><title>${esc(tip)}</title></circle>`;
  }).join('');

  // Red X markers for failed/timed-out runs along the bottom
  const failsSvg = failedPts.map((p) => {
    const cx = sx(getX(p));
    const cy = H - padB - 6;
    const tip = `${p.arm} · ${p.run_id} (${p.status.toUpperCase()})\nTokens: ${fmtTokens(p.tokens)} · Time: ${fmtTime(p.agent_time_s)}${submitterTip(p)}`;
    const clickAttr = p.theory_id ? `data-open-theory-flyover="${esc(p.theory_id)}" style="cursor:pointer;"` : '';
    return `<g ${clickAttr}><title>${esc(tip)}</title>
      <line x1="${(cx - 4.5).toFixed(1)}" y1="${(cy - 4.5).toFixed(1)}" x2="${(cx + 4.5).toFixed(1)}" y2="${(cy + 4.5).toFixed(1)}" stroke="#f87171" stroke-width="2.2"/>
      <line x1="${(cx + 4.5).toFixed(1)}" y1="${(cy - 4.5).toFixed(1)}" x2="${(cx - 4.5).toFixed(1)}" y2="${(cy + 4.5).toFixed(1)}" stroke="#f87171" stroke-width="2.2"/>
    </g>`;
  }).join('');

  const xLabel = xAxis === 'tokens' ? 'Tokens' : 'Agent Time';
  const yLabel = `${ranking.scorer_id}${useLog ? ' (log10)' : ''}`;

  const legendHtml = armNames.map((a) => {
    const isCtrl = a === 'CONTROL';
    const col = armColor[a];
    const dot = isCtrl
      ? `<span style="display:inline-block;width:10px;height:10px;border-radius:50%;border:2px solid ${col};background:#0b0f17;"></span>`
      : `<span style="display:inline-block;width:10px;height:10px;border-radius:50%;background:${col};"></span>`;
    const thObj = !isCtrl ? state.theories.find((t) => t.theory_id === a) : null;
    const nameStr = thObj ? ` · ${thObj.name}` : '';
    return `<button type="button" class="mini-chip" style="display:inline-flex;align-items:center;gap:6px;cursor:${isCtrl ? 'default' : 'pointer'};padding:4px 9px;" ${isCtrl ? '' : `data-open-theory-flyover="${esc(a)}" title="Open ${esc(a)} details"`}>
      ${dot}<span><strong>${esc(a)}</strong>${esc(nameStr)}</span>
    </button>`;
  }).join('') + (failedPts.length > 0 ? `<span class="mini-chip" style="color:#fca5a5;border-color:rgba(248,113,113,0.4);">✕ Failed/Timeout (${failedPts.length})</span>` : '');

  return `
    <div class="bench-card-header">
      <div class="bench-title-group">
        <span class="bench-id">Score vs. ${xLabel}</span>
        <span class="mini-chip">${esc(bench.benchmark_id)} (${esc(bench.version)})</span>
        <span class="dir-pill">${isLowerBetter ? '↓ lower is better' : '↑ higher is better'}</span>
        ${yScale === 'log' && !useLog ? `<span class="mini-chip muted">log requires all scores &gt; 0</span>` : ''}
      </div>
      <div class="muted" style="font-size:12px;">${validPts.length} valid run${validPts.length === 1 ? '' : 's'}${failedPts.length ? ` · ${failedPts.length} failed` : ''} · dashed crosshair = [CONTROL] median</div>
    </div>
    ${bench.description ? `<div style="padding:10px 16px;font-size:13px;color:#cbd5e1;border-bottom:1px solid var(--border-subtle);background:rgba(11,15,23,0.35);line-height:1.5;"><strong>Task:</strong> ${esc(bench.description)}</div>` : ''}
    <div style="padding:12px 16px 8px;">
      <svg viewBox="0 0 ${W} ${H}" style="width:100%;max-height:330px;display:block;overflow:visible;">
        ${yTicks}
        ${xTicks}
        <line x1="${padL}" y1="${padT}" x2="${padL}" y2="${H - padB}" stroke="#334155" stroke-width="1.2"/>
        <line x1="${padL}" y1="${H - padB}" x2="${W - padR}" y2="${H - padB}" stroke="#334155" stroke-width="1.2"/>
        ${crosshairSvg}
        ${cornerCue}
        ${dotsSvg}
        ${failsSvg}
        <text x="${(padL + W - padR) / 2}" y="${H - 6}" fill="#cbd5e1" font-size="12" font-weight="600" text-anchor="middle">${esc(xLabel)}</text>
        <text x="16" y="${(padT + H - padB) / 2}" fill="#cbd5e1" font-size="12" font-weight="600" text-anchor="middle" transform="rotate(-90 16 ${(padT + H - padB) / 2})">${esc(yLabel)}</text>
      </svg>
    </div>
    <div style="padding:8px 16px 14px;display:flex;flex-wrap:wrap;gap:6px;border-top:1px solid var(--border-subtle);">
      ${legendHtml}
    </div>
  `;
}

async function renderBenchmarkSingleView() {
  const scatterEl = document.getElementById('bv-scatter-card');
  const lbEl = document.getElementById('bv-leaderboard-card');
  const metaEl = document.getElementById('bv-meta');
  const scorerSel = document.getElementById('bv-scorer-select');

  // Every render takes a ticket; after its fetches only the newest one paints. Picking a benchmark or a model while
  // the last one still loads used to let the older, slower response land last and show the wrong benchmark.
  const seq = ++state.bvRenderSeq;
  const wanted = state.bvBenchmarkId;
  const bench = wanted ? findById(state.benchmarks, 'benchmark_id', wanted) : state.benchmarks[0];
  if (!bench) {
    scatterEl.innerHTML = wanted && state.benchmarks.length
      ? noSuchHtml('benchmark', wanted, 'Pick one from the Benchmark menu above.')
      : `<div class="empty-state">No benchmarks registered.</div>`;
    lbEl.innerHTML = '';
    metaEl.innerHTML = '';
    return;
  }
  state.bvBenchmarkId = bench.benchmark_id;
  const benchCat = bench.type || 'uncategorized';
  if (state.bvCategory && state.bvCategory !== benchCat) {
    state.bvCategory = benchCat;
    populateBvBenchmarkSelect(true);
  }
  const bvSelEl = document.getElementById('bv-benchmark-select');
  if (bvSelEl) bvSelEl.value = bench.benchmark_id;

  const chosenScorer = state.scorerOverrides[bench.benchmark_id] || bench.official_scorer;
  const bvLink = document.getElementById('bv-scorer-link');
  if (bvLink) bvLink.dataset.openScorer = chosenScorer;
  const scorers = bench.scorers || [];
  scorerSel.innerHTML = scorers.length > 0
    ? scorers.map((s) => `<option value="${esc(s.scorer_id)}" ${s.scorer_id === chosenScorer ? 'selected' : ''}>${esc(s.scorer_id)}${s.scorer_id === bench.official_scorer ? ' ★' : ''}</option>`).join('')
    : `<option value="${esc(bench.official_scorer)}" selected>${esc(bench.official_scorer)} ★</option>`;

  scatterEl.innerHTML = `<div class="empty-state">Loading ${esc(bench.benchmark_id)}…</div>`;
  lbEl.innerHTML = '';

  try {
    const tf = state.bvTheoryFilter || '';
    const [ranking, ctrlRes, runsRes] = await Promise.all([
      fetchBenchmarkRanking(bench.benchmark_id, chosenScorer, state.model),
      fetchBenchmarkControls(bench.benchmark_id, { model: state.model, certifiedOnly: state.lbCertifiedOnly }).catch(() => ({ models: [] })),
      tf
        ? fetchAllRuns({ benchmark_id: bench.benchmark_id, model: state.model, theory_id: tf }).catch(() => ({ runs: [] }))
        : Promise.resolve({ runs: [] }),
    ]);
    if (seq !== state.bvRenderSeq) return;
    const ctrlStat = controlsForModel(ctrlRes, state.model);

    const viewRanking = tf
      ? {
          ...ranking,
          points: (ranking.points || []).filter((p) => p.arm === 'CONTROL' || p.theory_id === tf),
          rankings: (ranking.rankings || []).filter((r) => r.theory_id === tf),
        }
      : ranking;

    const filterChipHtml = tf
      ? ` <button type="button" class="theory-card-btn" data-clear-bv-theory title="Drop theory filter and show all theories on ${esc(bench.benchmark_id)}">Filter: ${esc(tf)} ✕</button>`
      : '';
    metaEl.innerHTML = `<span>${esc(bench.benchmark_id)} (${esc(bench.version)}) · ${esc(state.model)}</span>${filterChipHtml} ${copyLinkButtonHtml(entityLink(benchmarkViewRoute()), 'benchmark view')}`;

    scatterEl.innerHTML = renderScatterPlotHtml(bench, viewRanking, state.bvXAxis, state.bvYScale);

    let runsCardHtml = '';
    if (tf) {
      const pointByRun = {};
      for (const p of ranking.points || []) pointByRun[p.run_id] = p;
      const thRuns = runsRes.runs || [];
      const rows = thRuns
        .map((r) => {
          const pt = pointByRun[r.run_id];
          const scoreStr = pt && typeof pt.score === 'number' ? fmtNum(pt.score, 4) : '—';
          return `<tr>
            <td class="mono" style="font-size:12px;">${esc(r.run_id)}</td>
            <td>${esc(r.tags?.question ?? 'untagged')}</td>
            <td>${personHtml(r.submitted_by, r.submitted_by_name) || '<span class="muted">—</span>'}</td>
            <td><span class="status-pill ${statusClass(r.status)}">${esc(r.status)}</span></td>
            <td class="num"><strong>${scoreStr}</strong></td>
            <td class="num">${fmtTokens(r.tokens)}</td>
            <td class="num">${fmtTime(r.agent_time_s)}</td>
            <td class="muted">${esc(r.wave || '—')}</td>
            <td class="muted" style="font-size:11.5px;">${esc(r.failure_reason || fmtIsoShort(r.completed_at || r.created_at))}</td>
          </tr>`;
        })
        .join('');
      runsCardHtml = `<article class="bench-card" style="margin-top:16px;">
        <div class="bench-card-header">
          <div class="bench-title-group">
            <span class="bench-id">${esc(tf)}</span>
            <span style="font-weight:650;font-size:14px;">Runs on ${esc(bench.benchmark_id)} (${esc(state.model)})</span>
            <span class="mini-chip">${thRuns.length} run${thRuns.length === 1 ? '' : 's'}</span>
          </div>
          <div class="bench-controls-group">
            <button type="button" class="ghost-btn" data-open-theory-flyover="${esc(tf)}" style="font-size:11.5px;padding:3px 9px;">Open ${esc(tf)} Card ↗</button>
            <button type="button" class="ghost-btn" data-clear-bv-theory style="font-size:11.5px;padding:3px 9px;">Show All Theories</button>
          </div>
        </div>
        <div class="table-scroll">
          <table class="data-table">
            <thead>
              <tr>
                <th>Run ID</th>
                <th>Question</th>
                <th>Submitted by</th>
                <th>Status</th>
                <th class="num">Score (${esc(chosenScorer)})</th>
                <th class="num">Tokens</th>
                <th class="num">Wall Time</th>
                <th>Wave</th>
                <th>Completed / Note</th>
              </tr>
            </thead>
            <tbody>${rows || `<tr><td colspan="9" class="empty-state">No runs recorded for ${esc(tf)} on ${esc(bench.benchmark_id)} (${esc(state.model)}).</td></tr>`}</tbody>
          </table>
        </div>
      </article>`;
    }

    lbEl.innerHTML = buildLeaderboardCardHtml(bench, viewRanking, null, ctrlStat, { showAll: true }) + runsCardHtml;
  } catch (err) {
    if (seq !== state.bvRenderSeq) return;
    scatterEl.innerHTML = `<div class="error-banner">${esc(err.message)}</div>`;
  }
}

// --- View 2: Benchmarks & Controls ---

async function renderBenchmarksView() {
  const wrap = document.getElementById('controls-matrix-wrap');
  wrap.innerHTML = `<div class="empty-state">Loading per-model controls &amp; variance matrix…</div>`;

  try {
    // One call per benchmark answers for every model, uncertified controls counted per model.
    const [ctrlByBenchmark, ctrlRunsRes] = await Promise.all([
      Promise.all(
        state.benchmarks.map((b) =>
          fetchBenchmarkControlsByModel(b.benchmark_id, state.lbCertifiedOnly)
            .then((byModel) => ({ benchmark_id: b.benchmark_id, byModel }))
            .catch(() => ({ benchmark_id: b.benchmark_id, byModel: {} }))
        )
      ),
      fetchAllRuns({ arm: 'CONTROL' }, 'benchmark_id,benchmark_rev,model,status'),
    ]);

    // Map failed/non-ok CONTROL runs by `${benchmark_id}::${version}::${model}`
    const failedCounts = {};
    for (const r of ctrlRunsRes.runs || []) {
      if (r.status !== 'ok') {
        const k = `${r.benchmark_id}::${r.benchmark_rev}::${r.model}`;
        failedCounts[k] = (failedCounts[k] || 0) + 1;
      }
    }

    // Index controls by `${model}::${benchmark_id}`
    const ctrlMap = {};
    for (const entry of ctrlByBenchmark) {
      for (const [model, c] of Object.entries(entry.byModel)) {
        ctrlMap[`${model}::${entry.benchmark_id}`] = c;
      }
    }

    if (state.benchmarks.length === 0) {
      wrap.innerHTML = `<div class="empty-state">No benchmarks registered.</div>`;
      return;
    }

    state._lastCtrlMap = ctrlMap;
    state._lastFailedCounts = failedCounts;

    // Sort Benchmarks & Controls hardest -> easiest (active with controls first, then active without, then non-active).
    const difficultyOf = (b) => {
      let hardest = Infinity;
      for (const m of MODELS) {
        const mc = ctrlMap[`${m.id}::${b.benchmark_id}`];
        if (!mc || mc.variance_band === 'missing' || !(mc.n_ok > 0)) continue;
        let prog = null;
        if (mc.progress && Number.isFinite(mc.progress.control_median)) {
          prog = mc.progress.control_median;
        } else if (b.official_scorer === 'speedup_eval' && Number.isFinite(mc.median)) {
          prog = Math.min(1, Math.max(0, Math.log(Math.max(1, mc.median)) / Math.log(100000)));
        }
        if (prog !== null && prog < hardest) hardest = prog;
      }
      return hardest;
    };
    const sortedBenchmarks = [...state.benchmarks].sort((a, b) => {
      const aActive = a.status === 'active' ? 0 : 1;
      const bActive = b.status === 'active' ? 0 : 1;
      if (aActive !== bActive) return aActive - bActive;
      const da = difficultyOf(a);
      const db = difficultyOf(b);
      if (da !== db) return da - db;
      return a.benchmark_id.localeCompare(b.benchmark_id);
    });

    const cardsHtml = sortedBenchmarks
      .map((b) => {
        const isSel = state.selectedBenchmarkId === b.benchmark_id;
        const withCtrl = [];
        const without = [];
        for (const m of MODELS) {
          const mc = ctrlMap[`${m.id}::${b.benchmark_id}`];
          const failedN = failedCounts[`${b.benchmark_id}::${b.version}::${m.id}`] || 0;
          if (mc && mc.variance_band !== 'missing' && mc.n_ok > 0) withCtrl.push({ m, c: mc, failedN });
          else without.push(m.short + (failedN > 0 ? ` (+${failedN} failed)` : ''));
        }
        const spreadOf = (x) => ({ lo: x.c.min ?? Math.min(...(x.c.values || [0])), hi: x.c.max ?? Math.max(...(x.c.values || [1])) });
        const sharedLo = withCtrl.length ? Math.min(...withCtrl.map((x) => spreadOf(x).lo)) : 0;
        const sharedHi = withCtrl.length ? Math.max(...withCtrl.map((x) => spreadOf(x).hi)) : 1;

        const bandsHere = withCtrl.map((x) => x.c.variance_band || 'low');
        const uncertTotal = withCtrl.reduce((k, x) => k + (x.c.n_uncertified || 0), 0);
        const fAttrs = `data-bm-card="1" data-select-bench="${esc(b.benchmark_id)}" data-bm-status="${esc(b.status || '')}" data-bm-class="${esc(b.measurement_class || '')}" data-bm-scorer="${esc(b.official_scorer || '')}" data-bm-bands="${esc([...new Set(bandsHere)].join(' '))}" data-bm-nctrl="${withCtrl.length}" data-bm-text="${esc([b.benchmark_id, b.description, b.type, b.official_scorer, b.measurement_class].filter(Boolean).join(' ').toLowerCase())}"`;

        const subRows = withCtrl.map(({ m, c, failedN }) => {
          const band = c.variance_band || 'low';
          const cvLabel = c.cv_pct !== null && c.cv_pct !== undefined ? `${Number(c.cv_pct).toFixed(1)}%` : (c.n_ok === 1 ? 'single run' : band);
          const vals = c.values || [];
          const med = c.median !== null && c.median !== undefined ? c.median : medianOf(vals);
          const minV = c.min !== null && c.min !== undefined ? c.min : (vals.length ? Math.min(...vals) : null);
          const maxV = c.max !== null && c.max !== undefined ? c.max : (vals.length ? Math.max(...vals) : null);
          const barCol = band === 'high' ? '#f87171' : band === 'moderate' ? '#f59e0b' : '#22c55e';
          const p = c.control_profile || {};
          if (b.control_type === 'deterministic' || m.deterministic) {
            return `<tr>
              <td style="width:170px;"><span class="mono">${esc(m.short)}</span></td>
              <td class="num" style="width:90px;">${c.n_ok} ${uncertifiedBadgeHtml(c.n_uncertified)}</td>
              <td style="width:120px;"><span class="tier-pill tier-standard" title="deterministic control: one fixed reference program">deterministic</span></td>
              <td style="width:290px;"><div style="display:flex;align-items:center;gap:10px;"><svg width="14" height="14" viewBox="0 0 14 14"><circle cx="7" cy="7" r="5" fill="#60a5fa"/></svg><span class="mono" style="font-size:14px;">${fmtCompactNum(med)}</span></div></td>
              <td class="muted" style="font-size:12px;">single control score${c.median_tokens || c.median_agent_time_s ? ' · ' + runCostHtml(c) : ''}</td>
            </tr>`;
          }
          const crash = p.crash_tail_rate !== null && p.crash_tail_rate !== undefined ? `crash tail ${Math.round(p.crash_tail_rate * 100)}%` : '';
          return `<tr>
            <td style="width:170px;"><span class="mono">${esc(m.short)}</span></td>
            <td class="num" style="width:90px;">${c.n_ok}${failedN > 0 ? ` <span class="ctrl-failed">(+${failedN})</span>` : ''} ${uncertifiedBadgeHtml(c.n_uncertified)}</td>
            <td style="width:120px;">${cvBadgeHtml(band, cvLabel)}</td>
            <td style="width:290px;">
              <div style="display:flex;align-items:center;gap:10px;">
                ${renderControlDistributionViolinSvg(vals, sharedLo, sharedHi, barCol, failedN)}
                <span class="muted mono" style="font-size:11px;white-space:nowrap;">[${fmtCompactNum(minV)} – ${fmtCompactNum(maxV)}]</span>
              </div>
            </td>
            <td style="font-size:12px;">
              <span class="mono">median ${fmtCompactNum(med)}</span>${c.progress ? ` <span class="muted" title="of the way from the scorer's floor to its ceiling">(${(c.progress.control_median * 100).toFixed(0)}% up)</span>` : ''}
              ${crash ? ` · <span class="muted">${crash}${p.multimodal_hint ? ' ⚠ multimodal' : ''}</span>` : ''}
              ${p.n_req ? ` · ${tierPillHtml(p.n_req)}` : ''}
              ${runCostHtml(c) ? `<div style="margin-top:2px;">${runCostHtml(c)}</div>` : ''}
            </td>
          </tr>`;
        }).join('');

        const descLong = b.description && b.description.length > 170;
        const descHtml = b.description
          ? `<div class="bm-card-desc-wrap">
              <p class="bm-card-desc">${esc(b.description)}</p>
              ${descLong ? `<button type="button" class="bm-desc-toggle" data-toggle-bm-desc>more</button>` : ''}
            </div>`
          : '';

        const tableHtml = withCtrl.length
          ? `<div class="table-scroll"><table class="bm-ctrl-table">
              <thead><tr><th>Model</th><th class="num">N ok</th><th>Spread</th><th>Control Distribution (shared scale)</th><th>Median · Crash Tail · N_req</th></tr></thead>
              <tbody>${subRows}</tbody>
            </table></div>`
          : `<div class="bm-ctrl-foot">No control runs recorded yet.</div>`;

        const footHtml = withCtrl.length && without.length
          ? `<div class="bm-ctrl-foot">no controls: ${esc(without.join(', '))}</div>`
          : '';

        return `<article class="bm-ctrl-card ${isSel ? 'selected' : ''}" ${fAttrs}>
          <div class="bm-ctrl-head">
            <div class="bm-ctrl-head-left">
              <span class="bench-id" style="font-size:14px;">${esc(b.benchmark_id)}</span>
              <span class="mini-chip mono">${esc(b.version)}</span>
              ${benchStatusHtml(b)}
              ${classPillHtml(b.measurement_class)}
              <span class="mini-chip muted">${esc(formatCategoryLabel(b.type))}</span>
              <span style="font-size:12px;">${scorerLinkHtml(b.official_scorer)}</span>
              ${b.owner ? personHtml(b.owner, b.owner_name, 'owner') : ''}
            </div>
            <div class="bm-ctrl-head-right">
              <span>${withCtrl.length} / ${MODELS.length} models</span>
              ${uncertTotal > 0 ? uncertifiedBadgeHtml(uncertTotal) : ''}
              ${b.delta_min !== null && b.delta_min !== undefined ? `<span>delta_min ${esc(String(b.delta_min))}</span>` : ''}
              <button type="button" class="ghost-btn" style="font-size:11.5px;padding:3px 9px;" data-open-benchmark-view="${esc(b.benchmark_id)}">Open View ↗</button>
            </div>
          </div>
          ${descHtml}
          ${tableHtml}
          ${footHtml}
        </article>`;
      })
      .join('');

    wrap.innerHTML = cardsHtml;

    syncBenchmarkFilterOptions();
    applyBenchmarkFilters();

    if (state.selectedBenchmarkId) {
      await renderBenchmarkDetailPane(state.selectedBenchmarkId);
    }
  } catch (err) {
    wrap.innerHTML = `<div class="error-banner">${esc(err.message)}</div>`;
  }
}

// Filters on the Benchmarks & Controls matrix. Rows are hidden in the DOM (no refetch): each benchmark's
// head row carries data-bm-* attributes and its per-model rows follow it until the next head row.
function syncBenchmarkFilterOptions() {
  const fill = (id, vals) => {
    const el = document.getElementById(id);
    if (!el) return;
    const cur = state.bmFilter[id.replace('bm-f-', '')] || '';
    const list = [...new Set(vals.filter(Boolean))].sort();
    el.innerHTML = '<option value="">all</option>' + list.map((v) => `<option value="${esc(v)}" ${v === cur ? 'selected' : ''}>${esc(v)}</option>`).join('');
  };
  fill('bm-f-status', state.benchmarks.map((b) => b.status));
  fill('bm-f-class', state.benchmarks.map((b) => b.measurement_class));
  fill('bm-f-scorer', state.benchmarks.map((b) => b.official_scorer));
  const q = document.getElementById('bm-f-q');
  if (q && q.value !== state.bmFilter.q) q.value = state.bmFilter.q;
  for (const k of ['band', 'ctrl']) {
    const el = document.getElementById('bm-f-' + k);
    if (el) el.value = state.bmFilter[k];
  }
}

function benchmarkMatchesFilter(d, f) {
  if (f.status && d.bmStatus !== f.status) return false;
  if (f.class && d.bmClass !== f.class) return false;
  if (f.scorer && d.bmScorer !== f.scorer) return false;
  if (f.band && !String(d.bmBands || '').split(' ').includes(f.band)) return false;
  const n = Number(d.bmNctrl || 0);
  if (f.ctrl === 'has' && n === 0) return false;
  if (f.ctrl === 'none' && n > 0) return false;
  if (f.ctrl === 'model' && d.bmSelmodel !== '1') return false;
  const terms = String(f.q || '').toLowerCase().split(/\s+/).filter(Boolean);
  return terms.every((t) => String(d.bmText || '').includes(t));
}

function applyBenchmarkFilters() {
  const wrap = document.getElementById('controls-matrix-wrap');
  if (!wrap) return;
  let shown = 0;
  let total = 0;
  for (const card of wrap.querySelectorAll('[data-bm-card]')) {
    total += 1;
    const visible = benchmarkMatchesFilter(card.dataset, state.bmFilter);
    if (visible) shown += 1;
    card.classList.toggle('hidden', !visible);
  }
  const count = document.getElementById('bm-f-count');
  if (count) count.textContent = `${shown} of ${total} benchmarks`;
}

const CLASS_INFO = {
  binary_battery: 'Deterministic pass/fail test battery. Scored in bits against each test\'s CONTROL pass probability (jeffreys_net_bits).',
  continuous: 'Numeric score, bounded or unbounded (speedup_eval, bpb_weighted_eval, log_gap_score, lit_discovery_eval).',
  judge_rubric: 'Judge or rubric scored (lit_discovery_eval).',
};
const TIER_LABEL = { quick_screening: 'quick screening', standard: 'standard', exhaustive_proof: 'exhaustive proof' };

function runCostHtml(c) {
  const parts = [];
  if (c.median_tokens) parts.push(fmtTokens(c.median_tokens) + ' tok');
  if (c.median_agent_time_s) parts.push(fmtTime(c.median_agent_time_s));
  return parts.length ? `<span class="muted" title="median per control run (tokens are the ledger's total; no dollar figure is recorded)">per run ~ ${parts.join(' · ')}</span>` : '';
}

function classPillHtml(cls) {
  return cls
    ? `<span class="kind-pill class-${esc(cls)}" title="${esc(CLASS_INFO[cls] || '')}">${esc(cls.replace('_', ' '))}</span>`
    : '<span class="kind-pill class-unset" title="Class not set; ask the benchmark owner">unclassified</span>';
}

function tierPillHtml(nreq) {
  if (!nreq || !nreq.tier) return '<span class="muted">—</span>';
  const n = nreq.n_treatment_required;
  return `<span class="tier-pill tier-${esc(nreq.tier)}" title="${esc(nreq.note || '')}">${n === null || n === undefined ? 'more controls' : n + ' runs'} · ${esc(TIER_LABEL[nreq.tier] || nreq.tier)}</span>`;
}

// Progress on the scorer's own scale: 0 is the floor the scorer declares (e.g. every test failing), 1 its ceiling.
// `p` is either a controls `progress` (control_* fields) or a rule-advice cell `progress` (control, treatment, gain).
function progressBarHtml(p) {
  if (!p || p.floor === undefined || p.floor === null) return '';
  const has = (v) => v !== null && v !== undefined && Number.isFinite(v);
  const pct = (v) => Math.round(Math.max(0, Math.min(100, v * 100)) * 100) / 100;
  const ctrl = has(p.control_median) ? p.control_median : p.control;
  const bandLo = has(p.control_q1) ? p.control_q1 : p.control_min;
  const bandHi = has(p.control_q3) ? p.control_q3 : p.control_max;
  const parts = [];
  if (has(bandLo) && has(bandHi)) {
    parts.push(`<span class="pb-band" style="left:${pct(bandLo)}%;width:${Math.max(0.8, pct(bandHi) - pct(bandLo))}%" title="control spread (middle half of the control runs)"></span>`);
  }
  if (has(ctrl)) parts.push(`<span class="pb-tick" style="left:${pct(ctrl)}%" title="control ${(ctrl * 100).toFixed(1)}% of the way from floor to ceiling"></span>`);
  const text = [];
  if (has(ctrl)) text.push(`control ${(ctrl * 100).toFixed(0)}%`);
  if (has(p.treatment)) {
    if (Array.isArray(p.gain_ci90) && has(p.control)) {
      const a = pct(p.control + p.gain_ci90[0]);
      const b = pct(p.control + p.gain_ci90[1]);
      parts.push(`<span class="pb-ci" style="left:${Math.min(a, b)}%;width:${Math.max(0.8, Math.abs(b - a))}%" title="90% interval of the method's result"></span>`);
    }
    if (has(p.delta_min) && has(p.control)) parts.push(`<span class="pb-thresh" style="left:${pct(p.control + p.delta_min)}%" title="smallest gain that counts (delta_min)"></span>`);
    parts.push(`<span class="pb-dot" style="left:${pct(p.treatment)}%" title="method ${(p.treatment * 100).toFixed(1)}%"></span>`);
    const pts = (v) => `${v >= 0 ? '+' : ''}${(v * 100).toFixed(1)}`;
    const ci = Array.isArray(p.gain_ci90) ? `, 90% CI ${pts(p.gain_ci90[0])} to ${pts(p.gain_ci90[1])}` : '';
    text.push(`method ${(p.treatment * 100).toFixed(0)}%${has(p.gain) ? ` (${pts(p.gain)} pts${ci})` : ''}`);
  }
  return `<div class="pb-wrap">
    <div class="pb-track">${parts.join('')}</div>
    <div class="pb-ends"><span title="floor: the scorer's meaningful zero">${fmtCompactNum(p.floor)}</span><span class="pb-text">${esc(text.join(' · '))}</span><span title="ceiling">${fmtCompactNum(p.ceiling)}</span></div>
  </div>`;
}

function kvRow(label, valueHtml) {
  return `<div class="kv-row"><span class="kv-key">${esc(label)}</span><span class="kv-val">${valueHtml}</span></div>`;
}

async function renderBenchmarkDetailPane(benchId) {
  const split = document.getElementById('benchmarks-split');
  const pane = document.getElementById('benchmark-detail-pane');
  const bench = findById(state.benchmarks, 'benchmark_id', benchId);
  if (!bench) {
    // A link to a benchmark the ledger does not have says so instead of showing nothing.
    if (!benchId) {
      split.classList.remove('with-detail');
      pane.classList.add('hidden');
      return;
    }
    split.classList.add('with-detail');
    pane.classList.remove('hidden');
    pane.innerHTML = `<div class="detail-header"><h3>${esc(benchId)}</h3><button class="icon-btn" type="button" data-close-bench-detail aria-label="Close">✕</button></div>${noSuchHtml('benchmark', benchId)}`;
    return;
  }

  split.classList.add('with-detail');
  pane.classList.remove('hidden');

  let rerunHtml = '';
  if (bench.prior_flawed_version) {
    try {
      const rr = await apiGet(
        `/api/v1/benchmarks/${encodeURIComponent(bench.benchmark_id)}/rerun-candidates?model=${encodeURIComponent(state.model)}`
      );
      const cands = rr.rerun_candidates || [];
      rerunHtml = `<div class="detail-section">
        <h4>Rerun Candidates (${esc(rr.from_version)} → ${esc(rr.target_version)})</h4>
        ${
          cands.length === 0
            ? `<div class="detail-box muted">No NOISE or SIGNIFICANT_HARM candidates from ${esc(rr.from_version)}.</div>`
            : `<div class="detail-list">${cands
                .map(
                  (c) => `<div class="detail-item">
                    <div class="detail-item-head">
                      <span class="theory-id">${esc(c.theory_id)}</span>
                      ${verdictPillHtml(c.old_verdict, true)}
                    </div>
                    <div class="detail-item-body">${esc(c.name)} · Δ ${fmtSigned(c.delta_signed, 4)}</div>
                  </div>`
                )
                .join('')}</div>`
        }
      </div>`;
    } catch (err) {
      rerunHtml = `<div class="detail-section"><h4>Rerun Candidates</h4><div class="detail-box muted">${esc(err.message)}</div></div>`;
    }
  }

  const versionsHtml = (bench.versions || [])
    .map(
      (v) => `<div class="detail-item">
        <div class="detail-item-head">
          <span class="mono"><strong>${esc(v.version)}</strong>${v.parent_version ? ` ← ${esc(v.parent_version)}` : ''}</span>
          <span class="status-pill ${statusClass(v.status)}">${esc(v.status)}</span>
        </div>
        <div class="detail-item-body">${esc(v.reason || '—')}</div>
        <div class="muted" style="font-size:11px;margin-top:4px;">${fmtIsoShort(v.created_at)}</div>
      </div>`
    )
    .join('');

  const scorersHtml = (bench.scorers || [])
    .map(
      (s) => `<div class="detail-item">
        <div class="detail-item-head">
          <span class="mono"><strong>${scorerLinkHtml(s.scorer_id)}</strong></span>
          <div style="display:flex;gap:5px;align-items:center;">
            ${s.scorer_id === bench.official_scorer ? `<span class="status-pill status-active">official</span>` : ''}
            <span class="dir-pill">${s.direction === 'lower' ? '↓ lower' : '↑ higher'}</span>
          </div>
        </div>
        <div class="detail-item-body">${esc(s.description || 'No description')}${s.unit ? ` (${esc(s.unit)})` : ''}</div>
      </div>`
    )
    .join('');

  const ctrlMap = state._lastCtrlMap || {};
  const failedCounts = state._lastFailedCounts || {};
  const perModelRowsHtml = MODELS.map((m) => {
    const c = ctrlMap[`${m.id}::${bench.benchmark_id}`];
    const failKey = `${bench.benchmark_id}::${bench.version}::${m.id}`;
    const failedN = failedCounts[failKey] || 0;
    if (!c || c.variance_band === 'missing' || c.n_ok === 0) {
      return `<tr>
        <td><span class="mono">${esc(m.short)}</span></td>
        <td class="num muted">0${failedN > 0 ? ` (+${failedN})` : ''}</td>
        <td class="num muted">—</td>
        <td><span class="cv-badge cv-missing">missing</span></td>
        <td class="num muted">—</td>
        <td class="muted">—</td>
      </tr>`;
    }
    const band = c.variance_band || 'low';
    const cvLabel = c.cv_pct !== null && c.cv_pct !== undefined ? `${Number(c.cv_pct).toFixed(1)}%` : (c.n_ok === 1 ? 'single run' : band);
    const vals = c.values || [];
    const med = c.median !== null && c.median !== undefined ? c.median : medianOf(vals);
    const minV = c.min !== null && c.min !== undefined ? c.min : (vals.length ? Math.min(...vals) : null);
    const maxV = c.max !== null && c.max !== undefined ? c.max : (vals.length ? Math.max(...vals) : null);
    return `<tr>
      <td><span class="mono">${esc(m.short)}</span></td>
      <td class="num">${c.n_ok}${failedN > 0 ? ` <span class="ctrl-failed">(+${failedN})</span>` : ''}</td>
      <td class="num">[${fmtCompactNum(minV)} – ${fmtCompactNum(maxV)}]</td>
      <td>${cvBadgeHtml(band, cvLabel)}</td>
      <td class="num" title="controls below Q1 - 1.5 IQR${c.control_profile?.multimodal_hint ? '; multimodal' : ''}">${c.control_profile && c.control_profile.crash_tail_rate !== null && c.control_profile.crash_tail_rate !== undefined ? `${Math.round(c.control_profile.crash_tail_rate * 100)}%${c.control_profile.multimodal_hint ? ' ⚠' : ''}` : '—'}</td>
      <td>${tierPillHtml(c.control_profile && c.control_profile.n_req)}</td>
    </tr>`;
  }).join('');

  const modelsControlSection = `<div class="detail-section">
    <h4>Controls by Model (${esc(bench.version)})</h4>
    <div style="overflow-x:auto;"><table class="data-table" style="font-size:12px;">
      <thead><tr><th>Model</th><th>N ok</th><th>Range [min–max]</th><th>Spread</th><th>Crash tail</th><th>N_req</th></tr></thead>
      <tbody>${perModelRowsHtml}</tbody>
    </table></div>
  </div>`;

  const official = (bench.scorers || []).find((s) => s.scorer_id === bench.official_scorer) || {};
  const dmUnit = official.unit ? ` ${esc(official.unit)}` : '';
  const ctrlNow = ctrlMap[`${state.model}::${bench.benchmark_id}`];
  const prof = ctrlNow && ctrlNow.control_profile;
  const measurementSection = `<div class="detail-section">
    <h4>Measurement</h4>
    <div class="detail-box kv-grid">
      ${bench.owner ? kvRow('Owner', personHtml(bench.owner, bench.owner_name)) : ''}
      ${kvRow('Class', `${classPillHtml(bench.measurement_class)} <span class="muted" style="font-size:11.5px;">${esc(CLASS_INFO[bench.measurement_class] || 'Not classified yet.')}</span>`)}
      ${kvRow('Official scorer', `<span class="mono">${scorerLinkHtml(bench.official_scorer)}</span> <span class="dir-pill">${official.direction === 'lower' ? '↓ lower' : '↑ higher'}</span>${official.unit ? ` <span class="muted">(${esc(official.unit)})</span>` : ''}`)}
      ${kvRow('Control type', `${esc(bench.control_type || 'stochastic')} <span class="muted" style="font-size:11.5px;">${bench.control_type === 'deterministic' ? 'a fixed reference program, one control value' : 'an LLM baseline across seeds'}</span>`)}
      ${kvRow('Inference engine', `<span class="mono">${esc(bench.inference_engine || 'welch_t')}</span>`)}
      ${kvRow('delta_min', bench.delta_min === null || bench.delta_min === undefined ? '<span class="muted">not set</span>' : `<strong>${esc(String(bench.delta_min))}</strong>${dmUnit} <span class="muted">(${esc(bench.delta_min_mode || 'absolute')}${bench.delta_min_set_at ? ', set ' + fmtIsoShort(bench.delta_min_set_at) : ''})</span>`)}
      ${bench.delta_min_note ? kvRow('delta_min note', `<span class="muted">${esc(bench.delta_min_note)}</span>`) : ''}
      ${ctrlNow && ctrlNow.progress ? kvRow('Control progress', progressBarHtml(ctrlNow.progress)) : ctrlNow && ctrlNow.floor_kind === 'none' ? kvRow('Control progress', '<span class="muted" style="font-size:11.5px;">this scorer declares no meaningful zero, so there is no floor to measure from</span>') : ''}
      ${prof ? kvRow(`Controls (${esc((MODELS.find((m) => m.id === state.model) || {}).short || state.model)})`, `n ${esc(String(prof.n))} · IQR ${fmtCompactNum(prof.iqr)} · crash tail ${prof.crash_tail_rate === null || prof.crash_tail_rate === undefined ? '—' : Math.round(prof.crash_tail_rate * 100) + '%'}${prof.multimodal_hint ? ' · multimodal ⚠' : ''} · headroom ${prof.headroom === null || prof.headroom === undefined ? '—' : fmtCompactNum(prof.headroom)}`) : ''}
      ${prof && prof.n_req ? kvRow('N_req', `${tierPillHtml(prof.n_req)} <span class="muted" style="font-size:11.5px;">${esc(prof.n_req.note || '')}</span>`) : ''}
    </div>
  </div>`;

  keepAgentFocus();
  pane.innerHTML = `
    <div class="detail-header">
      <div>
        <h3>${esc(bench.benchmark_id)}</h3>
        <div style="display:flex;gap:6px;margin-top:6px;flex-wrap:wrap;">
          ${benchStatusHtml(bench)}
          <span class="mini-chip">${esc(bench.version)}</span>
          <span class="mini-chip">${esc(bench.type)}</span>
          ${classPillHtml(bench.measurement_class)}
          <span class="mini-chip">${bench.ok_runs} ok runs</span>
          ${copyLinkButtonHtml(entityLink({ tab: 'benchmarks', model: state.model, benchmark: bench.benchmark_id }), 'benchmark')}
        </div>
      </div>
      <button class="icon-btn" type="button" data-close-bench-detail aria-label="Close">✕</button>
    </div>
    ${bench.still_being_built ? `<div class="detail-section"><div class="detail-box">${esc(bench.still_being_built)}</div></div>` : ''}
    ${agentBoxHtml(`benchmark:${bench.benchmark_id}`)}
    ${measurementSection}
    ${modelsControlSection}

    <div class="detail-section">
      <h4>Task Description &amp; Scoring</h4>
      <div class="detail-box" style="line-height:1.55;">${esc(bench.description || 'No task description recorded yet.')}</div>
    </div>

    <div class="detail-section">
      <h4>Status Reason</h4>
      <div class="detail-box">${esc(bench.status_reason || 'No reason recorded.')}</div>
    </div>

    <div class="detail-section">
      <h4>Version History (${(bench.versions || []).length})</h4>
      <div class="detail-list">${versionsHtml || '<div class="detail-box muted">No versions recorded.</div>'}</div>
    </div>

    <div class="detail-section">
      <h4>Registered Scorers (${(bench.scorers || []).length})</h4>
      <div class="detail-list">${scorersHtml || '<div class="detail-box muted">No scorers registered.</div>'}</div>
    </div>

    ${rerunHtml}
  `;
  mountAgentBoxes(pane);
}

// --- The person's own agent, on the page of a benchmark and of a question ---
//
// Whether it is connected, the line to paste when it is not, and the conversation about this page. Only for someone signed in
// (or on a ledger without accounts). A page is drawn again on every event, so the box is one element that is put back each
// time: what the person is writing stays.

const agentBoxes = new Map();
const AGENT_POLL_MS = 5000;

// A page that is built from this file and shows its own box says so: <html data-agent-box="own">.
const agentBoxHtml = (topic) => (document.documentElement?.dataset.agentBox === 'own' ? '' : `<div data-agent-box="${esc(topic)}"></div>`);

// Whether there is a person whose agent this could be. Asked once: signing in and out load the page again.
let personKnown = null;
const hasPerson = () => (personKnown ||= apiGet('/api/v1/whoami').then((w) => !!w.identity).catch((err) => { personKnown = null; throw err; }));

function agentStatusHtml(agent) {
  if (agent.connected) return '<span class="status-pill status-active">Your agent is connected</span>';
  return `<span class="status-pill">Your agent is not connected</span>
    <span class="agent-paste">Paste this into it: <code>${esc(agent.paste || '')}</code>
    <button type="button" class="ghost-btn" data-agent-copy="${esc(agent.paste || '')}">Copy</button></span>`;
}

function agentMessagesHtml(messages) {
  if (!messages.length) return '<div class="muted agent-empty">Nothing written here yet.</div>';
  return messages.map((m) => `<div class="agent-message from-${m.from === 'agent' ? 'agent' : 'you'}">
      <div class="muted agent-message-head">${m.from === 'agent' ? 'Your agent' : 'You'} · ${fmtIsoShort(m.at)}</div>
      <div class="agent-message-text">${esc(m.text)}</div>
    </div>`).join('');
}

// That the agent leaves this page's topic as it is, and why.
function agentLeftHtml(left) {
  if (!left) return '';
  return `<b>Your agent leaves this as it is</b> <span class="muted">since ${fmtIsoShort(left.at)}</span>
    <div class="agent-left-reason">${esc(left.reason)}</div>
    <div class="muted">It comes back to it when something here changes or you write to it.</div>`;
}

function newAgentBox(topic) {
  const el = document.createElement('section');
  el.className = 'agent-box hidden';
  el.dataset.agentTopic = topic;
  el.setAttribute('aria-label', 'Your agent');
  el.innerHTML = `<div class="agent-status" role="status"></div>
    <div class="agent-left" role="status"></div>
    <div class="agent-messages" role="log" aria-label="Messages with your agent"></div>
    <form class="agent-form">
      <textarea rows="2" aria-label="Message to your agent" placeholder="Ask your agent, or tell it what to do"></textarea>
      <button type="submit" class="ghost-btn">Send</button>
    </form>
    <div class="agent-error" role="alert"></div>`;
  const [form, text, error] = ['form', 'textarea', '.agent-error'].map((s) => el.querySelector(s));
  const send = form.querySelector('button');
  form.addEventListener('submit', async (e) => {
    e.preventDefault();
    const words = text.value.trim();
    if (!words || send.disabled) return;
    send.disabled = true;
    error.textContent = '';
    try {
      await apiPost('/api/v1/me/messages', { topic, text: words });
      text.value = '';
      await refreshAgentBox(el);
    } catch (err) {
      error.textContent = `Not sent: ${err.message}`;
    } finally {
      send.disabled = false;
    }
  });
  text.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && !e.shiftKey && !e.isComposing) {
      e.preventDefault();
      form.requestSubmit();
    }
  });
  el.addEventListener('click', async (e) => {
    const copy = e.target.closest('[data-agent-copy]');
    if (copy) copy.textContent = (await copyText(copy.dataset.agentCopy)) === false ? 'Select and copy it' : 'Copied';
  });
  return el;
}

// Puts html in el only when it changed, so that a selection or a pressed button in it stays.
function setHtmlOnce(el, html) {
  if (el.shownHtml === html) return false;
  el.shownHtml = html;
  el.innerHTML = html;
  return true;
}

async function refreshAgentBox(el) {
  try {
    if (!(await hasPerson())) return;
    const [agent, { messages, left }] = await Promise.all([
      apiGet('/api/v1/me/agent'),
      apiGet(`/api/v1/me/messages?topic=${encodeURIComponent(el.dataset.agentTopic)}`),
    ]);
    setHtmlOnce(el.querySelector('.agent-status'), agentStatusHtml(agent));
    setHtmlOnce(el.querySelector('.agent-left'), agentLeftHtml(left));
    const log = el.querySelector('.agent-messages');
    if (setHtmlOnce(log, agentMessagesHtml(messages || []))) log.scrollTop = log.scrollHeight;
    el.classList.remove('hidden');
  } catch (err) {
    // the sign-in ended while the page was open: there is no agent to speak of. Anything else is tried again.
    if (err.status === 401) el.classList.add('hidden');
  }
}

function mountAgentBoxes(root) {
  for (const place of root.querySelectorAll?.('[data-agent-box]') || []) {
    const topic = place.dataset.agentBox;
    const known = agentBoxes.get(topic);
    const el = known || newAgentBox(topic);
    agentBoxes.set(topic, el);
    place.replaceWith(el);
    if (el.hadFocus) el.querySelector('textarea').focus();
    refreshAgentBox(el);
  }
}

// Before a page is drawn again: which box is being written in.
function keepAgentFocus() {
  for (const el of agentBoxes.values()) el.hadFocus = el.contains(document.activeElement) && document.activeElement.tagName === 'TEXTAREA';
}

function pollAgentBoxes() {
  setInterval(() => {
    if (document.hidden) return;
    for (const el of agentBoxes.values()) if (el.isConnected && !el.classList.contains('hidden')) refreshAgentBox(el);
  }, AGENT_POLL_MS);
}

// --- View 3: Theories (Summary + Relevant Benchmarks Accordion) ---

const theoryDetailsCache = {};
const expandedTheories = new Set();

function syncFlyoverBackdrop() {
  const bd = document.getElementById('detail-flyover-backdrop');
  if (!bd) return;
  const anyOpen =
    !document.getElementById('benchmark-detail-pane').classList.contains('hidden') ||
    !document.getElementById('theory-detail-pane').classList.contains('hidden') ||
    !document.getElementById('help-flyover-pane').classList.contains('hidden') ||
    !document.getElementById('run-outcomes-pane').classList.contains('hidden');
  bd.classList.toggle('hidden', !anyOpen);
}

function closeAllDetailFlyovers() {
  state.selectedBenchmarkId = null;
  document.getElementById('benchmarks-split')?.classList.remove('with-detail');
  document.getElementById('benchmark-detail-pane')?.classList.add('hidden');
  document.querySelectorAll('#controls-matrix-wrap .selected').forEach((r) => r.classList.remove('selected'));

  state.selectedTheoryId = null;
  document.getElementById('theory-detail-pane')?.classList.add('hidden');
  document.getElementById('help-flyover-pane')?.classList.add('hidden');

  state.selectedRunId = null;
  document.getElementById('runs-split')?.classList.remove('with-detail');
  document.getElementById('run-outcomes-pane')?.classList.add('hidden');
  document.querySelectorAll('#runs-table-wrap tr.selected').forEach((r) => r.classList.remove('selected'));

  syncFlyoverBackdrop();
}

function renderAdviceCells(advice) {
  function row(cell, stateLabel) {
    // Title: only the parts that tell cells apart ('unversioned' and 'all' are the defaults).
    const key = [cell.benchmark_id, cell.benchmark_rev, cell.model_family,
      cell.instrument && cell.instrument !== 'unversioned' ? cell.instrument : '',
      cell.task_subset && cell.task_subset !== 'all' ? cell.task_subset : '']
      .filter(Boolean).join(' / ');
    const verdict = cell.verdict || stateLabel || '';
    const vcls = /ACCEPT/i.test(verdict) ? 'adv-accept' : /REJECT/i.test(verdict) ? 'adv-reject' : 'adv-wait';
    // Kept visible: things that change how to read the verdict.
    const flags = [];
    if (cell["harm-unexplained"]) flags.push('harm-unexplained');
    if (cell.saturated) flags.push('saturated');
    if (stateLabel && cell.verdict) flags.push(stateLabel);
    // Everything else goes behind "details".
    const labels = [cell.validity].filter(Boolean);
    if (cell.interleaved === 'legacy-reused') labels.push('reused-control');
    else if (typeof cell.interleaved === 'boolean') labels.push(`interleaved: ${cell.interleaved}`);
    if (cell.saturated) labels.push(`headroom ${fmtNum(cell.headroom)}`);
    if (cell.excluded_invalid) {
      const { treatment, control, by_cause } = cell.excluded_invalid;
      labels.push(`excluded_invalid: ${treatment} treatment, ${control} control`);
      for (const [cause, count] of Object.entries(by_cause || {})) labels.push(`${cause}: ${count}`);
    }
    if (cell.question_tags) {
      for (const [question, count] of Object.entries(cell.question_tags)) labels.push(`${question}: ${count}`);
    }
    if (cell.timed_out) labels.push(`timed_out: ${cell.timed_out.treatment} treatment, ${cell.timed_out.control} control`);
    if (cell.treatment_run_ids?.length) labels.push(cell.treatment_run_ids.join(', '));
    const details = labels.length
      ? `<details class="adv-details"><summary>details</summary><div class="chip-list">${labels.map((label) => `<span class="mini-chip">${esc(label)}</span>`).join('')}</div></details>`
      : '';
    return `<div class="detail-item"><div class="adv-head"><strong>${esc(key)}</strong>${verdict ? `<span class="adv-verdict ${vcls}">${esc(verdict)}</span>` : ''}${flags.map((f) => `<span class="mini-chip">${esc(f)}</span>`).join('')}</div>${progressBarHtml(cell.progress)}${details}</div>`;
  }
  return [
    ...(advice.cells || []).map((c) => row(c)),
    ...(advice.out_of_scope_cells || []).map((c) => row(c, 'out of scope')),
    ...(advice.no_interleaved_control || []).map((c) => row(c, 'no_interleaved_control')),
  ].join('') || '<div class="detail-box muted">No rule-advice cells.</div>';
}

async function openTheoryFlyover(theoryId) {
  closeAllDetailFlyovers();
  const thMeta = findById(state.theories, 'theory_id', theoryId);
  if (thMeta) theoryId = thMeta.theory_id;
  state.selectedTheoryId = theoryId;
  syncUrl(true);
  const pane = document.getElementById('theory-detail-pane');
  pane.classList.remove('hidden');
  syncFlyoverBackdrop();
  if (!thMeta && (state.theories || []).length > 0) {
    pane.innerHTML = `<div class="detail-header"><h3>${esc(theoryId)}</h3><button class="icon-btn" type="button" data-close-theory-detail aria-label="Close">✕</button></div>${noSuchHtml('theory', theoryId)}`;
    return;
  }
  pane.innerHTML = `<div class="empty-state">Loading ${esc(theoryId)}…</div>`;

  try {
    const path = `/api/v1/theories/${encodeURIComponent(theoryId)}`;
    const [data, advice] = await Promise.all([
      apiGet(`${path}/results`),
      apiGet(`${path}/rule-advice`),
    ]);
    const th = data.theory || thMeta || { theory_id: theoryId, name: theoryId, hypothesis: '', status: 'testing' };
    const relevantBenches = (thMeta && thMeta.relevant_benchmarks) || data.question_benchmarks || [];
    const logs = data.logs || [];
    const runs = data.runs || [];
    const allModels = [...new Set((data.models && data.models.length ? data.models : runs.map((r) => r.model)).filter(Boolean))];
    const ownerQ = (state.questions || []).find((q) => q.question_id === th.owner_question_id) || null;
    const baselineModel = (ownerQ && ownerQ.baseline && ownerQ.baseline.model) || null;
    const shortM = (mid) => (MODELS.find((m) => m.id === mid) || {}).short || mid;
    const drawerModelChip = (mid) => {
      if (!baselineModel || mid === baselineModel) {
        return `<span class="mini-chip">${esc(shortM(mid))}</span>`;
      }
      return `<span class="mini-chip" style="border-color:rgba(192,132,252,0.55);background:rgba(168,85,247,0.18);color:#e9d5ff;" title="Non-baseline model (${esc(mid)}) vs ${esc(baselineModel)}">${esc(shortM(mid))}</span>`;
    };

    // Collect code URL from theory or newest run's code_ref (same source as Questions view)
    const codeRef = latestCodeRefs(runs).byTheory[theoryId] || null;
    const codeUrl = httpUrl(th.code_url) || httpUrl(codeRef && codeRef.url) || '';
    const codeTip = codeRef ? `${codeRef.repo || ''}@${codeRef.commit || ''}${codeRef.path ? ` ${codeRef.path}` : ''}` : codeUrl;

    // Identify unique (benchmark_id, model) pairs that actually have runs for this theory
    const pairKeySet = new Set();
    const ranPairs = [];
    for (const r of runs) {
      if (!r.benchmark_id || !r.model) continue;
      const k = `${r.benchmark_id}::${r.model}`;
      if (!pairKeySet.has(k)) {
        pairKeySet.add(k);
        ranPairs.push({ bid: r.benchmark_id, model: r.model });
      }
    }

    // Fetch rankings (prefer log_gap_score for split violins) for each ran (benchmark, model) + baseline CONTROL when cross-model
    const baselineCtrlCache = {};
    const neededBaselineBids = new Set();
    for (const { bid, model } of ranPairs) {
      if (baselineModel && model !== baselineModel) neededBaselineBids.add(bid);
    }
    await Promise.all(
      [...neededBaselineBids].map(async (bid) => {
        const b = state.benchmarks.find((x) => x.benchmark_id === bid);
        if (!b) return;
        const hasLogGap = (b.scorers || []).some((s) => s.scorer_id === 'log_gap_score');
        const sid = hasLogGap ? 'log_gap_score' : b.official_scorer;
        try {
          const br = await fetchBenchmarkRanking(b.benchmark_id, sid, baselineModel);
          baselineCtrlCache[bid] = (br && br.control_values || []).filter((v) => Number.isFinite(v));
        } catch {
          baselineCtrlCache[bid] = [];
        }
      })
    );

    const activeResults = await Promise.all(
      ranPairs.map(async ({ bid, model }) => {
        const b = state.benchmarks.find((x) => x.benchmark_id === bid);
        if (!b) return { bid, model, bench: null, row: null, ranking: null, isLogGap: false };
        const hasLogGap = (b.scorers || []).some((s) => s.scorer_id === 'log_gap_score');
        const sid = hasLogGap ? 'log_gap_score' : b.official_scorer;
        try {
          const ranking = await fetchBenchmarkRanking(b.benchmark_id, sid, model);
          const row = (ranking.rankings || []).find((r) => r.theory_id === theoryId) || null;
          return { bid, model, bench: b, row, ranking, isLogGap: hasLogGap };
        } catch {
          return { bid, model, bench: b, row: null, ranking: null, isLogGap: hasLogGap };
        }
      })
    );

    const ranBidSet = new Set(ranPairs.map((p) => p.bid));
    const activeRan = activeResults.filter((x) => x.row && (!x.bench || x.bench.status === 'active'));
    const inactiveRan = activeResults.filter((x) => x.row && x.bench && x.bench.status !== 'active');
    const unrunActiveBids = relevantBenches.filter((bid) => {
      if (ranBidSet.has(bid)) return false;
      const b = state.benchmarks.find((x) => x.benchmark_id === bid);
      return !b || b.status === 'active';
    });
    const excludedBids = relevantBenches.filter((bid) => {
      const b = state.benchmarks.find((x) => x.benchmark_id === bid);
      return b && b.status !== 'active';
    });

    const renderResultCard = ({ bid, model, bench, row, ranking, isLogGap }) => {
      const ownCtrl = (ranking && ranking.control_values || []).filter((v) => Number.isFinite(v));
      const ctrlVals = (baselineModel && model !== baselineModel && baselineCtrlCache[bid]?.length)
        ? baselineCtrlCache[bid]
        : ownCtrl;
      const armVals = (row.treatment_values || []).filter((v) => Number.isFinite(v));
      const dist = compareDistributions(ctrlVals, armVals, ranking ? ranking.direction : 'higher');
      const pStr = dist.pValue !== null ? `p=${dist.pValue < 0.001 ? '<0.001' : dist.pValue.toFixed(2)}` : 'p=?';
      const dStr = dist.cliffsDelta !== null ? `Cliff's δ=${fmtSigned(dist.cliffsDelta, 2)}` : "Cliff's δ=?";
      const st = splitViolinConfidenceStyle(row.verdict, dist.pValue);
      const violinHtml = isLogGap && ctrlVals.length && armVals.length
        ? `<div style="margin-top:4px;">${renderControlAlignedSplitViolinSvg(ctrlVals, armVals, st.color, st.opacity, 360, 38)}</div>`
        : '';
      const rangeStr = isLogGap && armVals.length
        ? `${(Math.min(...armVals) * 100).toFixed(0)}–${(Math.max(...armVals) * 100).toFixed(0)}%`
        : (armVals.length > 1 ? `[${fmtCompactNum(Math.min(...armVals))} – ${fmtCompactNum(Math.max(...armVals))}]` : (armVals.length === 1 ? fmtCompactNum(armVals[0]) : '—'));
      return `<div class="theory-violin-item">
        <div class="detail-item-head">
          <div style="display:flex;align-items:center;gap:6px;flex-wrap:wrap;">
            <button type="button" class="diff-link-btn" style="font-size:12px;" data-open-benchmark-view="${esc(bid)}" data-open-benchmark-model="${esc(model)}" data-open-benchmark-theory="${esc(theoryId)}">${esc(bid)} ↗</button>
            ${drawerModelChip(model)}
            ${bench && bench.status !== 'active' ? `<span class="status-pill ${statusClass(bench.status)}">${esc(bench.status)}</span>` : ''}
          </div>
          <div style="display:flex;gap:6px;align-items:center;">
            ${verdictPillHtml(row.verdict, true)}
          </div>
        </div>
        ${violinHtml}
        <div class="detail-item-body num" style="font-size:11.5px;">n=${row.n_treatment} · ${rangeStr}${dist.pValue !== null ? ` · ${pStr} · ${dStr}` : ''}</div>
      </div>`;
    };

    const resultsHtml = [...activeRan, ...inactiveRan].length > 0
      ? [...activeRan, ...inactiveRan].map(renderResultCard).join('')
      : `<div class="detail-box muted">No scored benchmark runs recorded yet across any model.</div>`;

    const chipStrips = [];
    if (unrunActiveBids.length > 0) {
      chipStrips.push(`<div class="theory-chip-strip"><span>Not yet run (${unrunActiveBids.length}):</span> ${unrunActiveBids.map((bid) => `<button type="button" class="diff-link-btn" style="padding:1px 6px;font-size:11px;" data-open-benchmark-view="${esc(bid)}" data-open-benchmark-theory="${esc(theoryId)}">${esc(bid)}</button>`).join(' ')}</div>`);
    }
    if (excludedBids.length > 0) {
      chipStrips.push(`<div class="theory-chip-strip" style="opacity:0.75;"><span>Quarantined / saturated (${excludedBids.length}):</span> ${excludedBids.map((bid) => `<span class="mini-chip muted">${esc(bid)}</span>`).join(' ')}</div>`);
    }

    const logsHtml = logs
      .map((l) => {
        const kindCls = ['note', 'autopsy', 'decision', 'link'].includes(l.kind) ? `kind-${l.kind}` : 'kind-note';
        const runChips = (l.run_ids || []).map((rid) => `<span class="mini-chip">${esc(rid)}</span>`).join('');
        return `<div class="detail-item">
          <div class="detail-item-head">
            <span class="kind-pill ${kindCls}">${esc(l.kind)}</span>
            <span class="muted" style="font-size:11px;">${esc(l.author)} · ${fmtIsoShort(l.created_at)}</span>
          </div>
          <div class="detail-item-body">${esc(l.body)}</div>
          ${runChips ? `<div class="chip-list">${runChips}</div>` : ''}
        </div>`;
      })
      .join('');

    if (state.selectedTheoryId !== theoryId) return;
    pane.innerHTML = `
      <div class="detail-header">
        <div>
          <div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap;">
            <h3 style="margin:0;">${esc(th.theory_id)}</h3>
            <span class="status-pill ${statusClass(th.status)}">${esc(th.status)}</span>
            ${th.owner_question_id ? `<button type="button" class="mini-chip" style="cursor:pointer;color:var(--accent);border-color:rgba(56,189,248,0.4);" data-open-question="${esc(th.owner_question_id)}">${esc(th.owner_question_id)} ↗</button>` : '<span class="mini-chip muted">Unassigned</span>'}
          </div>
          <div style="margin-top:6px;font-weight:650;font-size:15.5px;line-height:1.3;">${esc(th.name)}</div>
          <div style="margin-top:8px;display:flex;gap:6px;flex-wrap:wrap;align-items:center;">
            ${allModels.map(drawerModelChip).join('')}
            <span class="mini-chip">${runs.length} run${runs.length === 1 ? '' : 's'}</span>
            ${copyLinkButtonHtml(entityLink({ tab: 'theories', theory: th.theory_id }), 'theory')}
          </div>
          ${th.reference_url || codeUrl ? `<div class="theory-drawer-links">
            ${th.reference_url ? `<a href="${esc(th.reference_url)}" target="_blank" rel="noopener noreferrer" class="mini-chip" style="color:#7dd3fc;border-color:rgba(56,189,248,0.45);text-decoration:none;">Paper ↗</a>` : ''}
            ${codeUrl ? `<a href="${esc(codeUrl)}" target="_blank" rel="noopener noreferrer" class="mini-chip" style="color:#a7f3d0;border-color:rgba(52,211,153,0.45);text-decoration:none;" title="${esc(codeTip)}">Code ↗</a>` : ''}
          </div>` : ''}
        </div>
        <button class="icon-btn" type="button" data-close-theory-detail aria-label="Close">✕</button>
      </div>

      <div class="detail-section">
        <h4>Hypothesis &amp; Mechanism</h4>
        <div class="detail-box" style="line-height:1.55;">${esc(th.hypothesis || 'No detailed explanation recorded yet.')}</div>
        ${th.reference_citation ? `<div class="muted" style="font-size:12px;margin-top:8px;line-height:1.45;"><strong>Citation:</strong> ${esc(th.reference_citation)}</div>` : ''}
      </div>

      <div class="detail-section">
        <h4>Benchmark Results (${[...activeRan, ...inactiveRan].length})</h4>
        <div class="detail-list">${resultsHtml}</div>
        ${chipStrips.length ? `<div style="display:flex;flex-direction:column;gap:6px;margin-top:10px;">${chipStrips.join('')}</div>` : ''}
      </div>

      <div class="detail-section">
        <h4>Experiment Logs &amp; Autopsies (${logs.length})</h4>
        <div class="detail-list">${logsHtml || '<div class="detail-box muted">No logs attached yet.</div>'}</div>
      </div>

      <details class="detail-section">
        <summary>Rule advice</summary>
        <div class="detail-list" style="margin-top:8px;">${renderAdviceCells(advice)}</div>
      </details>

      ${runs.length ? `<details class="detail-section">
        <summary>All Runs (${runs.length})</summary>
        <div class="table-scroll" style="margin-top:8px;">
          <table class="data-table"><thead><tr><th>Run ID</th><th>Benchmark</th><th>Model</th><th>Status</th></tr></thead>
          <tbody>${runs.map((r) => `<tr><td class="mono" style="font-size:11.5px;">${esc(r.run_id)}</td><td class="mono">${esc(r.benchmark_id)}</td><td>${drawerModelChip(r.model)}</td><td><span class="status-pill ${statusClass(r.status)}">${esc(r.status)}</span></td></tr>`).join('')}</tbody></table>
        </div>
      </details>` : ''}

      <details class="detail-section">
        <summary>Change status</summary>
        <form class="detail-list" style="margin-top:8px;">
          <label>Status <select name="status">${['testing', 'accepted', 'rejected', 'inconclusive', 'retired']
            .filter((status) => status !== th.status).map((status) => `<option>${status}</option>`).join('')}</select></label>
          <label>Author <input name="author" required></label>
          <label>Run IDs (comma or space separated) <input name="runs"></label>
          <label>Reason <textarea name="reason" required></textarea></label>
          <label>Cross-model comparison (optional) <input name="comparison"></label>
          <button type="submit" class="mini-chip">Change status</button>
          <output role="alert"></output>
        </form>
      </details>
    `;
    const form = pane.querySelector('form');
    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      const fields = new FormData(form);
      const submit = form.querySelector('button');
      submit.disabled = true;
      try {
        await apiPost('/api/v1/theories', {
          theory_id: theoryId, name: th.name, status: fields.get('status'),
          status_log: { author: fields.get('author'), body: fields.get('reason'),
            run_ids: fields.get('runs').trim().split(/[\s,]+/).filter(Boolean),
            comparison: fields.get('comparison') },
        });
        if (state.selectedTheoryId === theoryId) await openTheoryFlyover(theoryId);
      } catch (err) {
        form.querySelector('output').textContent = err.message;
      } finally {
        submit.disabled = false;
      }
    });
  } catch (err) {
    if (state.selectedTheoryId !== theoryId) return;
    pane.innerHTML = `<div class="detail-header"><h3>${esc(theoryId)}</h3><button class="icon-btn" type="button" data-close-theory-detail>✕</button></div><div class="error-banner">${esc(err.message)}</div>`;
  }
}

function scorerLinkHtml(id, label) {
  return `<a href="#" class="scorer-link" data-open-scorer="${esc(id)}" title="How ${esc(id)} calculates its score">${esc(label || id)}</a>`;
}

function scorerScaleText(s) {
  const lower = s.direction === 'lower';
  if (s.floor_kind === 'fixed') {
    return 'fixed: ' + fmtCompactNum(s.floor) + ' (meaningful zero) to ' + fmtCompactNum(s.ceiling) + ' (ceiling)' + (lower ? ', lower is better' : '');
  }
  if (s.floor_kind === 'data_dependent') return 'data dependent: each run reports its own floor and ceiling';
  return 'no meaningful zero or ceiling, so no progress bar';
}

// ---- Scorers tab: a list on the left, one structured page per scorer on the right ----

function scCode(t) { return '<code class="sc-code">' + esc(t) + '</code>'; }

function scTableHtml(head, rows) {
  return '<table class="data-table sc-table"><thead><tr>' + head.map((h) => '<th>' + esc(h) + '</th>').join('') + '</tr></thead><tbody>' +
    rows.map((r) => '<tr>' + r.map((c, i) => '<td' + (i === 0 ? ' class="sc-field"' : '') + '>' + (i === 0 ? scCode(c) : (i === 1 ? '<span class="sc-type">' + esc(c) + '</span>' : esc(c))) + '</td>').join('') + '</tr>').join('') +
    '</tbody></table>';
}

function scScaleBarHtml(s) {
  const lower = s.direction === 'lower';
  let left = '', right = '', note = '';
  if (s.floor_kind === 'fixed') {
    left = fmtCompactNum(s.floor); right = fmtCompactNum(s.ceiling);
    note = 'The scorer declares its own meaningful zero and ceiling' + (lower ? '; lower is better, so the scale runs from the larger number down to the smaller one.' : '.');
  } else if (s.floor_kind === 'data_dependent') {
    left = 'floor'; right = 'ceiling';
    note = 'The floor and ceiling depend on the items scored, so every run reports its own.';
  } else {
    left = '0'; right = '∞';
    note = 'No meaningful zero or ceiling: the score has no progress bar.';
  }
  return '<div class="sc-scale"><div class="sc-scale-bar ' + (s.floor_kind === 'none' ? 'open' : '') + '"></div>' +
    '<div class="sc-scale-ends"><span><b>' + esc(left) + '</b>' + (s.floor_kind === 'fixed' ? ' zero' : '') + '</span><span>' + (lower ? '← lower is better' : 'higher is better →') + '</span><span><b>' + esc(right) + '</b>' + (s.floor_kind === 'fixed' ? ' ceiling' : '') + '</span></div>' +
    '<div class="muted" style="font-size:12px;margin-top:4px;">' + esc(note) + '</div></div>';
}

function scFlowHtml(s, doc) {
  const ins = (doc.inputs || []).map((i) => '<span class="sc-chip">' + esc(i.field) + '</span>').join('');
  const steps = (doc.steps || []).map((st, i) => '<div class="sc-flow-step"><b>' + (i + 1) + '</b> ' + esc(st.title) + '</div>').join('');
  const outs = (doc.outputs || []).map((o) => '<span class="sc-chip out">' + esc(o.field) + '</span>').join('');
  return '<div class="sc-flow">' +
    '<div class="sc-flow-box"><div class="sc-flow-h">Goes in</div>' + ins + '</div><div class="sc-flow-arrow">→</div>' +
    '<div class="sc-flow-box wide"><div class="sc-flow-h">Calculation</div>' + steps + '</div><div class="sc-flow-arrow">→</div>' +
    '<div class="sc-flow-box"><div class="sc-flow-h">Comes out</div>' + outs + '</div></div>';
}

function scorerPageHtml(s) {
  const doc = s.doc && typeof s.doc === 'object' ? s.doc : {};
  const used = (s.benchmarks || []).map((b) => '<a href="#" class="scorer-link" data-open-benchmark-detail="' + esc(b.benchmark_id) + '">' + esc(b.benchmark_id) + '</a>' + (b.official ? ' <span class="muted" title="official scorer">★</span>' : '')).join(', ');
  const stepsHtml = (doc.steps || []).map((st, i) => '<li class="sc-step"><div class="sc-step-n">' + (i + 1) + '</div><div class="sc-step-body"><div class="sc-step-t">' + esc(st.title) + '</div><div class="sc-step-x">' + esc(st.text || '') + '</div>' +
    (st.formula ? '<pre class="sc-formula">' + esc(st.formula) + '</pre>' : '') + '</div></li>').join('');
  const edge = (doc.edge_cases || []).map((e) => '<li>' + esc(e) + '</li>').join('');
  const hasDoc = !!(doc.steps && doc.steps.length);
  return '<div class="sc-head"><div class="sc-title">' + esc(s.scorer_id) + '</div>' + copyLinkButtonHtml(entityLink({ tab: 'scorers', model: state.model, scorer: s.scorer_id }), 'scorer') +
      '<span class="dir-pill">' + (s.direction === 'lower' ? '↓ lower is better' : '↑ higher is better') + '</span>' +
      (s.unit ? '<span class="mini-chip">' + esc(s.unit) + '</span>' : '') +
      (s.plugin_found === false ? '<span class="mini-chip">plugin missing</span>' : '') + '</div>' +
    '<p class="sc-tagline">' + esc(doc.tagline || s.description || '') + '</p>' +
    (hasDoc ? scFlowHtml(s, doc) : '<div class="detail-box muted">This scorer has not published a structured page yet. Its <code>--describe</code> output needs a <code>doc</code> object.' + (s.explanation ? '<p>' + esc(s.explanation) + '</p>' : '') + '</div>') +
    (doc.example ? '<h3 class="sc-h">Try it</h3><p class="muted" style="margin:0 0 8px;font-size:12.5px;">Click a result or change a number below. The real scorer plugin runs on exactly what you see, and you get its input and its output back.</p><div id="sc-try"></div>' : '') +
    (hasDoc ? '<h3 class="sc-h">What goes in</h3>' + scTableHtml(['Field', 'Type', 'What it is used for'], (doc.inputs || []).map((i) => [i.field, i.type || '', i.meaning || ''])) : '') +
    (hasDoc ? '<h3 class="sc-h">How it is calculated</h3><ol class="sc-steps">' + stepsHtml + '</ol>' : '') +
    (hasDoc ? '<h3 class="sc-h">What comes out</h3>' + scTableHtml(['Field', 'Type', 'Meaning'], (doc.outputs || []).map((o) => [o.field, o.type || '', o.meaning || ''])) : '') +
    '<h3 class="sc-h">Scale</h3>' + scScaleBarHtml(s) +
    (edge ? '<h3 class="sc-h">Edge cases</h3><ul class="sc-edge">' + edge + '</ul>' : '') +
    '<h3 class="sc-h">Used by (' + (s.benchmarks || []).length + ')</h3><p class="scorer-explain">' + (used || '<span class="muted">no benchmark</span>') + '</p>';
}

// The editable example: items down the side, one column per run, every cell one outcome.
function scModelFromExample(ex) {
  const cellOf = (v, j) => (ex.cell === 'status' ? (v[j] === 'p' ? 'p' : 'f') : String(v[j]));
  const items = (ex.items || []).map((it) => ({ id: it.id, split: it.split || '', weight: it.weight === undefined ? '' : it.weight, category: it.category || '' }));
  const col = (kind, label, v) => ({ kind, label, cells: items.map((_, j) => cellOf(v, j)) });
  return {
    cell: ex.cell, attrs: ex.attrs || [], benchmark: ex.benchmark || null, items,
    cols: [...(ex.control || []).map((v, i) => col('control', 'C' + (i + 1), v)), ...(ex.runs || []).map((v, i) => col('run', 'M' + (i + 1), v))],
  };
}

function scBuildPayload(model) {
  const runOf = (c) => ({
    run_id: c.label,
    outcomes: model.items.map((it, j) => {
      const o = { item_id: it.id };
      if (model.attrs.includes('split') && it.split) o.split = it.split;
      if (model.attrs.includes('weight') && it.weight !== '' && it.weight !== null) o.weight = Number(it.weight);
      if (model.attrs.includes('category') && it.category) o.category = it.category;
      if (model.cell === 'status') o.status = c.cells[j] === 'p' ? 'passed' : 'failed';
      else { o.status = 'passed'; o.numeric_value = Number(c.cells[j]); }
      return o;
    }),
  });
  return {
    benchmark: model.benchmark || undefined,
    control_runs: model.cols.filter((c) => c.kind === 'control').map(runOf),
    runs: model.cols.filter((c) => c.kind === 'run').map(runOf),
  };
}

function scMatrixHtml(model) {
  const attrHead = model.attrs.map((a) => '<th>' + esc(a) + '</th>').join('');
  const colHead = model.cols.map((c, i) => '<th class="sc-col ' + c.kind + '">' + esc(c.label) + ' <button type="button" class="sc-x" data-sc-del="' + i + '" title="remove this run">×</button><div class="sc-col-kind">' + (c.kind === 'control' ? 'baseline' : 'scored') + '</div></th>').join('');
  const rows = model.items.map((it, j) => {
    const attrs = model.attrs.map((a) => {
      if (a === 'split') return '<td><select data-sc-attr="split" data-sc-row="' + j + '">' + [...new Set(['visible', 'hidden', 'eval', 'train', it.split].filter(Boolean))].map((v) => '<option ' + (v === it.split ? 'selected' : '') + '>' + esc(v) + '</option>').join('') + '</select></td>';
      if (a === 'weight') return '<td><input type="number" step="any" class="sc-in narrow" data-sc-attr="weight" data-sc-row="' + j + '" value="' + esc(String(it.weight)) + '"></td>';
      return '<td><input type="text" class="sc-in" data-sc-attr="' + esc(a) + '" data-sc-row="' + j + '" value="' + esc(String(it[a] || '')) + '"></td>';
    }).join('');
    const cells = model.cols.map((c, i) => model.cell === 'status'
      ? '<td class="sc-cellwrap"><button type="button" class="sc-cell ' + c.cells[j] + '" data-sc-toggle="' + i + ',' + j + '">' + (c.cells[j] === 'p' ? '✓ pass' : '✗ fail') + '</button></td>'
      : '<td class="sc-cellwrap"><input type="number" step="any" class="sc-in narrow" data-sc-num="' + i + ',' + j + '" value="' + esc(c.cells[j]) + '"></td>').join('');
    return '<tr><td class="sc-item">' + esc(it.id) + '</td>' + attrs + cells + '</tr>';
  }).join('');
  return '<div class="sc-matrix-wrap"><table class="sc-matrix"><thead><tr><th>' + (model.cell === 'status' ? 'test' : 'item') + '</th>' + attrHead + colHead + '</tr></thead><tbody>' + rows + '</tbody></table></div>' +
    '<div class="sc-try-actions"><button type="button" class="ghost-btn" data-sc-add="run">+ scored run</button>' +
    '<button type="button" class="ghost-btn" data-sc-add="control">+ baseline run</button>' +
    '<button type="button" class="ghost-btn" data-sc-reset>reset to example</button></div>' +
    '<div id="sc-result" class="sc-result"></div>';
}

function scResultHtml(s, resp) {
  const out = (resp.output && resp.output.scores) || {};
  const runs = (resp.input && resp.input.runs) || [];
  const cards = runs.map((r) => {
    const sc = out[r.run_id];
    if (!sc) return '<div class="sc-rcard"><div class="sc-rname">' + esc(r.run_id) + '</div><div class="muted">no score returned</div></div>';
    const f = sc.floor !== undefined && sc.floor !== null ? sc.floor : (s.floor_kind === 'fixed' ? s.floor : null);
    const c = sc.ceiling !== undefined && sc.ceiling !== null ? sc.ceiling : (s.floor_kind === 'fixed' ? s.ceiling : null);
    let bar = '<div class="muted" style="font-size:11.5px;">no meaningful zero, so no progress bar</div>';
    if (f !== null && c !== null && f !== c) {
      const frac = Math.max(0, Math.min(1, (sc.value - f) / (c - f)));
      bar = '<div class="sc-rbar"><div class="sc-rfill" style="width:' + (frac * 100).toFixed(1) + '%"></div></div><div class="sc-rends"><span>' + fmtCompactNum(f) + '</span><span>' + (frac * 100).toFixed(0) + '% of the way</span><span>' + fmtCompactNum(c) + '</span></div>';
    }
    const det = Object.entries(sc.details || {}).filter(([k]) => k !== 'bounds').map(([k, v]) => '<tr><td class="sc-field">' + scCode('details.' + k) + '</td><td class="mono">' + esc(typeof v === 'object' ? JSON.stringify(v) : String(v)) + '</td></tr>').join('');
    return '<div class="sc-rcard"><div class="sc-rname">' + esc(r.run_id) + '</div><div class="sc-rval">' + esc(String(sc.value)) + '<span class="sc-runit"> ' + esc(s.unit || '') + '</span></div>' + bar +
      (det ? '<table class="sc-rdet">' + det + '</table>' : '') + '</div>';
  }).join('');
  const pretty = (o) => esc(JSON.stringify(o, null, 2));
  return '<div class="sc-rcards">' + cards + '</div>' +
    '<details class="adv-details"><summary>exact input the scorer received</summary><pre class="sc-json">' + pretty(resp.input) + '</pre></details>' +
    '<details class="adv-details"><summary>exact output it printed</summary><pre class="sc-json">' + pretty(resp.output) + '</pre></details>';
}

let scTimer = null;
function scSchedule(s) {
  clearTimeout(scTimer);
  scTimer = setTimeout(() => scRun(s), 200);
}
async function scRun(s) {
  const box = document.getElementById('sc-result');
  if (!box || !state.scModel) return;
  try {
    const resp = await apiPost('/api/v1/scorers/' + encodeURIComponent(s.scorer_id) + '/try', scBuildPayload(state.scModel));
    box.innerHTML = scResultHtml(s, resp);
  } catch (err) {
    box.innerHTML = '<div class="error-banner">' + esc(err.message) + '</div>';
  }
}

function scMountTry(s) {
  const host = document.getElementById('sc-try');
  if (!host || !s.doc || !s.doc.example) return;
  state.scModel = scModelFromExample(s.doc.example);
  const draw = () => { host.innerHTML = scMatrixHtml(state.scModel); scRun(s); };
  draw();
  host.onclick = (e) => {
    const m = state.scModel;
    const t = e.target.closest('[data-sc-toggle]');
    if (t) { const [i, j] = t.dataset.scToggle.split(',').map(Number); m.cols[i].cells[j] = m.cols[i].cells[j] === 'p' ? 'f' : 'p'; t.className = 'sc-cell ' + m.cols[i].cells[j]; t.textContent = m.cols[i].cells[j] === 'p' ? '✓ pass' : '✗ fail'; scSchedule(s); return; }
    const del = e.target.closest('[data-sc-del]');
    if (del) { m.cols.splice(Number(del.dataset.scDel), 1); draw(); return; }
    const add = e.target.closest('[data-sc-add]');
    if (add) {
      const kind = add.dataset.scAdd;
      const same = m.cols.filter((c) => c.kind === kind);
      const src = same[same.length - 1] || m.cols[m.cols.length - 1];
      const label = (kind === 'control' ? 'C' : 'M') + (same.length + 1);
      const col = { kind, label, cells: src ? [...src.cells] : m.items.map(() => (m.cell === 'status' ? 'p' : '0')) };
      const lastOfKind = m.cols.map((c) => c.kind).lastIndexOf(kind);
      m.cols.splice(lastOfKind + 1, 0, col);
      draw(); return;
    }
    if (e.target.closest('[data-sc-reset]')) { state.scModel = scModelFromExample(s.doc.example); draw(); }
  };
  host.oninput = (e) => {
    const m = state.scModel;
    const n = e.target.dataset.scNum;
    if (n) { const [i, j] = n.split(',').map(Number); m.cols[i].cells[j] = e.target.value; scSchedule(s); return; }
    const a = e.target.dataset.scAttr;
    if (a) { m.items[Number(e.target.dataset.scRow)][a] = e.target.value; scSchedule(s); }
  };
}

function scShow(id) {
  const s = id ? findById(state.scorersData, 'scorer_id', id) : (state.scorersData || [])[0];
  if (!s) {
    // A link to a scorer the ledger does not have says so instead of showing another scorer.
    const page = document.getElementById('sc-page');
    if (page && id) page.innerHTML = noSuchHtml('scorer', id, 'Pick one from the list.');
    return;
  }
  state.selectedScorerId = s.scorer_id;
  document.querySelectorAll('[data-pick-scorer]').forEach((b) => b.classList.toggle('active', b.dataset.pickScorer === s.scorer_id));
  document.getElementById('sc-page').innerHTML = scorerPageHtml(s);
  scMountTry(s);
}

async function renderScorersView() {
  const wrap = document.getElementById('scorers-wrap');
  wrap.innerHTML = '<div class="empty-state">Loading scorers…</div>';
  try {
    state.scorersData = (await apiGet('/api/v1/scorers')).scorers || [];
    wrap.innerHTML = '<div class="sc-layout"><nav class="sc-list">' + state.scorersData.map((s) =>
      '<button type="button" class="sc-item-btn" data-pick-scorer="' + esc(s.scorer_id) + '"><span class="mono">' + esc(s.scorer_id) + '</span><span class="muted">' + esc(s.unit || '') + ' · ' + (s.benchmarks || []).length + ' benchmark' + ((s.benchmarks || []).length === 1 ? '' : 's') + '</span></button>').join('') +
      '</nav><div id="sc-page" class="sc-page"></div></div>';
    wrap.querySelectorAll('[data-pick-scorer]').forEach((b) => b.addEventListener('click', () => { scShow(b.dataset.pickScorer); syncUrl(true); }));
    scShow(state.selectedScorerId);
  } catch (err) {
    wrap.innerHTML = '<div class="error-banner">' + esc(err.message) + '</div>';
  }
}

async function renderTheoriesView() {
  const wrap = document.getElementById('theories-matrix-wrap');
  wrap.innerHTML = `<div class="empty-state">Loading theories and supporting benchmarks across all models…</div>`;

  try {
    // Lightweight run scan to find every (benchmark_id, model) pair with non-CONTROL runs + code_ref links
    const runsRes = await fetchAllRuns({}, 'benchmark_id,model,theory_id,arm,status,created_at,code_ref');
    const benchById = {};
    for (const b of state.benchmarks) benchById[b.benchmark_id] = b;

    const runCode = latestCodeRefs(runsRes.runs || []);
    const activePairKeys = new Set();
    const activePairs = [];
    const modelsByTheory = {};
    for (const r of runsRes.runs || []) {
      if (r.theory_id && r.model) {
        if (!modelsByTheory[r.theory_id]) modelsByTheory[r.theory_id] = new Set();
        modelsByTheory[r.theory_id].add(r.model);
      }
      if (!r.theory_id || !r.benchmark_id || !r.model) continue;
      const b = benchById[r.benchmark_id];
      if (!b || b.status === 'quarantined') continue;
      const pk = `${b.benchmark_id}::${r.model}`;
      if (!activePairKeys.has(pk)) {
        activePairKeys.add(pk);
        activePairs.push({ bench: b, model: r.model });
      }
    }

    const benchRankings = await Promise.all(
      activePairs.map(async ({ bench, model }) => {
        try {
          const r = await fetchBenchmarkRanking(bench.benchmark_id, bench.official_scorer, model);
          return { bench, model, ranking: r };
        } catch {
          return { bench, model, ranking: null };
        }
      })
    );

    // Group ONLY relevant (actually run) (benchmark x model) results by theory_id
    const supportByTheory = {};
    for (const { bench, model, ranking } of benchRankings) {
      if (!ranking || !ranking.rankings) continue;
      for (const row of ranking.rankings) {
        if (!supportByTheory[row.theory_id]) supportByTheory[row.theory_id] = [];
        supportByTheory[row.theory_id].push({ bench, model, ranking, row });
      }
    }

    if (state.theories.length === 0) {
      wrap.innerHTML = `<div class="empty-state">No theories registered.</div>`;
      return;
    }

    const verdictRank = { SIGNIFICANT_GAIN: 0, SIGNIFICANT_HARM: 1, NOISE: 2, NEEDS_RUNS: 3 };
    const shortM = (mid) => (MODELS.find((m) => m.id === mid) || {}).short || mid;
    const questionById = {};
    for (const q of state.questions || []) questionById[q.question_id] = q;

    const cardsHtml = state.theories
      .map((t) => {
        const supports = (supportByTheory[t.theory_id] || []).sort(
          (a, b) => (verdictRank[a.row.verdict] ?? 9) - (verdictRank[b.row.verdict] ?? 9) || a.bench.benchmark_id.localeCompare(b.bench.benchmark_id)
        );
        const supportBenchIds = new Set(supports.map((s) => s.bench.benchmark_id));
        const mappedUnrun = (t.relevant_benchmarks || []).filter((bid) => !supportBenchIds.has(bid));
        const isOpen = expandedTheories.has(t.theory_id);
        const ownerQ = t.owner_question_id ? questionById[t.owner_question_id] : null;
        const baselineModel = (ownerQ && ownerQ.baseline && ownerQ.baseline.model) || null;
        const thModels = [...(modelsByTheory[t.theory_id] || [])];
        const codeRef = runCode.byTheory[t.theory_id] || null;
        const codeUrl = httpUrl(t.code_url) || httpUrl(codeRef && codeRef.url) || '';
        const codeTip = codeRef ? `${codeRef.repo || ''}@${codeRef.commit || ''}${codeRef.path ? ` ${codeRef.path}` : ''}` : codeUrl;

        const ranPillsHtml = supports
          .map(({ bench, model, ranking, row }) => {
            const ctrlVals = (ranking && ranking.control_values) || [];
            const armVals = row.treatment_values || [];
            const dist = compareDistributions(ctrlVals, armVals, ranking ? ranking.direction : 'higher');
            const statPart =
              dist.pValue !== null
                ? `<span class="support-pill-delta">p=${dist.pValue.toFixed(2)} · δ=${fmtSigned(dist.cliffsDelta, 2)}</span>`
                : `<span class="support-pill-delta">n=${row.n_treatment}</span>`;
            const mTag = `<span class="muted" style="font-size:10.5px;">${esc(shortM(model))}</span>`;
            return `<span class="support-pill">
              <span class="support-pill-bench">${esc(bench.benchmark_id)}</span>
              ${mTag}
              ${verdictPillHtml(row.verdict, true)}
              ${statPart}
            </span>`;
          })
          .join('');

        const unrunSummaryHtml = mappedUnrun.length > 0
          ? `<span class="theory-unrun-pill" title="Mapped but not yet run: ${esc(mappedUnrun.join(', '))}">+${mappedUnrun.length} unrun</span>`
          : '';

        const pillsHtml =
          ranPillsHtml || unrunSummaryHtml
            ? `${ranPillsHtml}${unrunSummaryHtml}`
            : `<span class="mini-chip muted">No benchmarks mapped yet</span>`;

        const benchTableHtml =
          supports.length > 0
            ? `<div class="table-scroll" style="margin-bottom:14px;">
                <table class="data-table">
                  <thead>
                    <tr>
                      <th>Benchmark</th>
                      <th>Model</th>
                      <th>Status</th>
                      <th>Scorer</th>
                      <th>Verdict</th>
                      <th class="num-col">Δ</th>
                      <th>CI90 [L, U]</th>
                      <th class="num-col">n</th>
                      <th class="num-col">Tokens</th>
                      <th class="num-col">Agent Time</th>
                    </tr>
                  </thead>
                  <tbody>
                    ${supports
                      .map(({ bench, model, row }) => {
                        const deltaCls =
                          row.delta_signed > 0 ? 'pos' : row.delta_signed < 0 ? 'neg' : 'muted';
                        const ciText = row.ci90
                          ? `[${fmtSigned(row.ci90[0], 3)}, ${fmtSigned(row.ci90[1], 3)}]`
                          : '—';
                        const tokRatio =
                          row.token_ratio !== null && row.token_ratio !== undefined
                            ? `${Number(row.token_ratio).toFixed(2)}×`
                            : '—';
                        const isNonBase = baselineModel && model !== baselineModel;
                        const mChip = isNonBase
                          ? `<span class="mini-chip" style="border-color:rgba(192,132,252,0.55);background:rgba(168,85,247,0.18);color:#e9d5ff;">${esc(shortM(model))}</span>`
                          : `<span class="mini-chip">${esc(shortM(model))}</span>`;
                        return `<tr>
                          <td class="mono"><button type="button" class="diff-link-btn" data-open-benchmark-view="${esc(bench.benchmark_id)}" data-open-benchmark-model="${esc(model)}" data-open-benchmark-theory="${esc(t.theory_id)}">${esc(bench.benchmark_id)} ↗</button> <span class="muted">(${esc(bench.version)})</span></td>
                          <td>${mChip}</td>
                          <td><span class="status-pill ${statusClass(bench.status)}">${esc(bench.status)}</span></td>
                          <td class="mono muted">${esc(bench.official_scorer)}</td>
                          <td>${verdictPillHtml(row.verdict, true)}</td>
                          <td class="num num-col ${deltaCls}">${fmtSigned(row.delta_signed, 4)}</td>
                          <td class="num">${ciText}</td>
                          <td class="num num-col">${row.n_treatment}</td>
                          <td class="num num-col">${tokRatio}</td>
                          <td class="num num-col">${fmtTime(row.mean_agent_time_s)}</td>
                        </tr>`;
                      })
                      .join('')}
                  </tbody>
                </table>
              </div>`
            : `<div class="detail-box muted" style="margin-bottom:12px;">No scored runs recorded yet for <code>${esc(t.theory_id)}</code>.</div>`;

        const modelBadgesHtml = thModels
          .map((mid) => {
            const isNonBase = baselineModel && mid !== baselineModel;
            return isNonBase
              ? `<span class="mini-chip" style="font-size:10.5px;border-color:rgba(192,132,252,0.55);background:rgba(168,85,247,0.18);color:#e9d5ff;">${esc(shortM(mid))}</span>`
              : `<span class="mini-chip" style="font-size:10.5px;">${esc(shortM(mid))}</span>`;
          })
          .join('');

        return `<article class="theory-card ${isOpen ? 'expanded' : ''}" data-theory-card="${esc(t.theory_id)}">
          <div class="theory-card-head" data-toggle-theory="${esc(t.theory_id)}">
            <div class="theory-card-main">
              <div class="theory-card-title-row">
                <span class="theory-id">${esc(t.theory_id)}</span>
                <span style="font-weight:650;font-size:14.5px;">${esc(t.name)}</span>
                <span class="status-pill ${statusClass(t.status)}">${esc(t.status)}</span>
                ${t.owner_question_id ? `<button type="button" class="mini-chip" style="cursor:pointer;color:var(--accent);border-color:rgba(56,189,248,0.4);" data-open-question="${esc(t.owner_question_id)}">${esc(t.owner_question_id)}</button>` : ''}
                ${modelBadgesHtml}
                ${t.reference_url ? `<a href="${esc(t.reference_url)}" target="_blank" rel="noopener noreferrer" class="mini-chip" style="color:#7dd3fc;border-color:rgba(56,189,248,0.4);text-decoration:none;" onclick="event.stopPropagation()" title="${esc(t.reference_citation || t.reference_url)}">Paper ↗</a>` : ''}
                ${codeUrl ? `<a href="${esc(codeUrl)}" target="_blank" rel="noopener noreferrer" class="mini-chip" style="color:#a7f3d0;border-color:rgba(52,211,153,0.4);text-decoration:none;" onclick="event.stopPropagation()" title="${esc(codeTip)}">Code ↗</a>` : ''}
                ${t.log_count ? `<span class="mini-chip">${t.log_count} log${t.log_count === 1 ? '' : 's'}</span>` : ''}
              </div>
              <p class="theory-card-hyp">${esc(t.hypothesis || 'No hypothesis recorded.')}</p>
              <div class="theory-support-strip">${pillsHtml}</div>
            </div>
            <div style="display:flex;align-items:center;gap:8px;flex-shrink:0;">
              <button class="ghost-btn" type="button" data-open-theory-flyover="${esc(t.theory_id)}" title="Open full theory explanation &amp; logs in flyover">Details ↗</button>
              <span class="accordion-chevron" aria-hidden="true">▸</span>
            </div>
          </div>
          <div class="theory-card-body ${isOpen ? '' : 'hidden'}" data-theory-body="${esc(t.theory_id)}">
            <div class="detail-section">
              <h4>Scored Benchmark Results (${supports.length})</h4>
              ${benchTableHtml}
            </div>
            <div class="detail-section" data-theory-logs="${esc(t.theory_id)}">
              <h4>Attached Experiment Logs</h4>
              <div class="detail-box muted">${isOpen ? 'Loading logs…' : ''}</div>
            </div>
          </div>
        </article>`;
      })
      .join('');

    wrap.innerHTML = `<div class="theory-accordion-list">${cardsHtml}</div>`;

    for (const tid of expandedTheories) {
      loadTheoryLogsIntoAccordion(tid);
    }
  } catch (err) {
    wrap.innerHTML = `<div class="error-banner">${esc(err.message)}</div>`;
  }
}

async function loadTheoryLogsIntoAccordion(theoryId) {
  const sec = document.querySelector(`[data-theory-logs="${CSS.escape(theoryId)}"]`);
  if (!sec) return;
  const cacheKey = `${theoryId}::all`;
  try {
    const data =
      theoryDetailsCache[cacheKey] ||
      (theoryDetailsCache[cacheKey] = await apiGet(
        `/api/v1/theories/${encodeURIComponent(theoryId)}/results`
      ));
    const logs = data.logs || [];
    const logsHtml = logs
      .map((l) => {
        const kindCls = ['note', 'autopsy', 'decision', 'link'].includes(l.kind)
          ? `kind-${l.kind}`
          : 'kind-note';
        const runChips = (l.run_ids || [])
          .map((rid) => `<span class="mini-chip">${esc(rid)}</span>`)
          .join('');
        return `<div class="detail-item">
          <div class="detail-item-head">
            <span class="kind-pill ${kindCls}">${esc(l.kind)}</span>
            <span class="muted" style="font-size:11px;">${esc(l.author)} · ${fmtIsoShort(l.created_at)}</span>
          </div>
          <div class="detail-item-body">${esc(l.body)}</div>
          ${runChips ? `<div class="chip-list">${runChips}</div>` : ''}
        </div>`;
      })
      .join('');
    sec.innerHTML = `<h4>Attached Experiment Logs (${logs.length})</h4>
      <div class="detail-list">${logsHtml || '<div class="detail-box muted">No logs attached yet.</div>'}</div>`;
  } catch (err) {
    sec.innerHTML = `<h4>Attached Experiment Logs</h4><div class="error-banner">${esc(err.message)}</div>`;
  }
}

// --- Raw Runs Ledger ---

async function renderRunsLedgerView() {
  const wrap = document.getElementById('runs-table-wrap');
  const meta = document.getElementById('runs-meta');
  const queueEl = document.getElementById('runs-planned-queue');
  wrap.innerHTML = `<div class="empty-state">Loading runs for <code>${esc(state.model)}</code>…</div>`;
  const seq = ++state.runsRenderSeq;

  try {
    const planQids =
      state.runsScope === 'completed'
        ? []
        : state.runsQuestionId
          ? [state.runsQuestionId]
          : (state.questions || []).map((q) => q.question_id);

    const [data, plans] = await Promise.all([
      fetchAllRuns({
        model: state.model,
        benchmark_id: state.runsBenchmarkId,
        arm: state.runsArm,
        status: state.runsStatus,
      }),
      planQids.length > 0 ? Promise.all(planQids.map((qid) => fetchQuestionPlan(qid))) : Promise.resolve([]),
    ]);
    if (seq !== state.runsRenderSeq) return;

    if (queueEl) {
      const queueHtml = runsPlannedQueueHtml(plans, {
        questionId: state.runsQuestionId,
        benchmarkId: state.runsBenchmarkId,
        arm: state.runsArm,
        scope: state.runsScope,
      });
      queueEl.innerHTML = queueHtml;
      queueEl.classList.toggle('hidden', !queueHtml);
    }

    let runs = data.runs || [];
    if (state.runsQuestionId) {
      runs = runs.filter((r) => runMatchesQuestion(r, state.runsQuestionId, state.questions));
    }
    if (state.runsScope === 'planned') {
      runs = runs.filter((r) => r.status === 'running');
    } else if (state.runsScope === 'completed') {
      runs = runs.filter((r) => r.status !== 'running');
    }
    if (!state.runsIncludeFailed && !state.runsStatus) {
      runs = runs.filter((r) => r.status === 'ok' || r.status === 'running');
    }
    runs = sortRunsForLedger(runs);

    state.runsShown = runs;
    const runningCount = runs.filter((r) => r.status === 'running').length;
    meta.textContent = `${runs.length} run${runs.length === 1 ? '' : 's'}${runningCount > 0 ? ` (${runningCount} running)` : ''}`;
    if (runs.length === 0) {
      wrap.innerHTML = `<div class="empty-state">${state.runsScope === 'planned' ? 'No runs currently in progress.' : 'No runs match the current filters.'}</div>`;
      return;
    }

    const rowsHtml = runs
      .map((r) => {
        const isSel = state.selectedRunId === r.run_id;
        const isRunning = r.status === 'running';
        return `<tr class="clickable ${isRunning ? 'run-row-running ' : ''}${isSel ? 'selected' : ''}" data-select-run="${esc(r.run_id)}">
          <td class="mono">${esc(r.run_id)}</td>
          <td class="mono">${esc(r.benchmark_id)} <span class="muted">${esc(r.benchmark_rev)}</span></td>
          <td class="mono">${esc(r.arm)}</td>
          <td>${personHtml(r.submitted_by, r.submitted_by_name) || '<span class="muted">—</span>'}</td>
          <td><span class="status-pill ${statusClass(r.status)}">${esc(r.status)}</span></td>
          <td class="num num-col">${fmtTokens(r.tokens)}</td>
          <td class="num num-col">${fmtTime(r.agent_time_s)}</td>
          <td class="num muted">${fmtIsoShort(r.created_at)}</td>
        </tr>`;
      })
      .join('');

    wrap.innerHTML = `<table class="data-table">
      <thead>
        <tr>
          <th>Run ID</th>
          <th>Benchmark</th>
          <th>Arm</th>
          <th>Submitted by</th>
          <th>Status</th>
          <th class="num-col">Tokens</th>
          <th class="num-col">Agent Time</th>
          <th>Created</th>
        </tr>
      </thead>
      <tbody>${rowsHtml}</tbody>
    </table>`;

    if (state.selectedRunId) {
      const selRun = runs.find((r) => r.run_id === state.selectedRunId);
      if (selRun) {
        await renderRunOutcomesPane(selRun);
      }
    }
  } catch (err) {
    wrap.innerHTML = `<div class="error-banner">${esc(err.message)}</div>`;
  }
}

async function renderRunOutcomesPane(runObjOrId) {
  const split = document.getElementById('runs-split');
  const pane = document.getElementById('run-outcomes-pane');
  const runId = typeof runObjOrId === 'string' ? runObjOrId : runObjOrId.run_id;
  // A click passes the id: the row's run (submitter, failure reason, evidence) comes from the ledger list it was in.
  const runMeta = typeof runObjOrId === 'object' ? runObjOrId : (state.runsShown || []).find((r) => r.run_id === runId) || null;

  split.classList.add('with-detail');
  pane.classList.remove('hidden');
  pane.innerHTML = `<div class="empty-state">Loading outcomes for <code>${esc(runId)}</code>…</div>`;

  try {
    const q = state.runOutcomesFilter !== 'all' ? `?status=${encodeURIComponent(state.runOutcomesFilter)}` : '';
    const data = await apiGet(`/api/v1/runs/${encodeURIComponent(runId)}/outcomes${q}`);
    const outcomes = data.outcomes || [];

    const failBanner =
      runMeta && runMeta.failure_reason
        ? `<div class="detail-section">
            <h4>Run Failure Reason${runMeta.failure_category ? ` (${esc(runMeta.failure_category)})` : ''}</h4>
            <div class="detail-box neg">${esc(runMeta.failure_reason)}</div>
          </div>`
        : '';

    const evidenceBanner =
      runMeta && runMeta.evidence_path
        ? `<div class="detail-section">
            <h4>Evidence</h4>
            <div class="detail-box mono" style="user-select:all;">${esc(runMeta.evidence_path)}</div>
          </div>`
        : '';

    const itemsHtml = outcomes
      .map((o) => {
        const valChip =
          o.numeric_value !== null && o.numeric_value !== undefined
            ? `<span class="mini-chip">val=${fmtNum(o.numeric_value, 4)}</span>`
            : '';
        const durChip =
          o.duration_ms !== null && o.duration_ms !== undefined
            ? `<span class="mini-chip">${Number(o.duration_ms).toFixed(1)}ms</span>`
            : '';
        return `<div class="detail-item">
          <div class="detail-item-head">
            <span class="mono"><strong>${esc(o.item_id)}</strong></span>
            <span class="status-pill ${statusClass(o.status)}">${esc(o.status)}</span>
          </div>
          <div class="chip-list" style="margin-top:2px;">
            <span class="mini-chip">${esc(o.split)}</span>
            ${o.category ? `<span class="mini-chip">${esc(o.category)}</span>` : ''}
            ${valChip}
            ${durChip}
          </div>
          ${o.error ? `<pre class="traceback-pre" style="margin-top:8px;">${esc(o.error)}</pre>` : ''}
        </div>`;
      })
      .join('');

    pane.innerHTML = `
      <div class="detail-header">
        <div>
          <h3>${esc(runId)}</h3>
          <div class="subtitle">${data.total_matching} matching outcome${data.total_matching === 1 ? '' : 's'}</div>
          ${runMeta && runMeta.submitted_by ? `<div class="subtitle run-submitter">${personHtml(runMeta.submitted_by, runMeta.submitted_by_name, 'submitted by')}</div>` : ''}
          <div class="subtitle">${copyLinkButtonHtml(entityLink({ tab: 'runs', model: state.model, run: runId }), 'run')}</div>
        </div>
        <button class="icon-btn" type="button" data-close-run-outcomes aria-label="Close">✕</button>
      </div>
      ${evidenceBanner}
      ${failBanner}
      <div class="detail-section">
        <div style="display:flex;gap:6px;margin-bottom:10px;">
          ${['all', 'failed', 'passed']
            .map(
              (f) =>
                `<button type="button" class="ghost-btn ${state.runOutcomesFilter === f ? 'active' : ''}" data-outcomes-filter="${f}" style="${state.runOutcomesFilter === f ? 'background:var(--accent-soft);border-color:rgba(56,189,248,0.5);' : ''}">${f}</button>`
            )
            .join('')}
        </div>
        <div class="detail-list">${itemsHtml || '<div class="detail-box muted">No outcomes matching filter.</div>'}</div>
      </div>
    `;
  } catch (err) {
    const head = `<div class="detail-header"><h3>${esc(runId)}</h3><button class="icon-btn" type="button" data-close-run-outcomes aria-label="Close">✕</button></div>`;
    pane.innerHTML = head + (err.status === 404 ? noSuchHtml('run', runId) : `<div class="error-banner">${esc(err.message)}</div>`);
  }
}

// --- Live SSE Activity Feed & Auto-Refresh ---

function connectSse() {
  const pill = document.getElementById('sse-pill');
  const statusText = document.getElementById('sse-status-text');

  const es = new EventSource('/api/v1/events');

  es.onopen = () => {
    pill.className = 'sse-pill connected';
    statusText.textContent = 'SSE Connected';
    if (state.sseWasDisconnected) {
      state.sseWasDisconnected = false;
      scheduleActiveViewRefresh();
    }
  };

  es.onerror = () => {
    state.sseWasDisconnected = true;
    pill.className = 'sse-pill disconnected';
    statusText.textContent = 'SSE Reconnecting';
  };

  const pulsePill = () => {
    pill.classList.remove('sse-pulse');
    void pill.offsetWidth;
    pill.classList.add('sse-pulse');
  };

  const handleEvent = (type) => (ev) => {
    let payload = {};
    try {
      payload = JSON.parse(ev.data || '{}');
    } catch {
      payload = { raw: ev.data };
    }
    const entry = {
      type,
      ts: new Date().toISOString(),
      payload,
    };
    state.sseEventCount += 1;
    state.sseEvents.unshift(entry);
    if (state.sseEvents.length > 100) state.sseEvents.pop();

    document.getElementById('sse-count-badge').textContent = String(state.sseEventCount);
    pulsePill();
    renderSseFeed();

    scheduleActiveViewRefresh();
  };

  for (const evType of ['run.started', 'run.outcomes', 'run.completed', 'run.updated', 'ledger.updated', 'plan.updated', 'plan.target_reached', 'plan.alert', 'plan.decision_answered']) {
    es.addEventListener(evType, handleEvent(evType));
  }
}

function scheduleActiveViewRefresh() {
  if (state.sseRefreshTimer) clearTimeout(state.sseRefreshTimer);
  state.sseRefreshTimer = setTimeout(async () => {
    state.sseRefreshTimer = null;
    if (state.sseRefreshInFlight) {
      state.sseRefreshPending = true;
      return;
    }
    state.sseRefreshInFlight = true;
    try {
      state.rankingCache = {};
      await loadMetadata();
      await renderActiveView();
      if (state.activeTab === 'benchmarks' && state.selectedBenchmarkId) {
        const fly = document.getElementById('benchmarks-detail-flyover');
        if (fly && !fly.classList.contains('hidden')) {
          await renderBenchmarkDetailPane(state.selectedBenchmarkId);
        }
      }
      if (state.selectedTheoryId) {
        const fly = document.getElementById('theory-detail-flyover');
        if (fly && !fly.classList.contains('hidden')) {
          await openTheoryFlyover(state.selectedTheoryId);
        }
      }
    } catch (err) {
      console.warn('SSE refresh failed:', err);
    } finally {
      state.sseRefreshInFlight = false;
      if (state.sseRefreshPending) {
        state.sseRefreshPending = false;
        scheduleActiveViewRefresh();
      }
    }
  }, 300);
}

function renderSseFeed() {
  const list = document.getElementById('sse-feed-list');
  if (state.sseEvents.length === 0) {
    list.innerHTML = `<div class="empty-state">Waiting for live <code>run.started</code> / <code>run.completed</code> events…</div>`;
    return;
  }
  list.innerHTML = state.sseEvents
    .map((ev) => {
      const cls = ev.type === 'run.completed' ? 'ev-completed' : 'ev-started';
      return `<div class="sse-event-card ${cls}">
        <div class="sse-event-head">
          <span class="sse-event-type">${esc(ev.type)}</span>
          <span class="sse-event-time">${fmtIsoShort(ev.ts)}</span>
        </div>
        <pre class="sse-event-payload">${esc(JSON.stringify(ev.payload, null, 2))}</pre>
      </div>`;
    })
    .join('');
}

function openSseDrawer(open) {
  document.getElementById('sse-drawer').classList.toggle('hidden', !open);
  document.getElementById('sse-drawer-backdrop').classList.toggle('hidden', !open);
}

// --- Navigation & Active View Dispatch ---

async function switchTab(tab) {
  closeAllDetailFlyovers();
  state.activeTab = TABS.includes(tab) ? tab : 'questions';
  tab = state.activeTab;
  syncUrl(true);
  document.querySelectorAll('.nav-tab').forEach((btn) => {
    const active = btn.dataset.tab === tab;
    btn.classList.toggle('active', active);
    btn.setAttribute('aria-selected', String(active));
  });
  document.querySelectorAll('.view-section').forEach((sec) => {
    sec.classList.toggle('active', sec.id === `view-${tab}`);
  });
  await renderActiveView();
}

async function switchSubtab(subtab) {
  closeAllDetailFlyovers();
  state.activeSubtab = subtab;
  document.querySelectorAll('.subtab-btn').forEach((btn) => {
    btn.classList.toggle('active', btn.dataset.subtab === subtab);
  });
  document.querySelectorAll('.subview').forEach((sv) => {
    sv.classList.toggle('active', sv.id === `subview-${subtab}`);
  });
  if (state.activeTab === 'runs') {
    await renderActiveView();
  }
}

async function renderActiveView() {
  if (state.activeTab === 'leaderboard') {
    await renderLeaderboard();
  } else if (state.activeTab === 'questions') {
    await renderQuestionsView();
  } else if (state.activeTab === 'benchmark') {
    await renderBenchmarkSingleView();
  } else if (state.activeTab === 'benchmarks') {
    await renderBenchmarksView();
  } else if (state.activeTab === 'scorers') {
    await renderScorersView();
  } else if (state.activeTab === 'theories') {
    await renderTheoriesView();
  } else if (state.activeTab === 'runs') {
    await renderRunsLedgerView();
  } else if (state.activeTab === 'tokens') {
    await renderTokenUsageView();
  }
}

function fmtTok(n) {
  const v = Number(n || 0);
  if (v >= 1e9) return `${(v / 1e9).toFixed(2)}B`;
  if (v >= 1e6) return `${(v / 1e6).toFixed(2)}M`;
  if (v >= 1e3) return `${(v / 1e3).toFixed(1)}K`;
  return String(Math.round(v));
}

let tuTimeMode = 'day';
let tuBound = false;

function bindTokenUsageFilters() {
  if (tuBound) return;
  tuBound = true;
  ['tu-question', 'tu-benchmark', 'tu-pool', 'tu-model', 'tu-since', 'tu-until', 'tu-include-invalid'].forEach((id) => {
    const el = document.getElementById(id);
    if (el) el.addEventListener('change', () => renderTokenUsageView());
  });
  const reset = document.getElementById('tu-reset');
  if (reset) {
    reset.addEventListener('click', () => {
      ['tu-question', 'tu-benchmark', 'tu-pool', 'tu-model', 'tu-since', 'tu-until'].forEach((id) => {
        const el = document.getElementById(id);
        if (el) el.value = '';
      });
      const inv = document.getElementById('tu-include-invalid');
      if (inv) inv.checked = false;
      renderTokenUsageView();
    });
  }
}

function populateSelectOptions(id, values, current) {
  const el = document.getElementById(id);
  if (!el) return;
  const opts = ['<option value="">All</option>']
    .concat((values || []).map((v) => `<option value="${esc(v)}"${v === current ? ' selected' : ''}>${esc(v)}</option>`));
  el.innerHTML = opts.join('');
}

async function renderTokenUsageView() {
  bindTokenUsageFilters();
  const root = document.getElementById('token-usage-content');
  const meta = document.getElementById('tu-summary-meta');
  if (!root) return;

  const qVal = document.getElementById('tu-question')?.value || '';
  const bVal = document.getElementById('tu-benchmark')?.value || '';
  const pVal = document.getElementById('tu-pool')?.value || '';
  const mVal = document.getElementById('tu-model')?.value || '';
  const sinceVal = document.getElementById('tu-since')?.value || '';
  const untilVal = document.getElementById('tu-until')?.value || '';
  const incInv = Boolean(document.getElementById('tu-include-invalid')?.checked);

  const params = new URLSearchParams();
  if (qVal) params.set('question', qVal);
  if (bVal) params.set('benchmark', bVal);
  if (pVal) params.set('pool', pVal);
  if (mVal) params.set('model', mVal);
  if (sinceVal) params.set('since', sinceVal);
  if (untilVal) params.set('until', untilVal);
  if (incInv) params.set('include_invalid', 'true');

  root.innerHTML = '<div class="card"><div class="muted">Loading token usage…</div></div>';
  const qs = params.toString();
  let data;
  try {
    data = await apiGet(`/api/v1/token-usage${qs ? '?' + qs : ''}`);
  } catch (err) {
    root.innerHTML = `<div class="error-banner">Failed to load token usage: ${esc(err.message || String(err))}</div>`;
    return;
  }

  populateSelectOptions('tu-question', data.available?.questions, qVal);
  populateSelectOptions('tu-benchmark', data.available?.benchmarks, bVal);
  populateSelectOptions('tu-pool', data.available?.pools, pVal);
  populateSelectOptions('tu-model', data.available?.models, mVal);

  const s = data.summary || {};
  const decidedPct = s.decided_share_pct != null ? `${s.decided_share_pct.toFixed(1)}%` : '—';
  if (meta) {
    meta.textContent = `${fmtTok(s.total_tokens)} tokens across ${s.total_runs || 0} runs (${s.runs_with_tokens || 0} with token counts)`;
  }

  const barHtml = (val, maxVal, color = '#4f8cff') => {
    const pct = maxVal > 0 ? Math.max(2, Math.min(100, (100 * val) / maxVal)) : 0;
    return `<div style="background:rgba(255,255,255,0.08);height:8px;border-radius:4px;overflow:hidden;min-width:90px;"><div style="width:${pct.toFixed(1)}%;height:100%;background:${color};"></div></div>`;
  };

  const summaryCard = `
    <div class="card">
      <div style="display:grid;grid-template-columns:repeat(auto-fit,minmax(170px,1fr));gap:12px;">
        <div class="detail-box"><div class="muted" style="font-size:12px;">Total Tokens</div><div style="font-size:22px;font-weight:700;">${fmtTok(s.total_tokens)}</div><div class="muted" style="font-size:11px;">${(s.total_tokens || 0).toLocaleString()} exact${s.invalid_runs ? ` · +${fmtTok(s.invalid_tokens)} invalid (${s.invalid_runs})` : ''}</div></div>
        <div class="detail-box"><div class="muted" style="font-size:12px;">Runs (with tokens)</div><div style="font-size:22px;font-weight:700;">${s.total_runs || 0} <span class="muted" style="font-size:13px;">(${s.runs_with_tokens || 0})</span></div><div class="muted" style="font-size:11px;">${Math.round((s.total_agent_time_s || 0) / 60)} min agent time</div></div>
        <div class="detail-box"><div class="muted" style="font-size:12px;">Avg Tokens / Run</div><div style="font-size:22px;font-weight:700;">${s.tokens_per_run != null ? fmtTok(s.tokens_per_run) : '—'}</div><div class="muted" style="font-size:11px;">denominator: runs with tokens &gt; 0</div></div>
        <div class="detail-box"><div class="muted" style="font-size:12px;">Decided Theory Share</div><div style="font-size:22px;font-weight:700;">${decidedPct}</div><div class="muted" style="font-size:11px;">Decided ${fmtTok(s.decided_tokens)} · Inconclusive ${fmtTok(s.inconclusive_tokens)} · Ctrl ${fmtTok(s.control_tokens)}</div></div>
      </div>
    </div>`;

  // 1. Per Question
  const qRows = (data.by_question || []).map((r) => `
    <tr>
      <td><strong>${esc(r.question_id)}</strong><div class="muted" style="font-size:11px;">${esc(r.title)}</div></td>
      <td class="num">${fmtTok(r.total_tokens)}</td>
      <td class="num">${r.total_runs}</td>
      <td class="num">${r.tokens_per_run != null ? fmtTok(r.tokens_per_run) : '—'}</td>
      <td class="num">${fmtTok(r.decided_tokens)} / ${fmtTok(r.inconclusive_tokens)}</td>
      <td class="num">${r.decided_share_pct != null ? r.decided_share_pct.toFixed(1) + '%' : '—'}</td>
      <td class="num">${fmtTok(r.control_tokens)}</td>
    </tr>`).join('');

  const questionCard = `
    <div class="card">
      <h3>1. Totals per Question</h3>
      <div class="table-wrap"><table class="data-table">
        <thead><tr><th>Question</th><th class="num">Total Tokens</th><th class="num">Runs</th><th class="num">Tokens / Run</th><th class="num">Decided / Inconclusive</th><th class="num">Decided %</th><th class="num">Control Tokens</th></tr></thead>
        <tbody>${qRows || '<tr><td colspan="7" class="muted">No runs match filters.</td></tr>'}</tbody>
      </table></div>
    </div>`;

  // 4. Per Model Pool & Model
  const maxPool = Math.max(1, ...(data.by_pool || []).map((r) => r.total_tokens || 0));
  const poolRows = (data.by_pool || []).map((r) => `
    <tr>
      <td><strong>${esc(r.pool)}</strong><div class="muted" style="font-size:11px;">${esc((r.models || []).join(', '))}</div></td>
      <td class="num">${fmtTok(r.total_tokens)}</td>
      <td class="num">${r.share_pct != null ? r.share_pct.toFixed(1) + '%' : '—'}</td>
      <td>${barHtml(r.total_tokens, maxPool)}</td>
      <td class="num">${r.total_runs}</td>
      <td class="num">${r.tokens_per_run != null ? fmtTok(r.tokens_per_run) : '—'}</td>
      <td class="num">${r.decided_share_pct != null ? r.decided_share_pct.toFixed(1) + '%' : '—'}</td>
    </tr>`).join('');

  const poolCard = `
    <div class="card">
      <h3>2. Per Capacity Pool (Model Family)</h3>
      <div class="table-wrap"><table class="data-table">
        <thead><tr><th>Pool</th><th class="num">Total Tokens</th><th class="num">Share</th><th>Volume</th><th class="num">Runs</th><th class="num">Tokens / Run</th><th class="num">Decided %</th></tr></thead>
        <tbody>${poolRows || '<tr><td colspan="7" class="muted">No runs match filters.</td></tr>'}</tbody>
      </table></div>
    </div>`;

  // 3. Per Benchmark (with control noise)
  const bRows = (data.by_benchmark || []).map((r) => {
    const noise = r.control_n != null
      ? `N=${r.control_n}${r.control_sd != null ? ` · SD=${r.control_sd}` : ''}${r.control_cv_pct != null ? ` · CV=${r.control_cv_pct}%` : ''}${r.variance_band ? ` (${r.variance_band})` : ''}`
      : '—';
    return `
      <tr>
        <td><strong>${esc(r.benchmark_id)}</strong><div class="muted" style="font-size:11px;">${esc(r.official_scorer || '')} · ${esc(r.status || '')}</div></td>
        <td class="num">${fmtTok(r.total_tokens)}</td>
        <td class="num">${r.total_runs}</td>
        <td class="num">${r.tokens_per_run != null ? fmtTok(r.tokens_per_run) : '—'}</td>
        <td class="num">${r.decided_share_pct != null ? r.decided_share_pct.toFixed(1) + '%' : '—'}</td>
        <td>${esc(noise)}</td>
      </tr>`;
  }).join('');

  const benchCard = `
    <div class="card">
      <h3>3. Per Benchmark (with Control Noise)</h3>
      <div class="table-wrap"><table class="data-table">
        <thead><tr><th>Benchmark</th><th class="num">Total Tokens</th><th class="num">Runs</th><th class="num">Tokens / Run</th><th class="num">Decided %</th><th>Control Noise</th></tr></thead>
        <tbody>${bRows || '<tr><td colspan="6" class="muted">No runs match filters.</td></tr>'}</tbody>
      </table></div>
    </div>`;

  // 2. Per Theory (ranked by tokens)
  const tRows = (data.by_theory || []).map((r) => `
    <tr>
      <td><strong>${esc(r.theory_id)}</strong> <span class="muted">${esc(r.name || '')}</span></td>
      <td>${esc(r.question_id || '—')}</td>
      <td><span class="verdict-pill ${r.status === 'accepted' ? 'verdict-gain' : r.status === 'rejected' ? 'verdict-harm' : 'verdict-noise'}">${esc(r.status)}</span></td>
      <td class="num">${fmtTok(r.total_tokens)}</td>
      <td class="num">${r.total_runs}</td>
      <td class="num">${r.tokens_per_run != null ? fmtTok(r.tokens_per_run) : '—'}</td>
      <td class="num">${r.benchmarks_count}</td>
    </tr>`).join('');

  const theoryCard = `
    <div class="card">
      <h3>4. Per Theory (Ranked by Tokens)</h3>
      <div class="table-wrap"><table class="data-table">
        <thead><tr><th>Theory</th><th>Question</th><th>Status</th><th class="num">Total Tokens</th><th class="num">Runs</th><th class="num">Tokens / Run</th><th class="num">Benchmarks</th></tr></thead>
        <tbody>${tRows || '<tr><td colspan="7" class="muted">No theory runs match filters.</td></tr>'}</tbody>
      </table></div>
    </div>`;

  // 5. Over Time (Day / Wave toggle)
  const timeList = tuTimeMode === 'wave' ? (data.over_time?.by_wave || []) : (data.over_time?.by_day || []);
  const maxTime = Math.max(1, ...timeList.map((r) => r.total_tokens || 0));
  const timeRows = timeList.map((r) => `
    <tr>
      <td><strong>${esc(tuTimeMode === 'wave' ? r.wave : r.date)}</strong>${tuTimeMode === 'wave' ? `<div class="muted" style="font-size:11px;">${esc(r.first_date)} → ${esc(r.last_date)}</div>` : ''}</td>
      <td class="num">${fmtTok(r.total_tokens)}</td>
      <td>${barHtml(r.total_tokens, maxTime, '#38bdf8')}</td>
      <td class="num">${r.total_runs}</td>
      <td class="num">${r.tokens_per_run != null ? fmtTok(r.tokens_per_run) : '—'}</td>
      <td class="num">${fmtTok(r.decided_tokens)} / ${fmtTok(r.inconclusive_tokens)} / ${fmtTok(r.control_tokens)}</td>
    </tr>`).join('');

  const timeCard = `
    <div class="card">
      <div style="display:flex;justify-content:space-between;align-items:center;margin-bottom:8px;">
        <h3 style="margin:0;">5. Over Time (${tuTimeMode === 'wave' ? 'By Wave' : 'By Day'})</h3>
        <div class="toolbar-group">
          <button type="button" class="btn-secondary" id="tu-mode-day" ${tuTimeMode === 'day' ? 'disabled' : ''}>By Day</button>
          <button type="button" class="btn-secondary" id="tu-mode-wave" ${tuTimeMode === 'wave' ? 'disabled' : ''}>By Wave</button>
        </div>
      </div>
      <div class="table-wrap"><table class="data-table">
        <thead><tr><th>${tuTimeMode === 'wave' ? 'Wave' : 'UTC Date'}</th><th class="num">Total Tokens</th><th>Volume</th><th class="num">Runs</th><th class="num">Tokens / Run</th><th class="num">Decided / Inconc / Ctrl</th></tr></thead>
        <tbody>${timeRows || '<tr><td colspan="6" class="muted">No runs match filters.</td></tr>'}</tbody>
      </table></div>
    </div>`;

  root.innerHTML = summaryCard + questionCard + poolCard + benchCard + theoryCard + timeCard;
  document.getElementById('tu-mode-day')?.addEventListener('click', () => { tuTimeMode = 'day'; renderTokenUsageView(); });
  document.getElementById('tu-mode-wave')?.addEventListener('click', () => { tuTimeMode = 'wave'; renderTokenUsageView(); });
}

// --- Event Delegation & Init ---

function bindEvents() {
  // Scorer links anywhere in the viewer open the Scorers tab on that scorer; benchmark links there open its detail.
  document.addEventListener('click', async (e) => {
    const sc = e.target.closest('[data-open-scorer]');
    if (sc) {
      e.preventDefault();
      e.stopPropagation();
      state.selectedScorerId = sc.dataset.openScorer;
      await switchTab('scorers');
      return;
    }
    const bd = e.target.closest('[data-open-benchmark-detail]');
    if (bd) {
      e.preventDefault();
      e.stopPropagation();
      // Switch first: switching tabs closes every detail pane, which used to drop the benchmark this link names.
      await switchTab('benchmarks');
      state.selectedBenchmarkId = bd.dataset.openBenchmarkDetail;
      syncUrl(false);
      await renderBenchmarkDetailPane(state.selectedBenchmarkId);
      syncFlyoverBackdrop();
      return;
    }
    // Copy link on a single benchmark, theory, run or scorer (the question cards have their own).
    const copy = e.target.closest('[data-copy-link]');
    if (copy) {
      e.preventDefault();
      e.stopPropagation();
      const ok = await copyText(copy.dataset.copyLink);
      copy.textContent = ok ? 'Copied' : 'Copy failed';
      setTimeout(() => { copy.textContent = 'Copy link'; }, 2000);
    }
  }, true);

  // Primary tabs
  document.querySelectorAll('.nav-tab').forEach((btn) => {
    btn.addEventListener('click', () => switchTab(btn.dataset.tab));
  });

  // Subtabs in View 4
  document.querySelectorAll('.subtab-btn').forEach((btn) => {
    btn.addEventListener('click', () => switchSubtab(btn.dataset.subtab));
  });

  // Local model selectors (Leaderboard, Benchmark View, Runs)
  document.querySelectorAll('.local-model-select').forEach((sel) => {
    sel.addEventListener('change', (e) => {
      state.model = e.target.value;
      ensureModelOption(state.model);
      syncUrl(true);
      renderActiveView();
    });
  });

  // Benchmarks & Controls filters
  const bmBar = document.getElementById('bm-filters');
  const onBmFilter = (e) => {
    const m = /^bm-f-(.+)$/.exec(e.target.id || '');
    if (!m || m[1] === 'clear') return;
    state.bmFilter[m[1]] = e.target.value;
    applyBenchmarkFilters();
  };
  bmBar.addEventListener('input', onBmFilter);
  bmBar.addEventListener('change', onBmFilter);
  document.getElementById('bm-f-clear').addEventListener('click', () => {
    state.bmFilter = { q: '', status: '', class: '', scorer: '', band: '', ctrl: '' };
    syncBenchmarkFilterOptions();
    applyBenchmarkFilters();
  });

  // View 1 filters
  document.getElementById('lb-sig-only').addEventListener('change', (e) => {
    state.lbSigOnly = e.target.checked;
    renderLeaderboard();
  });
  document.getElementById('lb-certified-only').addEventListener('change', (e) => {
    state.lbCertifiedOnly = e.target.checked;
    renderActiveView();
  });
  document.getElementById('lb-top-n').addEventListener('change', (e) => {
    state.lbTopN = e.target.value;
    renderLeaderboard();
  });
  document.getElementById('lb-show-quarantined').addEventListener('change', (e) => {
    state.lbShowQuarantined = e.target.checked;
    renderLeaderboard();
  });

  // View 1 dynamic scorer switcher
  document.getElementById('leaderboard-cards').addEventListener('change', (e) => {
    const sel = e.target.closest('select[data-scorer-bench]');
    if (!sel) return;
    const benchId = sel.dataset.scorerBench;
    state.scorerOverrides[benchId] = sel.value;
    renderLeaderboard();
  });

  document.getElementById('leaderboard-cards').addEventListener('click', async (e) => {
    const bvTrigger = e.target.closest('[data-open-benchmark-view]');
    if (bvTrigger) {
      state.bvBenchmarkId = bvTrigger.dataset.openBenchmarkView;
      state.bvTheoryFilter = '';
      await switchTab('benchmark');
      return;
    }
    const thTrigger = e.target.closest('[data-open-theory-flyover]');
    if (thTrigger) {
      await openTheoryFlyover(thTrigger.dataset.openTheoryFlyover);
      return;
    }
  });

  // View 1A: Questions text filter: filters as you type, kept in the URL as ?search=
  const qText = document.getElementById('q-f-text');
  qText?.addEventListener('input', () => {
    state.qSearch = qText.value;
    syncQuestionsUrl();
    applyQuestionSearch();
  });
  document.getElementById('q-f-clear')?.addEventListener('click', () => {
    state.qSearch = '';
    syncQuestionsUrl();
    applyQuestionSearch();
    qText?.focus();
  });

  // Back and forward move between one-card links, the filtered list and the full list.
  window.addEventListener('popstate', onPopState);

  // View 1A: Questions tab header Fold All / Expand All, and back to all questions from a one-card link
  document.getElementById('questions-meta')?.addEventListener('click', async (e) => {
    if (e.target.closest('[data-q-show-all]')) {
      await openQuestion('');
      return;
    }
    if (e.target.closest('[data-q-fold-all]')) {
      for (const q of state.questions || []) state.collapsedQuestions.add(q.question_id);
      saveCollapsedQuestions();
      document.querySelectorAll('#questions-list [data-question-card]').forEach((card) => {
        card.classList.add('question-collapsed');
        card.querySelector('.question-body')?.classList.add('hidden');
        const chev = card.querySelector('.q-chevron');
        if (chev) chev.textContent = '▸';
      });
      return;
    }
    if (e.target.closest('[data-q-expand-all]')) {
      state.collapsedQuestions.clear();
      saveCollapsedQuestions();
      document.querySelectorAll('#questions-list [data-question-card]').forEach((card) => {
        card.classList.remove('question-collapsed');
        card.querySelector('.question-body')?.classList.remove('hidden');
        const chev = card.querySelector('.q-chevron');
        if (chev) chev.textContent = '▾';
      });
    }
  });

  // View 1A: Questions tab clicks (fold/unfold question, open runs for question, open benchmark view, theory flyover, or inline benchmark drill-down)
  document.getElementById('questions-list')?.addEventListener('click', async (e) => {
    const openRuns = e.target.closest('[data-open-question-runs]');
    if (openRuns) {
      if (e.metaKey || e.ctrlKey || e.shiftKey || e.altKey || e.button !== 0) return;
      e.preventDefault();
      e.stopPropagation();
      state.runsQuestionId = openRuns.dataset.openQuestionRuns || '';
      setSelectValue('runs-question', state.runsQuestionId);
      await switchTab('runs');
      window.scrollTo?.(0, 0);
      return;
    }
    const copyLink = e.target.closest('[data-copy-question-link]');
    if (copyLink) {
      e.stopPropagation();
      const ok = await copyText(questionLink(copyLink.dataset.copyQuestionLink, location.href));
      copyLink.textContent = ok ? 'Copied' : 'Copy failed';
      setTimeout(() => { copyLink.textContent = 'Copy link'; }, 2000);
      return;
    }
    const openQ = e.target.closest('[data-open-question]');
    if (openQ) {
      // A plain click opens the one card in place; a modified click (new tab or window) follows the href.
      if (e.metaKey || e.ctrlKey || e.shiftKey || e.altKey || e.button !== 0) return;
      e.preventDefault();
      e.stopPropagation();
      await openQuestion(openQ.dataset.openQuestion);
      window.scrollTo?.(0, 0);
      return;
    }
    if (e.target.closest('[data-q-show-all]')) {
      e.preventDefault();
      await openQuestion('');
      return;
    }
    const bvTrigger = e.target.closest('[data-open-benchmark-view]');
    if (bvTrigger) {
      e.stopPropagation();
      state.bvBenchmarkId = bvTrigger.dataset.openBenchmarkView;
      state.bvTheoryFilter = bvTrigger.dataset.openBenchmarkTheory || '';
      if (bvTrigger.dataset.openBenchmarkModel) {
        state.model = bvTrigger.dataset.openBenchmarkModel;
        ensureModelOption(state.model);
      }
      await switchTab('benchmark');
      return;
    }
    const qHeader = e.target.closest('[data-toggle-question]');
    if (qHeader) {
      const qid = qHeader.dataset.toggleQuestion;
      const card = qHeader.closest('[data-question-card]');
      const body = card?.querySelector('.question-body');
      const chev = qHeader.querySelector('.q-chevron');
      if (state.collapsedQuestions.has(qid)) {
        state.collapsedQuestions.delete(qid);
        card?.classList.remove('question-collapsed');
        body?.classList.remove('hidden');
        if (chev) chev.textContent = '▾';
      } else {
        state.collapsedQuestions.add(qid);
        card?.classList.add('question-collapsed');
        body?.classList.add('hidden');
        if (chev) chev.textContent = '▸';
      }
      saveCollapsedQuestions();
      return;
    }
    const thTrigger = e.target.closest('[data-open-theory-flyover]');
    if (thTrigger) {
      e.stopPropagation();
      await openTheoryFlyover(thTrigger.dataset.openTheoryFlyover);
      return;
    }
    const qRow = e.target.closest('tr[data-toggle-q-row]');
    if (qRow) {
      const key = qRow.dataset.toggleQRow;
      const detailRow = document.querySelector(`tr[data-q-detail="${CSS.escape(key)}"]`);
      if (detailRow) {
        const isNowOpen = !detailRow.classList.toggle('hidden');
        const chev = qRow.querySelector('.row-chevron');
        if (chev) chev.textContent = isNowOpen ? '▾' : '▸';
        const btn = qRow.querySelector('.row-studies-btn');
        if (btn) btn.textContent = btn.textContent.replace(/^[▸▾]/, isNowOpen ? '▾' : '▸');
      }
    }
  });

  // View 1B: Single-Benchmark View controls & interactions
  document.getElementById('bv-category-select')?.addEventListener('change', (e) => {
    state.bvCategory = e.target.value;
    populateBvBenchmarkSelect(false);
    state.bvTheoryFilter = '';
    syncUrl(true);
    renderBenchmarkSingleView();
  });
  document.getElementById('bv-benchmark-select')?.addEventListener('change', (e) => {
    state.bvBenchmarkId = e.target.value;
    state.bvTheoryFilter = '';
    syncUrl(true);
    renderBenchmarkSingleView();
  });
  document.getElementById('bv-meta')?.addEventListener('click', (e) => {
    if (e.target.closest('[data-clear-bv-theory]')) {
      state.bvTheoryFilter = '';
      syncUrl(true);
      renderBenchmarkSingleView();
    }
  });
  document.getElementById('bv-scorer-select')?.addEventListener('change', (e) => {
    if (state.bvBenchmarkId) {
      state.scorerOverrides[state.bvBenchmarkId] = e.target.value;
      syncUrl(true);
      renderBenchmarkSingleView();
    }
  });
  document.getElementById('bv-x-axis')?.addEventListener('change', (e) => {
    state.bvXAxis = e.target.value;
    syncUrl(true);
    renderBenchmarkSingleView();
  });
  document.getElementById('bv-y-scale')?.addEventListener('change', (e) => {
    state.bvYScale = e.target.value;
    syncUrl(true);
    renderBenchmarkSingleView();
  });
  document.getElementById('bv-scatter-card')?.addEventListener('click', async (e) => {
    const thTrigger = e.target.closest('[data-open-theory-flyover]');
    if (thTrigger) await openTheoryFlyover(thTrigger.dataset.openTheoryFlyover);
  });
  document.getElementById('bv-leaderboard-card')?.addEventListener('change', (e) => {
    const sel = e.target.closest('select[data-scorer-bench]');
    if (!sel) return;
    state.scorerOverrides[sel.dataset.scorerBench] = sel.value;
    syncUrl(true);
    renderBenchmarkSingleView();
  });
  document.getElementById('bv-leaderboard-card')?.addEventListener('click', async (e) => {
    if (e.target.closest('[data-clear-bv-theory]')) {
      state.bvTheoryFilter = '';
      syncUrl(true);
      renderBenchmarkSingleView();
      return;
    }
    const thTrigger = e.target.closest('[data-open-theory-flyover]');
    if (thTrigger) {
      await openTheoryFlyover(thTrigger.dataset.openTheoryFlyover);
      return;
    }
  });

  // View 2 benchmark card click, description toggle, open-view, & close flyover detail
  document.getElementById('controls-matrix-wrap').addEventListener('click', async (e) => {
    const descBtn = e.target.closest('[data-toggle-bm-desc]');
    if (descBtn) {
      e.stopPropagation();
      const desc = descBtn.previousElementSibling;
      if (desc) {
        const exp = desc.classList.toggle('expanded');
        descBtn.textContent = exp ? 'less' : 'more';
      }
      return;
    }
    const bvTrigger = e.target.closest('[data-open-benchmark-view]');
    if (bvTrigger) {
      e.stopPropagation();
      state.bvBenchmarkId = bvTrigger.dataset.openBenchmarkView;
      state.bvTheoryFilter = '';
      await switchTab('benchmark');
      return;
    }
    if (e.target.closest('[data-open-scorer]') || e.target.closest('a')) return;
    const card = e.target.closest('[data-select-bench]');
    if (!card) return;
    state.selectedBenchmarkId = card.dataset.selectBench;
    syncUrl(true);
    document.querySelectorAll('#controls-matrix-wrap .selected').forEach((r) => r.classList.remove('selected'));
    card.classList.add('selected');
    renderBenchmarkDetailPane(state.selectedBenchmarkId);
    syncFlyoverBackdrop();
  });

  document.getElementById('benchmark-detail-pane').addEventListener('click', (e) => {
    if (e.target.closest('[data-close-bench-detail]')) {
      dismissFlyovers();
    }
  });

  // View 3 theory accordion toggle + Details flyover + quick navigation
  document.getElementById('theories-matrix-wrap').addEventListener('click', async (e) => {
    const openQ = e.target.closest('[data-open-question]');
    if (openQ) {
      e.stopPropagation();
      await openQuestion(openQ.dataset.openQuestion);
      return;
    }
    const bvTrigger = e.target.closest('[data-open-benchmark-view]');
    if (bvTrigger) {
      e.stopPropagation();
      state.bvBenchmarkId = bvTrigger.dataset.openBenchmarkView;
      state.bvTheoryFilter = bvTrigger.dataset.openBenchmarkTheory || '';
      if (bvTrigger.dataset.openBenchmarkModel) {
        state.model = bvTrigger.dataset.openBenchmarkModel;
        ensureModelOption(state.model);
      }
      await switchTab('benchmark');
      return;
    }
    const flyBtn = e.target.closest('[data-open-theory-flyover]');
    if (flyBtn) {
      e.stopPropagation();
      await openTheoryFlyover(flyBtn.dataset.openTheoryFlyover);
      return;
    }
    const head = e.target.closest('[data-toggle-theory]');
    if (!head) return;
    const tid = head.dataset.toggleTheory;
    const card = head.closest('.theory-card');
    const body = card?.querySelector(`[data-theory-body="${CSS.escape(tid)}"]`);
    if (!card || !body) return;

    if (expandedTheories.has(tid)) {
      expandedTheories.delete(tid);
      card.classList.remove('expanded');
      body.classList.add('hidden');
    } else {
      expandedTheories.add(tid);
      card.classList.add('expanded');
      body.classList.remove('hidden');
      loadTheoryLogsIntoAccordion(tid);
    }
  });

  // Runs ledger controls
  document.getElementById('runs-question')?.addEventListener('change', (e) => {
    state.runsQuestionId = e.target.value;
    syncUrl(true);
    renderRunsLedgerView();
  });
  document.getElementById('runs-scope')?.addEventListener('change', (e) => {
    state.runsScope = e.target.value;
    syncUrl(true);
    renderRunsLedgerView();
  });
  document.getElementById('runs-planned-queue')?.addEventListener('input', (e) => {
    if (e.target.matches('[data-plan-decision-note]')) keepPlanDecisionNote(e.target);
  });
  document.getElementById('runs-planned-queue')?.addEventListener('click', async (e) => {
    const openQ = e.target.closest('[data-open-question]');
    if (openQ) {
      if (e.metaKey || e.ctrlKey || e.shiftKey || e.altKey || e.button !== 0) return;
      e.preventDefault();
      e.stopPropagation();
      await openQuestion(openQ.dataset.openQuestion);
      window.scrollTo?.(0, 0);
      return;
    }
    const planAnsBtn = e.target.closest('[data-plan-answer-key]');
    if (planAnsBtn) {
      e.stopPropagation();
      await answerPlanDecision(planAnsBtn);
    }
  });
  document.getElementById('runs-benchmark-select').addEventListener('change', (e) => {
    state.runsBenchmarkId = e.target.value;
    syncUrl(true);
    renderRunsLedgerView();
  });
  document.getElementById('runs-arm-select').addEventListener('change', (e) => {
    state.runsArm = e.target.value;
    syncUrl(true);
    renderRunsLedgerView();
  });
  document.getElementById('runs-status-select').addEventListener('change', (e) => {
    state.runsStatus = e.target.value;
    syncUrl(true);
    renderRunsLedgerView();
  });
  document.getElementById('runs-include-failed').addEventListener('change', (e) => {
    state.runsIncludeFailed = e.target.checked;
    renderRunsLedgerView();
  });
  document.getElementById('runs-table-wrap').addEventListener('click', (e) => {
    const tr = e.target.closest('tr[data-select-run]');
    if (!tr) return;
    state.selectedRunId = tr.dataset.selectRun;
    state.runOutcomesFilter = 'all';
    syncUrl(true);
    document.querySelectorAll('#runs-table-wrap tr.selected').forEach((r) => r.classList.remove('selected'));
    tr.classList.add('selected');
    renderRunOutcomesPane(state.selectedRunId);
    syncFlyoverBackdrop();
  });
  document.getElementById('run-outcomes-pane').addEventListener('click', (e) => {
    if (e.target.closest('[data-close-run-outcomes]')) {
      dismissFlyovers();
      return;
    }
    const fBtn = e.target.closest('button[data-outcomes-filter]');
    if (fBtn && state.selectedRunId) {
      state.runOutcomesFilter = fBtn.dataset.outcomesFilter;
      renderRunOutcomesPane(state.selectedRunId);
    }
  });

  // Global Theory Detail Flyover interactions & close
  document.getElementById('theory-detail-pane').addEventListener('click', async (e) => {
    if (e.target.closest('[data-close-theory-detail]')) {
      dismissFlyovers();
      return;
    }
    const openQ = e.target.closest('[data-open-question]');
    if (openQ) {
      dismissFlyovers();
      await openQuestion(openQ.dataset.openQuestion);
      return;
    }
    const bvTrigger = e.target.closest('[data-open-benchmark-view]');
    if (bvTrigger) {
      state.bvBenchmarkId = bvTrigger.dataset.openBenchmarkView;
      state.bvTheoryFilter = bvTrigger.dataset.openBenchmarkTheory || '';
      if (bvTrigger.dataset.openBenchmarkModel) {
        state.model = bvTrigger.dataset.openBenchmarkModel;
        ensureModelOption(state.model);
      }
      dismissFlyovers();
      await switchTab('benchmark');
      return;
    }
  });

  // Flyover backdrop + Escape key dismiss
  document.getElementById('detail-flyover-backdrop').addEventListener('click', () => dismissFlyovers());
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape') {
      dismissFlyovers();
      openSseDrawer(false);
    }
  });

  // Help flyover button & close
  document.getElementById('help-btn')?.addEventListener('click', () => {
    const pane = document.getElementById('help-flyover-pane');
    const wasHidden = pane.classList.contains('hidden');
    closeAllDetailFlyovers();
    if (wasHidden) {
      pane.classList.remove('hidden');
      syncFlyoverBackdrop();
    }
  });
  document.getElementById('help-flyover-pane')?.addEventListener('click', (e) => {
    if (e.target.closest('[data-close-help]')) closeAllDetailFlyovers();
  });

  // SSE drawer
  document.getElementById('sse-pill').addEventListener('click', () => openSseDrawer(true));
  document.getElementById('sse-close-btn').addEventListener('click', () => openSseDrawer(false));
  document.getElementById('sse-drawer-backdrop').addEventListener('click', () => openSseDrawer(false));
  document.getElementById('sse-clear-btn').addEventListener('click', () => {
    state.sseEvents = [];
    renderSseFeed();
  });
}

// --- Sign in / Sign up: connect your agent ---
// Anyone can read the ledger without signing in; this panel only tells a visitor how to connect their agent, which then
// signs them up. The button opens the panel and does nothing else. The MCP URL comes from the server: the framework's
// protected-resource metadata names auth.resource (connectMcpUrl), so no host is written here.

// The one place that says what the user sees when they sign in. The OAuth broker (EMCP-T-11298-BROKER) changes the
// sign-in page, not the steps: when it ships, this is the line to edit.
const CONNECT_SIGN_IN = 'A browser window opens to sign in to Theorycraft: I sign up or sign in there, pick my identity, and approve.';

const CONNECT_INTRO = 'Reading needs no sign-in. To participate, paste the block for your agent — install the plugin (recommended) to get Theorycraft skills and MCP, or connect MCP only.';

function connectOrigin(url) {
  return String(url || '').replace(/\/mcp\/?$/, '');
}

// One entry per harness: optional plugin install (recommended) plus remote Streamable HTTP MCP setup and sign-in.
// Each command is checked against the source named in source.
const CONNECT_HARNESSES = [
  {
    id: 'claude-code', label: 'Claude Code',
    plugin: (origin) => [
      'claude plugin marketplace add ' + origin + '/marketplace/claude/marketplace.json',
      'claude plugin install theorycraft@emcp-ledger',
    ],
    add: (url) => 'claude mcp add --transport http theorycraft ' + url,
    signIn: 'Run: claude mcp login theorycraft.',
    source: 'claude plugin / claude mcp (Claude Code 2.1.348)',
  },
  {
    id: 'codex', label: 'Codex',
    plugin: (origin) => [
      'curl -fsSL -o /tmp/tc-bundle.zip ' + origin + '/marketplace/bundle.zip && unzip -qo /tmp/tc-bundle.zip -d ~/.codex/marketplaces/theorycraft && rm -f /tmp/tc-bundle.zip',
      'codex plugin marketplace add ~/.codex/marketplaces/theorycraft',
      'codex plugin add theorycraft@emcp-ledger',
    ],
    add: (url) => 'codex mcp add theorycraft --url ' + url,
    signIn: 'Run: codex mcp login theorycraft (skip if adding the server already opened sign-in).',
    source: 'codex plugin / codex mcp (codex-cli 0.177.4)',
  },
  {
    id: 'antigravity', label: 'Antigravity',
    plugin: (origin) => [
      'curl -fsSL -o /tmp/theorycraft.zip ' + origin + '/marketplace/archives/theorycraft/0.3.0.zip && agy plugin install /tmp/theorycraft.zip && rm -f /tmp/theorycraft.zip',
    ],
    add: (url) => 'agy mcp add --type http theorycraft ' + url,
    signIn: 'Ask me to open /mcp in Antigravity and choose Authenticate for theorycraft (in the app: Customizations → Installed → Authenticate).',
    source: 'agy plugin / agy mcp (agy 1.5.31)',
  },
  {
    id: 'gemini-cli', label: 'Gemini CLI',
    add: (url) => 'gemini mcp add --transport http theorycraft ' + url,
    signIn: 'Ask me to run /mcp auth theorycraft in Gemini CLI.',
    source: 'geminicli.com/docs/tools/mcp-server',
  },
  {
    id: 'cursor', label: 'Cursor',
    add: (url) => 'Add under "mcpServers" in ~/.cursor/mcp.json (keeping existing servers): "theorycraft": {"url": "' + url + '"}',
    signIn: 'Ask me to open Cursor Settings → MCP and sign in to theorycraft.',
    source: 'cursor.com/docs/context/mcp',
  },
  {
    id: 'vscode', label: 'VS Code (Copilot)',
    add: (url) => "code --add-mcp '" + JSON.stringify({ name: 'theorycraft', type: 'http', url }) + "' (or add \"theorycraft\": {\"type\": \"http\", \"url\": \"" + url + '"} under "servers" in .vscode/mcp.json)',
    signIn: 'Ask me to start theorycraft from "MCP: List Servers" and choose Authenticate.',
    source: 'code --help (VS Code 1.149.0, --add-mcp)',
  },
  {
    id: 'any', label: 'Any MCP client',
    add: (url) => 'Add a remote Streamable HTTP MCP server named theorycraft at ' + url + ' (no client ID or secret needed; your client uses OAuth protected-resource metadata).',
    signIn: 'Start sign-in for theorycraft in your client.',
    source: 'MCP authorization spec',
  },
];

const connectState = { url: null, signInOff: false, active: 'claude-code', mode: 'plugin' };

// Clean 2-step pasteable block: (1) install plugin + add MCP (recommended) or MCP only, (2) sign in.
// No whoami check and no manual runner-token steps — the harness UI shows connection state and runners handle auth behind the scenes.
function connectBlock(harnessId, url, mode = 'plugin') {
  const h = CONNECT_HARNESSES.find((x) => x.id === harnessId);
  if (!h) return '';
  const usePlugin = mode !== 'mcp' && typeof h.plugin === 'function';
  const origin = connectOrigin(url);
  if (usePlugin) {
    const cmds = [...h.plugin(origin), h.add(url)].map((c) => '   ' + c);
    return [
      'Connect me to Theorycraft.',
      '',
      '1. Install the Theorycraft plugin and add the MCP server:',
      ...cmds,
      '2. Sign in. ' + h.signIn + ' ' + CONNECT_SIGN_IN,
    ].join('\n');
  }
  return [
    'Connect me to Theorycraft.',
    '',
    '1. Add the MCP server: ' + h.add(url),
    '2. Sign in. ' + h.signIn + ' ' + CONNECT_SIGN_IN,
  ].join('\n');
}

// The MCP URL is the server's auth.resource, read from its protected-resource metadata (served while sign-in is on).
// With sign-in off there is no metadata; the MCP endpoint is then this page's origin and signInOff is set.
async function connectMcpUrl(fetchImpl = fetch, origin = (typeof location !== 'undefined' ? location.origin : '')) {
  try {
    const res = await fetchImpl('/.well-known/oauth-protected-resource', { headers: { Accept: 'application/json' } });
    if (res.ok) {
      const meta = await res.json();
      if (meta && typeof meta.resource === 'string' && meta.resource) return { url: meta.resource, signInOff: false };
    }
  } catch (_) { /* fall through */ }
  return { url: origin + '/mcp', signInOff: true };
}

function connectTabsHtml(activeId) {
  return CONNECT_HARNESSES.map((h) => {
    const on = h.id === activeId;
    return '<button type="button" role="tab" class="connect-tab' + (on ? ' active' : '') + '" id="connect-tab-' + h.id +
      '" data-connect-tab="' + h.id + '" aria-selected="' + on + '" aria-controls="connect-panel-' + h.id + '" tabindex="' + (on ? '0' : '-1') + '">' +
      esc(h.label) + '</button>';
  }).join('');
}

function connectModeHtml(h, mode) {
  if (typeof h.plugin !== 'function') return '';
  const isPlugin = mode !== 'mcp';
  return '<div class="connect-modes" role="group" aria-label="Install method">' +
    '<button type="button" class="connect-mode' + (isPlugin ? ' active' : '') + '" data-connect-mode="plugin" aria-pressed="' + isPlugin + '">Plugin + MCP <span class="connect-rec">Recommended</span></button>' +
    '<button type="button" class="connect-mode' + (!isPlugin ? ' active' : '') + '" data-connect-mode="mcp" aria-pressed="' + (!isPlugin) + '">MCP only</button>' +
    '</div>';
}

function connectPanelsHtml(activeId, url, mode = 'plugin') {
  return CONNECT_HARNESSES.map((h) => {
    const on = h.id === activeId;
    return '<div role="tabpanel" class="connect-panel" id="connect-panel-' + h.id + '" aria-labelledby="connect-tab-' + h.id + '"' + (on ? '' : ' hidden') + '>' +
      connectModeHtml(h, mode) +
      '<pre class="connect-block" tabindex="0" aria-label="Text to paste into ' + esc(h.label) + '">' + esc(connectBlock(h.id, url, mode)) + '</pre>' +
      '<div class="connect-actions"><button type="button" class="connect-copy" data-connect-copy="' + h.id + '">Copy</button>' +
      '<span class="connect-copied" role="status" aria-live="polite"></span>' +
      '<span class="connect-source muted">Checked against: ' + esc(h.source) + '</span></div></div>';
  }).join('');
}

function renderConnect() {
  const url = connectState.url || '';
  document.getElementById('connect-intro').textContent = CONNECT_INTRO;
  document.getElementById('connect-tabs').innerHTML = connectTabsHtml(connectState.active);
  document.getElementById('connect-panels').innerHTML = connectPanelsHtml(connectState.active, url, connectState.mode);
  document.getElementById('connect-url').textContent = url + (connectState.signInOff ? ' (sign-in is off on this ledger)' : '');
}

function selectConnectTab(id, focus) {
  connectState.active = id;
  document.querySelectorAll('[data-connect-tab]').forEach((t) => {
    const on = t.dataset.connectTab === id;
    t.classList.toggle('active', on);
    t.setAttribute('aria-selected', String(on));
    t.tabIndex = on ? 0 : -1;
    if (on && focus) t.focus();
  });
  document.querySelectorAll('#connect-panels [role="tabpanel"]').forEach((p) => { p.hidden = p.id !== 'connect-panel-' + id; });
}

async function copyText(text) {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch (_) {
    const ta = document.createElement('textarea');
    ta.value = text;
    ta.setAttribute('readonly', '');
    ta.style.position = 'fixed';
    ta.style.opacity = '0';
    document.body.appendChild(ta);
    ta.select();
    let ok = false;
    try { ok = document.execCommand('copy'); } catch (_) { ok = false; }
    ta.remove();
    return ok;
  }
}

async function openConnect() {
  const dialog = document.getElementById('connect-dialog');
  if (!connectState.url) Object.assign(connectState, await connectMcpUrl());
  renderConnect();
  if (!dialog.open) dialog.showModal();
  document.getElementById('connect-tab-' + connectState.active)?.focus();
}

function bindConnect() {
  const dialog = document.getElementById('connect-dialog');
  if (!dialog) return;
  document.getElementById('connect-btn')?.addEventListener('click', () => openConnect());
  dialog.addEventListener('click', async (e) => {
    if (e.target === dialog || e.target.closest('[data-close-connect]')) { dialog.close(); return; }
    const tab = e.target.closest('[data-connect-tab]');
    if (tab) { selectConnectTab(tab.dataset.connectTab, false); return; }
    const modeBtn = e.target.closest('[data-connect-mode]');
    if (modeBtn) {
      connectState.mode = modeBtn.dataset.connectMode;
      renderConnect();
      return;
    }
    const copy = e.target.closest('[data-connect-copy]');
    if (copy) {
      const ok = await copyText(connectBlock(copy.dataset.connectCopy, connectState.url, connectState.mode));
      const status = copy.parentElement.querySelector('.connect-copied');
      status.textContent = ok ? 'Copied' : 'Copy failed: select the text and copy it';
      setTimeout(() => { status.textContent = ''; }, 2500);
    }
  });
  document.getElementById('connect-tabs').addEventListener('keydown', (e) => {
    const ids = CONNECT_HARNESSES.map((h) => h.id);
    const i = ids.indexOf(connectState.active);
    const next = { ArrowRight: i + 1, ArrowLeft: i - 1, Home: 0, End: ids.length - 1 }[e.key];
    if (next === undefined) return;
    e.preventDefault();
    selectConnectTab(ids[(next + ids.length) % ids.length], true);
  });
}

async function init() {
  if ('serviceWorker' in navigator) {
    navigator.serviceWorker.register('/sw.js').catch(() => {});
  }
  const route = routeFromUrl(location.href);
  bindEvents();
  bindConnect();
  connectSse();
  pollAgentBoxes();
  try {
    await loadMetadata();
    await applyRoute(route);
  } catch (err) {
    document.getElementById('leaderboard-cards').innerHTML =
      `<div class="error-banner">Failed to connect to the Theorycraft API: ${esc(err.message)}</div>`;
  }
}

document.addEventListener('DOMContentLoaded', init);
