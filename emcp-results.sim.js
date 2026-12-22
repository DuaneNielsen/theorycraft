// Theorycraft — experiment ledger: High-Resolution DB + MCP Server + HTTP REST API
//
// Full per-test / per-instance resolution so every scorer (raw pass rate, hidden s_test,
// Jeffreys signed Bernoulli surprisal bits, regression diffs, 0/N wall audits, per-file bpb)
// computes directly from raw stored outcomes without ever re-running agents.
//
// Real research workflows covered:
//   1. Inventory benchmarks (versioned), theories, top-5 winners per benchmark, and CI90 coverage
//   2. Per-model baseline controls & variance diagnostics (Hydrogen vs Neon vs Luna)
//   3. High-resolution per-test / per-instance outcome storage, regression diffs (Pass->Fail,
//      0/N hard flips), and 0/N failure-wall inspection with exact error tracebacks
//   4. Quarantine flawed benchmark version -> publish redesigned v2 -> list no-effect rerun candidates
//   5. Pluggable scorers over raw stored outcomes (including live Jeffreys-smoothed surprisal bits!),
//      previewing candidate rankings, promoting to official scorer, and re-ranking theories
//   6. Multi-user (world 'Multi-user'): authenticated sessions (many per identity), one owner per question and
//      per benchmark, owner-set baseline and scoring metric, open theory/run submission, and run certification:
//      submitted runs start uncertified and rank at once; the benchmark owner certifies them; certified is a filter

const {
  start,
  user,
  call,
  rest,
  say,
  stop,
  meanwhile,
  backgroundWatch,
  push,
  loadSkill,
  expect,
  authorize,
} = AgentSim.steps;
const scene = AgentSim.scene;

const T90 = {
  1: 6.3138, 2: 2.9200, 3: 2.3534, 4: 2.1318, 5: 2.0150,
  6: 1.9432, 7: 1.8946, 8: 1.8595, 9: 1.8331, 10: 1.8125,
  12: 1.7823, 15: 1.7531, 20: 1.7247, 30: 1.6973,
};

function tCrit90(df) {
  const k = Math.max(1, Math.round(df));
  if (T90[k]) return T90[k];
  for (const key of Object.keys(T90).map(Number).sort((a, b) => a - b)) {
    if (key >= k) return T90[key];
  }
  return 1.6449;
}

const mean = (xs) => xs.reduce((a, b) => a + b, 0) / xs.length;
const sampleVar = (xs) => (xs.length < 2 ? 0 : xs.reduce((acc, x) => acc + (x - mean(xs)) ** 2, 0) / (xs.length - 1));
const r4 = (x) => Math.round(x * 10000) / 10000;
const log2 = (x) => Math.log(x) / Math.LN2;

// Compute Jeffreys-smoothed per-item priors directly from raw CONTROL outcomes[]
function computePriors(ctrlRuns) {
  const itemIds = [...new Set(ctrlRuns.flatMap((r) => (r.outcomes || []).map((o) => o.item_id)))];
  const n = ctrlRuns.length;
  const priors = {};
  for (const id of itemIds) {
    let k = 0;
    for (const r of ctrlRuns) {
      const o = (r.outcomes || []).find((x) => x.item_id === id);
      if (o && o.status === 'passed') k++;
    }
    const pHat = (k + 0.5) / (n + 1.0);
    priors[id] = {
      item_id: id,
      n_controls: n,
      k_passed: k,
      p_hat: r4(pHat),
      pass_bits: r4(log2(1 / pHat)),
      fail_bits: r4(-log2(1 / (1 - pHat))),
    };
  }
  return priors;
}

// Pluggable scorers operating directly on high-resolution raw run.outcomes[]
const SCORER_FNS = {
  overall_pass_rate: (run) => {
    const os = run.outcomes || [];
    if (!os.length) return 0;
    return r4(os.filter((o) => o.status === 'passed').length / os.length);
  },
  hidden_s_test: (run) => {
    const hid = (run.outcomes || []).filter((o) => o.split === 'hidden');
    if (!hid.length) return 0;
    return r4(hid.filter((o) => o.status === 'passed').length / hid.length);
  },
  jeffreys_net_bits: (run, ctx) => {
    const priors = ctx && ctx.priors ? ctx.priors : {};
    let net = 0;
    for (const o of run.outcomes || []) {
      const p = priors[o.item_id];
      if (!p) continue;
      net += o.status === 'passed' ? p.pass_bits : p.fail_bits;
    }
    return r4(net);
  },
  bpb_weighted_eval: (run) => {
    const os = (run.outcomes || []).filter((o) => o.split === 'eval');
    if (!os.length) return 99;
    const totalBases = os.reduce((acc, o) => acc + (o.weight || 1), 0);
    const weighted = os.reduce((acc, o) => acc + o.numeric_value * (o.weight || 1), 0);
    return r4(weighted / totalBases);
  },
  oracle_pass_rate: (run) => {
    const os = run.outcomes || [];
    if (!os.length) return 0;
    return r4(os.filter((o) => o.status === 'passed').length / os.length);
  },
};

function evalScore(scorerId, run, ctx) {
  const fn = SCORER_FNS[scorerId];
  if (!fn) throw new Error(`404 unknown scorer: ${scorerId}`);
  return fn(run, ctx);
}

function computeCi90(direction, scorerId, ctrlRuns, armRuns) {
  if (ctrlRuns.length < 2 || armRuns.length < 2) {
    return {
      n_control: ctrlRuns.length,
      n_treatment: armRuns.length,
      verdict: 'NEEDS_RUNS',
      has_confidence: false,
      delta_signed: null,
      ci90: null,
      token_ratio: null,
    };
  }
  const ctx = { priors: computePriors(ctrlRuns) };
  const sign = direction === 'lower' ? -1 : 1;
  const cVals = ctrlRuns.map((r) => evalScore(scorerId, r, ctx));
  const tVals = armRuns.map((r) => evalScore(scorerId, r, ctx));
  const cTok = mean(ctrlRuns.map((r) => r.tokens));
  const tTok = mean(armRuns.map((r) => r.tokens));
  const ctrlById = Object.fromEntries(ctrlRuns.map((r) => [r.run_id, r]));
  const isPaired = armRuns.every((r) => r.paired_control_run_id && ctrlById[r.paired_control_run_id]);

  let delta; let se; let df; let method;
  if (isPaired) {
    method = 'paired_t';
    const diffs = armRuns.map((r) => sign * (evalScore(scorerId, r, ctx) - evalScore(scorerId, ctrlById[r.paired_control_run_id], ctx)));
    delta = mean(diffs);
    se = Math.sqrt(sampleVar(diffs) / diffs.length);
    df = diffs.length - 1;
  } else {
    method = 'welch_t';
    delta = sign * (mean(tVals) - mean(cVals));
    const sec2 = sampleVar(cVals) / cVals.length;
    const set2 = sampleVar(tVals) / tVals.length;
    se = Math.sqrt(sec2 + set2);
    if (sec2 + set2 === 0) {
      df = Math.max(1, cVals.length + tVals.length - 2);
    } else {
      const den = (sec2 > 0 ? (sec2 ** 2) / (cVals.length - 1) : 0) + (set2 > 0 ? (set2 ** 2) / (tVals.length - 1) : 0);
      df = den > 0 ? ((sec2 + set2) ** 2) / den : Math.max(1, cVals.length + tVals.length - 2);
    }
  }
  const tc = tCrit90(df);
  const lo = delta - tc * se;
  const hi = delta + tc * se;
  const verdict = lo > 0 ? 'SIGNIFICANT_GAIN' : hi < 0 ? 'SIGNIFICANT_HARM' : 'NOISE';
  return {
    n_control: ctrlRuns.length,
    n_treatment: armRuns.length,
    control_mean: r4(mean(cVals)),
    treatment_mean: r4(mean(tVals)),
    delta_signed: r4(delta),
    ci90: [r4(lo), r4(hi)],
    df: r4(df),
    method,
    verdict,
    has_confidence: verdict === 'SIGNIFICANT_GAIN' || verdict === 'SIGNIFICANT_HARM',
    token_ratio: r4(cTok > 0 ? tTok / cTok : 1),
    mean_agent_time_s: r4(mean(armRuns.map((r) => r.agent_time_s))),
  };
}

function rankBenchmark(s, benchmarkId, scorerIdOverride, model = 'gemini-4-hydrogen-medium', revOverride = null, runFilter = null) {
  const b = s.benchmarks[benchmarkId];
  if (!b) throw new Error(`404 unknown benchmark: ${benchmarkId}`);
  const scorerId = scorerIdOverride || b.official_scorer;
  const scorer = b.scorers.find((x) => x.scorer_id === scorerId);
  if (!scorer) throw new Error(`404 scorer ${scorerId} not registered on ${benchmarkId}`);
  const rev = revOverride || b.benchmark_rev;
  // Every run counts by default; certification is a filter the caller may apply (runFilter = isCertified).
  const okRuns = s.runs.filter((r) => r.benchmark_id === benchmarkId && r.benchmark_rev === rev && r.model === model && r.status === 'ok' && (!runFilter || runFilter(r)));
  const ctrlRuns = okRuns.filter((r) => r.arm === 'CONTROL');
  const ctx = { priors: computePriors(ctrlRuns) };
  const theoryIds = [...new Set(okRuns.map((r) => r.theory_id).filter(Boolean))];
  const ranked = theoryIds.map((tid) => {
    const ci = computeCi90(scorer.direction, scorerId, ctrlRuns, okRuns.filter((r) => r.theory_id === tid));
    const certRuns = okRuns.filter((r) => r.theory_id === tid && isCertified(r)).length;
    const isNotable = ci.verdict === 'SIGNIFICANT_GAIN' && certRuns === 0;
    const th = s.theories[tid];
    return {
      theory_id: tid,
      name: (th && th.name) || tid,
      theory_owner: (th && (th.owner || th.submitted_by)) || null,
      ...ci,
      certified_runs: certRuns,
      notable_result: isNotable,
      badge: isNotable ? 'Notable Result' : null,
      reproduced_by: [...new Set(okRuns.filter((r) => r.theory_id === tid && r.reproduced_by).map((r) => r.reproduced_by))],
      contributors: [...new Set(okRuns.filter((r) => r.theory_id === tid && r.submitted_by).map((r) => r.submitted_by))],
    };
  });
  ranked.sort((a, c) => (c.delta_signed ?? -999) - (a.delta_signed ?? -999));
  return {
    benchmark_id: benchmarkId,
    benchmark_rev: rev,
    status: b.status,
    scorer_id: scorerId,
    is_official_scorer: scorerId === b.official_scorer,
    direction: scorer.direction,
    control_n: ctrlRuns.length,
    control_mean: ctrlRuns.length ? r4(mean(ctrlRuns.map((r) => evalScore(scorerId, r, ctx)))) : null,
    rankings: ranked.map((row, idx) => ({ rank: idx + 1, ...row })),
  };
}

// Helper to build realistic per-test outcome arrays
function testOutcomes(items) {
  return items.map(([item_id, split, category, status, error]) => ({
    item_id,
    split,
    category,
    status,
    duration_ms: 1.5,
    error: error || null,
  }));
}

function dnaOutcomes(bpbA, bpbB) {
  return [
    { item_id: 'ecoli_k12.fa', split: 'eval', category: 'bacteria', status: 'passed', numeric_value: bpbA, weight: 900000, global_err: 0.0198, window_err: 0.049 },
    { item_id: 'human_chr22_slice.fa', split: 'eval', category: 'eukaryote', status: 'passed', numeric_value: bpbB, weight: 819534, global_err: 0.0200, window_err: 0.050 },
  ];
}

const OPENAPI_SPEC = {
  openapi: '3.1.0',
  info: { title: 'Theorycraft High-Resolution Experiment Ledger API', version: '3.0.0' },
  endpoints: [
    { method: 'GET', path: '/api/v1/benchmarks', query: ['status', 'type'], desc: 'List benchmarks with version history, status, and official scorer' },
    { method: 'PATCH', path: '/api/v1/benchmarks/:id/status', body: ['status', 'reason'], desc: 'Quarantine, invalidate, or mark a benchmark version saturated' },
    { method: 'POST', path: '/api/v1/benchmarks/:id/versions', body: ['version', 'reason'], desc: 'Publish a redesigned benchmark version (v2) isolated from flawed v1 runs' },
    { method: 'GET', path: '/api/v1/benchmarks/:id/rerun-candidates', query: ['from_version'], desc: 'List theories previously showing no effect on a flawed version to rerun on current version' },
    { method: 'GET', path: '/api/v1/controls', query: ['model', 'benchmark_id', 'version', 'scorer_id'], desc: 'Per-model baseline controls & variance (N, mean, SD, CV%, min/max, variance_band)' },
    { method: 'POST', path: '/api/v1/benchmarks/:id/scorers', body: ['scorer_id', 'direction', 'description'], desc: 'Register an alternate pluggable scorer (including Jeffreys surprisal over raw outcomes)' },
    { method: 'POST', path: '/api/v1/benchmarks/:id/score', body: ['scorer_id', 'model'], desc: 'Re-score saved raw per-test/per-file outcomes through any candidate scorer' },
    { method: 'PATCH', path: '/api/v1/benchmarks/:id/official-scorer', body: ['scorer_id', 'reason'], desc: 'Promote a scorer to official and immediately re-rank all tested theories' },
    { method: 'GET', path: '/api/v1/leaderboard/top', query: ['model', 'limit', 'only_significant'], desc: 'Top N theories that improve performance for each active benchmark' },
    { method: 'GET', path: '/api/v1/theories', query: ['status'], desc: 'List all theories, coverage, and log counts' },
    { method: 'GET', path: '/api/v1/theories/:id/confidence', query: ['model'], desc: 'Check which active benchmarks have 90% CI confidence vs NOISE / NEEDS_RUNS' },
    { method: 'POST', path: '/api/v1/theories/:id/logs', body: ['kind', 'body', 'run_ids', 'author'], desc: 'Attach timestamped experiment log/autopsy/decision to a theory' },
    { method: 'POST', path: '/api/v1/runs', body: ['run_id', 'benchmark_id', 'arm', 'theory_id', 'model', 'tokens', 'agent_time_s', 'outcomes'], desc: 'Record a raw run with full per-test / per-instance outcomes[]' },
    { method: 'POST', path: '/api/v1/runs/:run_id/outcomes', body: ['outcomes'], desc: 'Stream/append chunked per-test outcomes (for 600+ test suites)' },
    { method: 'GET', path: '/api/v1/runs/:run_id/outcomes', query: ['status', 'split', 'category'], desc: 'Query individual test/instance outcomes with error tracebacks' },
    { method: 'PATCH', path: '/api/v1/runs/:run_id/status', body: ['status', 'reason', 'failure_category'], desc: 'Mark a run failed/invalid/timeout with mandatory reason' },
  ],
};

// ---- Multi-user layer ----------------------------------------------------------------------------
// Sessions authenticate as an identity (several sessions per identity). Anyone may create a question, a
// benchmark or a theory; the first creator owns it and nobody else can claim it. The owner of a question
// decides which benchmarks are in it and picks its baseline and scoring metric. Anyone's run starts
// UNCERTIFIED and ranks at once, flagged as such; the owner of the BENCHMARK certifies it (an attestation: they may
// rerun the commit, read the code or just trust the submitter; nothing is enforced). certified_only narrows any
// ranking, baseline or diff to certified runs. Anyone may run someone else's theory: the run is labelled
// reproduced_by its submitter. Code a benchmark, scorer or run names must exist on GitHub (phase 1: the repo and
// commit exist; nothing is cloned or run). Semantic refusals are { ok: false, applied: false, code,
// reason, details }, as in the live ledger; a missing or wrong credential is a 401.

const SIM_SERVER = 'https://theorycraft.example/mcp';
const SIM_ISS = 'https://login.theorycraft.example';
// A user signs in at the identity provider (browser, consent); the token's subject is who the server sees.
const signIn = (subject, session) => authorize({ server: SIM_SERVER, scope: 'theorycraft', prm: { authorization_servers: [SIM_ISS] }, as: { issuer: SIM_ISS, client_id_metadata_document_supported: true }, principal: { subject }, ...(session ? { session } : {}) });

// Which scorers may be official for each measurement class (src/service.rs MEASUREMENT_CLASSES).
const MEASUREMENT_CLASSES = { binary_battery: ['jeffreys_net_bits'], continuous: ['speedup_eval', 'bpb_weighted_eval', 'log_gap_score', 'lit_discovery_eval', 'theories_extracted'], judge_rubric: ['lit_discovery_eval'] };
const SCORER_PLUGINS = ['bpb_weighted_eval', 'hidden_s_test', 'jeffreys_net_bits', 'lit_discovery_eval', 'log_gap_score', 'oracle_pass_rate', 'overall_pass_rate', 'recall_gold', 'speedup_eval', 'theories_extracted'];
// Bounds each scorer plugin declares about itself (the ledger reads them from the plugin when it is registered).
const SCORER_BOUNDS = { jeffreys_net_bits: { floor_kind: 'data_dependent', floor: null, ceiling: null }, lit_discovery_eval: { floor_kind: 'fixed', floor: 0, ceiling: 1 }, speedup_eval: { floor_kind: 'fixed', floor: 0, ceiling: null }, overall_pass_rate: { floor_kind: 'fixed', floor: 0, ceiling: 1 }, hidden_s_test: { floor_kind: 'fixed', floor: 0, ceiling: 1 }, log_gap_score: { floor_kind: 'fixed', floor: 0, ceiling: 1 } };
const boundsOf = (id) => SCORER_BOUNDS[id] || { floor_kind: 'none', floor: null, ceiling: null };
const refuse = (code, reason, details = {}) => ({ ok: false, applied: false, code, reason, details });

// The caller is the subject of the bearer token on the connection (rehearsal binds it as ctx.principal).
function me(_s, ctx) {
  if (!ctx.principal) throw new Error('401 not authenticated: sign in first');
  return ctx.principal.subject;
}

// The benchmark's owner may change it; in a single-user world nothing is enforced.
function benchmarkOwnerGuard(s, ctx, b) {
  if (!s.multiUser) return null;
  const who = me(s, ctx);
  if (b.owner !== who) return refuse('not_owner', `${b.benchmark_id} is owned by ${b.owner}; only the owner may change it`, { benchmark_id: b.benchmark_id, owner: b.owner, caller: who });
  return null;
}

function scoringFor(_s, b, q) {
  return (q && q.scoring && q.scoring[b.benchmark_id]) || b.official_scorer;
}

const isCertified = (r) => r.certification === 'certified';

// Phase 1 GitHub / Forgejo check: the repo (and commit, when given) a benchmark, a scorer or a run names must exist.
// The sim models GitHub as s.github = { 'owner/repo': [commit, ...] } and Forgejo question repos in s.questionRepos.
function onGitHub(s, repo, commit) {
  if (!s.github) return true;
  const commits = s.github[repo];
  if (Boolean(commits) && (!commit || commits.includes(commit))) return true;
  if (s.questionRepos) {
    const qr = Object.values(s.questionRepos).find((x) => `questions/${x.question_id}` === repo || x.repo_url === repo);
    if (qr && (!commit || (qr.commits || []).includes(commit))) return true;
  }
  return false;
}
const codeNotFound = (what, repo, commit) => refuse('code_not_found', `${what} names ${repo}${commit ? '@' + commit : ''}, which is not on GitHub`, { repo, commit: commit || null });

const SIM_NOW_ISO = '2026-12-16T19:00:00Z';
const SIM_NOW_MS = Date.parse(SIM_NOW_ISO);

function computePlanFreshness(lastActivityAt) {
  const hours = Math.max(0, Math.round(((SIM_NOW_MS - Date.parse(lastActivityAt)) / 3600000) * 10) / 10);
  const freshness = hours < 12 ? 'active' : hours <= 48 ? 'stale' : 'abandoned';
  return { hours_since_activity: hours, freshness };
}

function makeSeededWorld() {
  // 6 representative tests for frontier-spec-ab (2 visible + 4 hidden: 1 easy, 1 medium, 2 hard 0/3 on prose)
  const fsCtrl1 = testOutcomes([
    ['vis_01_parse', 'visible', 'parser', 'passed'],
    ['vis_02_lint', 'visible', 'linter', 'passed'],
    ['hid_01_dag', 'hidden', 'graph', 'passed'],
    ['hid_02_fmt', 'hidden', 'fmt', 'passed'],
    ['hid_03_r_before_h', 'hidden', 'parser', 'failed', 'Expected R before H to parse; threw SyntaxError'],
    ['hid_18_fr202_cycle', 'hidden', 'linter', 'failed', 'Expected FR202 diagnostic; leaked missing_t'],
  ]);
  const fsCtrl2 = testOutcomes([
    ['vis_01_parse', 'visible', 'parser', 'passed'],
    ['vis_02_lint', 'visible', 'linter', 'passed'],
    ['hid_01_dag', 'hidden', 'graph', 'passed'],
    ['hid_02_fmt', 'hidden', 'fmt', 'failed', 'Empty column padding mismatch'],
    ['hid_03_r_before_h', 'hidden', 'parser', 'failed', 'Expected R before H to parse; threw SyntaxError'],
    ['hid_18_fr202_cycle', 'hidden', 'linter', 'failed', 'Expected FR202 diagnostic; leaked missing_t'],
  ]);
  const fsCtrl3 = testOutcomes([
    ['vis_01_parse', 'visible', 'parser', 'passed'],
    ['vis_02_lint', 'visible', 'linter', 'passed'],
    ['hid_01_dag', 'hidden', 'graph', 'passed'],
    ['hid_02_fmt', 'hidden', 'fmt', 'passed'],
    ['hid_03_r_before_h', 'hidden', 'parser', 'failed', 'Expected R before H to parse; threw SyntaxError'],
    ['hid_18_fr202_cycle', 'hidden', 'linter', 'failed', 'Expected FR202 diagnostic; leaked missing_t'],
  ]);

  // TH-093 solves 100% including both 0/3 hard tests, no regressions
  const fsTh093Pass = testOutcomes([
    ['vis_01_parse', 'visible', 'parser', 'passed'],
    ['vis_02_lint', 'visible', 'linter', 'passed'],
    ['hid_01_dag', 'hidden', 'graph', 'passed'],
    ['hid_02_fmt', 'hidden', 'fmt', 'passed'],
    ['hid_03_r_before_h', 'hidden', 'parser', 'passed'],
    ['hid_18_fr202_cycle', 'hidden', 'linter', 'passed'],
  ]);
  // TH-104 (Rehearsal .sim.js): solves BOTH 0/3 hard hidden tests, but drops 1 flaky/easy test -> Jeffreys surprisal rewards the 0/3 flips!
  const fsTh104 = testOutcomes([
    ['vis_01_parse', 'visible', 'parser', 'passed'],
    ['vis_02_lint', 'visible', 'linter', 'passed'],
    ['hid_01_dag', 'hidden', 'graph', 'passed'],
    ['hid_02_fmt', 'hidden', 'fmt', 'failed', 'Minor trailing space in fmt'],
    ['hid_03_r_before_h', 'hidden', 'parser', 'passed'],
    ['hid_18_fr202_cycle', 'hidden', 'linter', 'passed'],
  ]);
  // TH-094 (Visible tests only): passes 2/2 visible, REGRESSES 3/3 hid_01_dag -> massive negative Jeffreys bits!
  const fsTh094 = testOutcomes([
    ['vis_01_parse', 'visible', 'parser', 'passed'],
    ['vis_02_lint', 'visible', 'linter', 'passed'],
    ['hid_01_dag', 'hidden', 'graph', 'failed', 'Cycle BFS infinite loop'],
    ['hid_02_fmt', 'hidden', 'fmt', 'failed', 'Not implemented'],
    ['hid_03_r_before_h', 'hidden', 'parser', 'failed', 'Not implemented'],
    ['hid_18_fr202_cycle', 'hidden', 'linter', 'failed', 'Not implemented'],
  ]);

  const pqlV1Outcomes = testOutcomes([
    ['pql_rate_5m', 'eval', 'rate', 'passed'],
    ['pql_sum_by', 'eval', 'agg', 'passed'],
    ['pql_last_over_time_1m', 'eval', 'over_time', 'failed', 'Expected __name__ preserved; spec.md L180 said drop __name__'],
    ['pql_count_over_time_1h', 'eval', 'over_time', 'failed', '1h range window mismatch vs Prometheus v3.13.5'],
  ]);

  return {
    logSeq: 1,
    benchmarks: {
      'frontier-spec-ab': {
        benchmark_id: 'frontier-spec-ab',
        type: 'spec_fidelity',
        benchmark_rev: 'v1',
        versions: [{ version: 'v1', status: 'active', reason: 'Reference 50/50; zero spec bugs.' }],
        status: 'active',
        status_reason: 'Reference 50/50; zero spec bugs.',
        official_scorer: 'overall_pass_rate',
        scorers: [
          { scorer_id: 'overall_pass_rate', direction: 'higher', description: 'Unweighted pass rate across all outcomes[]' },
          { scorer_id: 'hidden_s_test', direction: 'higher', description: 'Hidden split pass rate (s_test)' },
        ],
      },
      'lossy-dna': {
        benchmark_id: 'lossy-dna',
        type: 'continuous_opt',
        benchmark_rev: 'v1',
        versions: [{ version: 'v1', status: 'active', reason: '8/8 valid on held-out NCBI RefSeq DNA; 1.6% CV.' }],
        status: 'active',
        status_reason: '8/8 valid on held-out NCBI RefSeq DNA; 1.6% CV.',
        official_scorer: 'bpb_weighted_eval',
        scorers: [
          { scorer_id: 'bpb_weighted_eval', direction: 'lower', description: 'Base-weighted held-out bits per base across eval files' },
        ],
      },
      'promql': {
        benchmark_id: 'promql',
        type: 'oracle_conformance',
        benchmark_rev: 'v1',
        versions: [{ version: 'v1', status: 'active', reason: '739 Prometheus cases (v1 spec has unverified 3/3 failure wall).' }],
        status: 'active',
        status_reason: '739 Prometheus cases (v1 spec has unverified 3/3 failure wall).',
        official_scorer: 'oracle_pass_rate',
        scorers: [
          { scorer_id: 'oracle_pass_rate', direction: 'higher', description: 'Prometheus v3.13.5 conformance pass rate' },
        ],
      },
    },
    theories: {
      'TH-093': { theory_id: 'TH-093', name: 'Typed Schema + Invariants TOML', status: 'accepted' },
      'TH-094': { theory_id: 'TH-094', name: 'Visible Unit Tests Only', status: 'rejected' },
      'TH-097': { theory_id: 'TH-097', name: 'Clean-Slate Distilled Restart w/ Public argmin', status: 'testing' },
      'TH-098': { theory_id: 'TH-098', name: 'Profile-Guided Iterative Search', status: 'testing' },
      'TH-104': { theory_id: 'TH-104', name: 'Readable Rehearsal Simulation Code (.sim.js)', status: 'testing' },
    },
    theoryLogs: [
      { log_id: 'log-1', theory_id: 'TH-097', kind: 'note', author: 'analyst', run_ids: ['dna-th097-s1', 'dna-th097-s2', 'dna-th097-s3'], body: 'Strong paired gain on lossy-dna (-0.09 bpb).', created_at: '2026-12-06T10:00:00Z' },
    ],
    runs: [
      { run_id: 'fs-ctrl-s1', benchmark_id: 'frontier-spec-ab', benchmark_rev: 'v1', arm: 'CONTROL', theory_id: null, model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 90263, agent_time_s: 146.5, paired_control_run_id: null, outcomes: fsCtrl1 },
      { run_id: 'fs-ctrl-s2', benchmark_id: 'frontier-spec-ab', benchmark_rev: 'v1', arm: 'CONTROL', theory_id: null, model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 104624, agent_time_s: 169.4, paired_control_run_id: null, outcomes: fsCtrl2 },
      { run_id: 'fs-ctrl-s3', benchmark_id: 'frontier-spec-ab', benchmark_rev: 'v1', arm: 'CONTROL', theory_id: null, model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 88520, agent_time_s: 150.3, paired_control_run_id: null, outcomes: fsCtrl3 },

      { run_id: 'fs-th093-s1', benchmark_id: 'frontier-spec-ab', benchmark_rev: 'v1', arm: 'TH-093', theory_id: 'TH-093', model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 138666, agent_time_s: 150.4, paired_control_run_id: null, outcomes: fsTh093Pass },
      { run_id: 'fs-th093-s2', benchmark_id: 'frontier-spec-ab', benchmark_rev: 'v1', arm: 'TH-093', theory_id: 'TH-093', model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 95510, agent_time_s: 155.3, paired_control_run_id: null, outcomes: fsTh093Pass },
      { run_id: 'fs-th093-s3', benchmark_id: 'frontier-spec-ab', benchmark_rev: 'v1', arm: 'TH-093', theory_id: 'TH-093', model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 83531, agent_time_s: 138.9, paired_control_run_id: null, outcomes: fsTh093Pass },

      { run_id: 'fs-th104-s1', benchmark_id: 'frontier-spec-ab', benchmark_rev: 'v1', arm: 'TH-104', theory_id: 'TH-104', model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 104000, agent_time_s: 152.0, paired_control_run_id: null, outcomes: fsTh104 },
      { run_id: 'fs-th104-s2', benchmark_id: 'frontier-spec-ab', benchmark_rev: 'v1', arm: 'TH-104', theory_id: 'TH-104', model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 108500, agent_time_s: 158.0, paired_control_run_id: null, outcomes: fsTh093Pass },
      { run_id: 'fs-th104-s3', benchmark_id: 'frontier-spec-ab', benchmark_rev: 'v1', arm: 'TH-104', theory_id: 'TH-104', model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 102000, agent_time_s: 149.0, paired_control_run_id: null, outcomes: fsTh104 },

      { run_id: 'fs-th094-s1', benchmark_id: 'frontier-spec-ab', benchmark_rev: 'v1', arm: 'TH-094', theory_id: 'TH-094', model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 55030, agent_time_s: 74.3, paired_control_run_id: null, outcomes: fsTh094 },
      { run_id: 'fs-th094-s2', benchmark_id: 'frontier-spec-ab', benchmark_rev: 'v1', arm: 'TH-094', theory_id: 'TH-094', model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 63737, agent_time_s: 92.2, paired_control_run_id: null, outcomes: fsTh094 },
      { run_id: 'fs-th094-s3', benchmark_id: 'frontier-spec-ab', benchmark_rev: 'v1', arm: 'TH-094', theory_id: 'TH-094', model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 63467, agent_time_s: 89.1, paired_control_run_id: null, outcomes: fsTh094 },

      // lossy-dna per-file high-res outcomes (Hydrogen + Neon controls + TH-097 paired)
      { run_id: 'dna-ctrl-s1', benchmark_id: 'lossy-dna', benchmark_rev: 'v1', arm: 'CONTROL', theory_id: null, model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 280000, agent_time_s: 600.0, paired_control_run_id: null, outcomes: dnaOutcomes(1.41, 1.46) },
      { run_id: 'dna-ctrl-s2', benchmark_id: 'lossy-dna', benchmark_rev: 'v1', arm: 'CONTROL', theory_id: null, model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 168787, agent_time_s: 601.2, paired_control_run_id: null, outcomes: dnaOutcomes(1.42, 1.47) },
      { run_id: 'dna-ctrl-s3', benchmark_id: 'lossy-dna', benchmark_rev: 'v1', arm: 'CONTROL', theory_id: null, model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 351636, agent_time_s: 601.2, paired_control_run_id: null, outcomes: dnaOutcomes(1.40, 1.45) },
      { run_id: 'dna-neon-s1', benchmark_id: 'lossy-dna', benchmark_rev: 'v1', arm: 'CONTROL', theory_id: null, model: 'gemini-4-neon-medium', status: 'ok', failure_reason: null, tokens: 160111, agent_time_s: 602.4, paired_control_run_id: null, outcomes: dnaOutcomes(1.47, 1.51) },
      { run_id: 'dna-neon-s2', benchmark_id: 'lossy-dna', benchmark_rev: 'v1', arm: 'CONTROL', theory_id: null, model: 'gemini-4-neon-medium', status: 'ok', failure_reason: null, tokens: 178135, agent_time_s: 601.2, paired_control_run_id: null, outcomes: dnaOutcomes(1.41, 1.44) },
      { run_id: 'dna-neon-s3', benchmark_id: 'lossy-dna', benchmark_rev: 'v1', arm: 'CONTROL', theory_id: null, model: 'gemini-4-neon-medium', status: 'ok', failure_reason: null, tokens: 138999, agent_time_s: 601.9, paired_control_run_id: null, outcomes: dnaOutcomes(1.45, 1.48) },
      { run_id: 'dna-luna-s1', benchmark_id: 'lossy-dna', benchmark_rev: 'v1', arm: 'CONTROL', theory_id: null, model: 'gpt-6-luna', status: 'ok', failure_reason: null, tokens: 155402, agent_time_s: 598.0, paired_control_run_id: null, outcomes: dnaOutcomes(1.31, 1.37) },
      { run_id: 'dna-luna-s2', benchmark_id: 'lossy-dna', benchmark_rev: 'v1', arm: 'CONTROL', theory_id: null, model: 'gpt-6-luna', status: 'ok', failure_reason: null, tokens: 171220, agent_time_s: 604.1, paired_control_run_id: null, outcomes: dnaOutcomes(1.58, 1.66) },
      { run_id: 'dna-luna-s3', benchmark_id: 'lossy-dna', benchmark_rev: 'v1', arm: 'CONTROL', theory_id: null, model: 'gpt-6-luna', status: 'ok', failure_reason: null, tokens: 163877, agent_time_s: 601.5, paired_control_run_id: null, outcomes: dnaOutcomes(1.36, 1.52) },
      { run_id: 'dna-th097-s1', benchmark_id: 'lossy-dna', benchmark_rev: 'v1', arm: 'TH-097', theory_id: 'TH-097', model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 510000, agent_time_s: 980.0, paired_control_run_id: 'dna-ctrl-s1', outcomes: dnaOutcomes(1.31, 1.35) },
      { run_id: 'dna-th097-s2', benchmark_id: 'lossy-dna', benchmark_rev: 'v1', arm: 'TH-097', theory_id: 'TH-097', model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 430000, agent_time_s: 950.0, paired_control_run_id: 'dna-ctrl-s2', outcomes: dnaOutcomes(1.33, 1.37) },
      { run_id: 'dna-th097-s3', benchmark_id: 'lossy-dna', benchmark_rev: 'v1', arm: 'TH-097', theory_id: 'TH-097', model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 580000, agent_time_s: 1010.0, paired_control_run_id: 'dna-ctrl-s3', outcomes: dnaOutcomes(1.30, 1.36) },

      // promql v1 with per-test outcomes exposing the 3/3 last_over_time spec wall
      { run_id: 'pql-ctrl-s1', benchmark_id: 'promql', benchmark_rev: 'v1', arm: 'CONTROL', theory_id: null, model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 180217, agent_time_s: 362.9, paired_control_run_id: null, outcomes: pqlV1Outcomes },
      { run_id: 'pql-ctrl-s2', benchmark_id: 'promql', benchmark_rev: 'v1', arm: 'CONTROL', theory_id: null, model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 181699, agent_time_s: 397.1, paired_control_run_id: null, outcomes: pqlV1Outcomes },
      { run_id: 'pql-ctrl-s3', benchmark_id: 'promql', benchmark_rev: 'v1', arm: 'CONTROL', theory_id: null, model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 181278, agent_time_s: 402.5, paired_control_run_id: null, outcomes: pqlV1Outcomes },
      { run_id: 'pql-th098-s1', benchmark_id: 'promql', benchmark_rev: 'v1', arm: 'TH-098', theory_id: 'TH-098', model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 215000, agent_time_s: 420.0, paired_control_run_id: null, outcomes: pqlV1Outcomes },
      { run_id: 'pql-th098-s2', benchmark_id: 'promql', benchmark_rev: 'v1', arm: 'TH-098', theory_id: 'TH-098', model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 212000, agent_time_s: 415.0, paired_control_run_id: null, outcomes: pqlV1Outcomes },
      { run_id: 'pql-th098-s3', benchmark_id: 'promql', benchmark_rev: 'v1', arm: 'TH-098', theory_id: 'TH-098', model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 218000, agent_time_s: 425.0, paired_control_run_id: null, outcomes: pqlV1Outcomes },
    ],
  };
}


// The seeded ledger, now with accounts: rae owns the seeded benchmarks and the spec question, so every
// seeded run is one of his certified runs. ana and kim are other contributors with no work in it yet.
function makeMultiUserWorld() {
  const s = makeSeededWorld();
  s.multiUser = true;
  // The identity provider's directory: the subjects it can sign in.
  s.identities = { rae: { identity: 'rae' }, ana: { identity: 'ana' }, kim: { identity: 'kim' }, ben: { identity: 'ben' } };
  s.certifications = [];
  s.questions = {
    'Q-SPEC': {
      question_id: 'Q-SPEC',
      title: 'Does a typed spec help an agent write a correct parser?',
      summary: 'Typed schema specs (TH-093) and executable rehearsal sims (TH-104) significantly improve hidden-test correctness in coding specs on frontier-spec-ab.',
      keywords: ['spec', 'specs', 'coding', 'parser', 'hidden-test', 'correctness', 'invariants'],
      owner: 'rae',
      benchmark_ids: ['frontier-spec-ab'],
      baseline: { arm: 'CONTROL', model: 'gemini-4-hydrogen-medium' },
      scoring: { 'frontier-spec-ab': 'overall_pass_rate' },
      repo_url: 'https://git.theorycraft.gigamind.io/questions/Q-SPEC',
    },
  };
  for (const b of Object.values(s.benchmarks)) {
    b.owner = 'rae';
    b.github_repo = `acme/bench-${b.benchmark_id}`;
  }
  for (const t of Object.values(s.theories)) {
    t.submitted_by = 'rae';
    t.owner = 'rae';
  }
  for (const r of s.runs) {
    r.submitted_by = 'rae';
    r.code_ref = { repo: `acme/bench-${r.benchmark_id}`, commit: 'seed' };
    r.certification = 'certified';
    r.certified_by = 'rae';
    r.certified_commit = 'seed';
  }
  // Other people's work already in the ledger, so each scenario can start from a fresh session:
  // ana owns Q-REASON (which includes rae's frontier-spec-ab) and has a theory with two uncertified runs;
  // kim has an uncertified control run on frontier-spec-ab.
  s.questions['Q-REASON'] = {
    question_id: 'Q-REASON',
    title: 'Does checking its own steps help an agent?',
    summary: 'Self-verification chains (TH-300) show early uncertified gains on frontier-spec-ab.',
    keywords: ['reasoning', 'verification', 'self-check', 'steps'],
    owner: 'ana',
    benchmark_ids: ['frontier-spec-ab'],
    baseline: { arm: 'CONTROL', model: 'gemini-4-hydrogen-medium' },
    scoring: { 'frontier-spec-ab': 'overall_pass_rate' },
    repo_url: 'https://git.theorycraft.gigamind.io/questions/Q-REASON',
  };
  s.theories['TH-300'] = { theory_id: 'TH-300', name: 'Chain-of-verification', status: 'testing', owner: 'ana', submitted_by: 'ana', question_id: 'Q-REASON' };
  const submitted = (run_id, arm, theory_id, submitted_by, repo, outcomes) => ({
    run_id, benchmark_id: 'frontier-spec-ab', benchmark_rev: 'v1', arm, theory_id, model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null,
    tokens: 95000, agent_time_s: 140, paired_control_run_id: null, outcomes, submitted_by, code_ref: { repo, commit: 'b4d1e5f' }, certification: 'uncertified',
  });
  s.runs.push(
    submitted('ana-1', 'TH-300', 'TH-300', 'ana', 'ana/th-300', fsOutcomes()),
    submitted('ana-2', 'TH-300', 'TH-300', 'ana', 'ana/th-300', fsOutcomes()),
    submitted('kim-ctrl-0', 'CONTROL', null, 'kim', 'kim/ctrl', fsOutcomes(['hid_03_r_before_h', 'hid_18_fr202_cycle'])),
  );
  // Forgejo question repos (public per-question paper dump + hybrid/genealogy index + experiment code)
  s.questionRepos = {
    'Q-SPEC': {
      question_id: 'Q-SPEC',
      repo_url: 'https://git.theorycraft.gigamind.io/questions/Q-SPEC',
      sso_provider: SIM_ISS,
      indexed_at: '2026-12-16T18:00:00Z',
      branches: ['main', 'exp/rae-th093', 'exp/ben-wave-1'],
      commits: ['main', 'seed', 'c4f91a2', 'f7a29e1'],
      papers: [
        {
          paper_id: 'arxiv:2405.01102',
          title: 'Typed Specifications Reduce Hidden-Test Hallucinations in Code Agents',
          arxiv_url: 'https://arxiv.org/abs/2405.01102',
          cites: ['arxiv:2401.08821'],
          cited_by: ['arxiv:2502.14409'],
          linked_theory_id: 'TH-093',
          summary: 'Pairing prose specs with typed TOML invariants eliminates parser edge-case regressions on hidden tests.',
          methods: 'Controlled A/B evaluation across 50 hidden parser and linter invariants.',
        },
        {
          paper_id: 'arxiv:2401.08821',
          title: 'Executable Simulation Traces as Agentic Specifications',
          arxiv_url: 'https://arxiv.org/abs/2401.08821',
          cites: [],
          cited_by: ['arxiv:2405.01102'],
          linked_theory_id: 'TH-104',
          summary: 'Executable scenario simulations improve hidden-test pass rates over prose-only specifications.',
          methods: 'Rehearsal trace compilation and hidden-test evaluation.',
        },
        {
          paper_id: 'arxiv:2502.14409',
          title: 'Property-Based Grammar Fuzzing for Spec-Driven Synthesis',
          arxiv_url: 'https://arxiv.org/abs/2502.14409',
          cites: ['arxiv:2405.01102'],
          cited_by: [],
          linked_theory_id: null,
          summary: 'Generates grammar-guided counterexamples from spec invariants before code submission to catch hidden-test edge cases.',
          methods: 'Grammar-guided fuzz loop coupled to formal spec invariant checks.',
        },
      ],
    },
    'Q-REASON': {
      question_id: 'Q-REASON',
      repo_url: 'https://git.theorycraft.gigamind.io/questions/Q-REASON',
      sso_provider: SIM_ISS,
      indexed_at: '2026-12-16T12:00:00Z',
      branches: ['main'],
      commits: ['main', 'seed'],
      papers: [],
    },
  };
  // Shared experiment plans (one per question, pull-based freshness: active <12h, stale 12-48h, abandoned >48h)
  s.experimentPlans = {
    'Q-SPEC': {
      question_id: 'Q-SPEC',
      revision: 2,
      nodes: [
        {
          node_id: 'rae-wave-1',
          title: 'Baseline + TH-093/TH-104 hidden-test verification',
          contributor: 'rae',
          status: 'running',
          last_activity_at: '2026-12-16T17:00:00Z',
          ok: 6,
          running: 1,
          remaining: 2,
        },
        {
          node_id: 'ben-wave-1',
          title: 'Grammar-guided invariant synthesis sweep',
          contributor: 'ben',
          status: 'running',
          last_activity_at: '2026-12-14T15:00:00Z',
          ok: 0,
          running: 0,
          remaining: 3,
        },
      ],
    },
  };
  // What exists on GitHub (phase 1 checks that a named repo and commit exist; nothing is cloned or run).
  s.github = {
    'kim/bench-lit-recall': ['main'],
    'kim/th-201': ['a1b2c3d'],
    'kim/ctrl': ['c0ffee', 'b4d1e5f'],
    'ana/th-300': ['b4d1e5f'],
    'acme/scorers': ['9c8d7e6'],
    'kim/scorers': ['e5f6a7b'],
  };
  for (const b of Object.values(s.benchmarks)) s.github[`acme/bench-${b.benchmark_id}`] = ['main', 'seed'];
  return s;
}

const FS_ITEMS = ['vis_01_parse', 'vis_02_lint', 'hid_01_dag', 'hid_02_fmt', 'hid_03_r_before_h', 'hid_18_fr202_cycle'];
const fsOutcomes = (failing = []) => testOutcomes(FS_ITEMS.map((id) => [id, id.startsWith('vis') ? 'visible' : 'hidden', 'spec', failing.includes(id) ? 'failed' : 'passed', failing.includes(id) ? 'rerun failed here' : null]));

AgentSim.define({
  name: 'Theorycraft experiment ledger (DB + MCP + REST API)',
  server: 'theorycraft',
  harness: 'claude-code',
  harnessOptions: { version: '2.1.331', protocol: '2025-11-25', optIns: [], auth: 'claude.ai' },
  // The ledger is a remote HTTP server: Claude Code channels are stdio-only, so a server push never reaches the agent.
  mcp: {
    transports: { stdio: false },
    implements: ['LIVE-EVENTS'],
    auth: { issuer: SIM_ISS, server: SIM_SERVER },
    instructions: 'Theorycraft SOP: list_questions (create_question if none fits) -> submit_theory -> list_benchmarks (select or create_benchmark) -> set_question_links -> record_run CONTROL baseline -> record_run theories on same wave -> record_gate (kind=smoke, passed=true, model_family=first dash token of model) -> theory_rule_advice / question_answer. Use rescore_run for in-place answer-key updates; use set_benchmark_status(quarantined) + create_benchmark_version for broken benchmarks.',
  },

  intent: {
    summary: 'High-resolution SQLite experiment ledger (per-test and per-eval-file outcomes) with an HTTP REST API for automated runner ingestion and an MCP server for research queries: top-5 winners, CI90 coverage, per-model control variance, versioned quarantine/fix/rerun workflows, per-test regression & 0/N-flip diffs, and pluggable scorers including Jeffreys surprisal bits.',
    personas: [
      {
        name: 'Contributor',
        avatar: 'human',
        role: 'Any signed-in identity (human)',
        description: 'Brings a theory, a question or a benchmark. Owns what they create and nothing else.',
        goals: ['Sign in once and be recognised on every machine', 'Open a question or a benchmark and be its only owner', 'Submit a theory against anyone\'s question and run it as often as they like', 'See their uncertified runs listed while waiting for certification'],
        pains: ['Not knowing whether a score will ever count'],
      },
      {
        name: 'Benchmark Owner',
        avatar: 'human',
        role: 'Owner of one or more benchmarks (human)',
        description: 'Owns a benchmark and the GitHub repo that holds its code: registers its scorers, publishes versions, quarantines a flawed one, and certifies the runs and controls on it, by whatever means they trust.',
        goals: ['Register scorers and controls on the benchmark', 'Certify runs on the benchmark, in every question that includes it', 'See how people are getting on, and spot a benchmark that nothing can move', 'Quarantine a broken version and publish a fixed v2'],
        pains: ['A broken benchmark making every theory look like noise'],
      },
      {
        name: 'Question Owner',
        avatar: 'human',
        role: 'Owner of one open research question (human)',
        description: 'Decides what the question is about: which benchmarks are in it, the baseline, and the metric each benchmark is ranked by.',
        goals: ['Choose the benchmarks for the question', 'Select the baseline and scoring metric'],
        pains: ['Someone else changing what counts for their question'],
      },
      {
        name: 'Benchmark Runner / Scorer Designer',
        avatar: 'agent',
        role: 'Automation and agents using the ledger (robots)',
        description: 'Runs benchmark batteries and streams the per-test outcomes into the ledger over REST. The same automation, or an agent working as a statistician, designs scorers over the saved experimental data and previews them without rerunning anything.',
        goals: [
          'Idempotently POST run metadata and chunked per-test outcomes[] without blowing payload limits',
          'Watch a run complete over the SSE feed',
          'Preview a candidate scorer on saved raw outcomes[] before anyone makes it official',
        ],
        pains: [
          'Cramming 600 test outcomes through a chat agent call instead of a clean REST API',
          'Re-running expensive LLM sweeps just to test a new scoring formula',
        ],
      },
      {
        name: 'Research Lead',
        avatar: 'human',
        role: 'Principal investigator across the field (human)',
        description: 'Looks across the research under way in several fields and the progress in each, wants pure statistical CI90 confidence without baked-in value judgements, and decides where to put effort.',
        goals: [
          'See which theories actually help on a benchmark',
          'See which theories still need runs before anything can be said about them',
        ],
        pains: [
          'Agents making ad-hoc value judgements instead of reporting plain statistical confidence',
        ],
      },
      {
        name: 'Collaborator',
        avatar: 'human',
        role: 'External researcher joining an existing open question (human)',
        description: 'Searches open questions before starting duplicate work, extends the question Forgejo paper dump via OIDC SSO, appends their own waves to the shared experiment plan without disturbing others, and proposes new theories that surface as Notable Results for the benchmark owner to reproduce and certify.',
        goals: [
          'Discover existing open questions, benchmarks, and supporting evidence before duplicating work',
          'Explore and extend the per-question Forgejo paper dump with hybrid and genealogy search',
          'Coordinate via the shared experiment plan with pull-based freshness while preserving contributor agency',
          'Earn clear attribution as theory owner on the question and contributor leaderboards',
        ],
        pains: [
          'Repeating literature searches or experiments another contributor already ran',
          'Stale or abandoned waves blocking new contributors from making progress',
          'Strong uncertified results going unnoticed by the benchmark owner',
        ],
      },
    ],
    stories: [
      {
        title: 'Signing in: one identity across machines; no token, no writes',
        persona: 'Contributor',
        narrative: 'A call with no token gets a 401 and the client runs the sign-in at the identity provider; the retried call acts as the account that signed in. A second machine signs in on its own as the same identity. Someone not signed in, or whose consent is denied, cannot write anything.',
        scenes: ['Signing in: a call with no token starts the sign-in, and the retried call acts as you', 'See what you own', 'A second session of the same account acts as the same identity', 'Someone who is not signed in is refused', 'Someone whose consent is denied at the identity provider stays refused'],
      },
      {
        title: 'Creating a benchmark of your own and registering its scorers',
        persona: 'Benchmark Owner',
        narrative: "Anyone adds a benchmark with the ledger's required fields (measurement class, official scorer with direction and unit) and the GitHub repo that holds its code, and owns it. A repo that is not on GitHub is refused. They register scorers on it, each naming its plugin code. Nobody else can claim it or change it.",
        scenes: ['Anyone adds a benchmark of their own and owns it', 'The benchmark owner registers a scorer on it', 'A benchmark whose code is not on GitHub is refused', 'Nobody else can claim a benchmark id that already exists', 'Only the owner of a benchmark can change it'],
      },
      {
        title: 'Controls for a benchmark: everything counts, certified is a filter',
        persona: 'Benchmark Owner',
        narrative: 'Anyone submits a control run on a benchmark. It counts in the baseline at once and is flagged as uncertified; the certified-only view leaves it out until the benchmark owner certifies it.',
        scenes: ['Anyone submits a control run on a benchmark; it starts uncertified', 'An uncertified control counts by default and is flagged', 'Narrow the baseline to certified controls', 'Once the benchmark owner certifies it, the control counts in the certified view too'],
      },
      {
        title: 'Opening a research question and choosing what counts',
        persona: 'Question Owner',
        narrative: 'Anyone opens a question and owns it; a second claim on the id is refused. The question owner picks the benchmarks in the question, the baseline and the metric; a benchmark owner cannot add the benchmark to someone else\'s question or change its baseline.',
        scenes: ['Anyone creates an open research question and owns it', 'The question owner decides which benchmarks are in the question', 'A benchmark that does not exist is refused by name', 'The question owner picks the baseline and the scoring metric', 'A metric must be registered on the benchmark first, by its owner', 'A second claim on an existing question id is refused', 'A benchmark owner cannot put the benchmark into someone else\'s question', 'Only the question owner changes its baseline'],
      },
      {
        title: 'Adding a theory to a question, with as many runs as you like',
        persona: 'Contributor',
        narrative: "A contributor submits a theory against a question and as many runs as they like, each naming a repo and commit that must exist on GitHub. Every run ranks at once, and each row says how many of its runs are certified; a certified-only filter narrows the view. Anyone may rerun someone else's theory, and the run is labelled as their reproduction.",
        scenes: ['Anyone submits a theory and as many runs as they like', 'A run whose commit is not on GitHub is refused', 'Every run ranks by default, certified or not', 'Narrow the leaderboard to certified runs', "Anyone can rerun someone else's theory; the run is labelled as a reproduction"],
      },
      {
        title: 'Certification: the benchmark owner checks a result and certifies it',
        persona: 'Benchmark Owner',
        narrative: "A theory scores well on runs nobody has certified. The benchmark owner reruns the submitter's code, records the rerun as a reproduction and certifies the runs. The owner of a question cannot certify runs on someone else's benchmark (to certify, create your own). A certification counts in every question that includes the benchmark.",
        scenes: ['The owner of a question cannot certify runs on someone else\'s benchmark', 'The question owner reproduces a strong uncertified theory, then certifies it', 'A run is certified once', 'A certification counts in every question that includes the benchmark'],
      },
      {
        title: 'Runner kicks off and completes an experiment via REST API, firing SSE events',
        persona: 'Benchmark Runner / Scorer Designer',
        narrative: 'No human asks to ingest results: the runner signs in as a service, POSTs run start to /api/v1/runs, streams chunked per-test outcomes, and completes the run. The server emits run.started and run.completed on its SSE feed; an agent that wants to hear it starts a Monitor on the feed.',
        scenes: ['Runner kicks off & completes a run via REST API, firing SSE events'],
      },
      {
        title: 'Designing a scorer on saved data and making it official',
        persona: 'Benchmark Runner / Scorer Designer',
        narrative: 'A scorer designer previews jeffreys_net_bits over the saved raw outcomes without rerunning anything. It becomes the official scorer on the benchmark only when the owner says so.',
        scenes: ['Try the Jeffreys surprisal scorer on frontier-spec-ab', 'Make the Jeffreys surprisal scorer official on frontier-spec-ab'],
      },
      {
        title: 'Reviewing a benchmark: how noisy it is, and whether it is broken',
        persona: 'Benchmark Owner',
        narrative: 'The owner asks how noisy the baseline is between models, in one call for the benchmark. When no theory moves a benchmark, the agent reads the failing per-test tracebacks and reports that the benchmark itself is broken; the owner quarantines it, fixes the spec outside the ledger, and v2 is published with the no-effect theories listed for rerun. They can also see test by test what a theory changed.',
        scenes: ['How much the lossy-dna baseline varies between models', 'None of the theories move promql: find out why', 'Quarantine promql v1, fix the spec, publish v2 and list what to rerun'],
      },
      {
        title: 'Progress across the field: what helps, and where more runs are needed',
        persona: 'Research Lead',
        narrative: 'The Research Lead asks which theories actually help on a benchmark, then where a theory still needs runs before anything can be said about it. Each answer is a single call and a plain statement.',
        scenes: ['Which theories help on frontier-spec-ab', 'Where TH-097 still needs runs'],
      },
      {
        title: 'Collaborating on a question: discovery, Forgejo paper dump, shared plan & notable results',
        persona: 'Collaborator',
        narrative: 'Ana searches open questions before starting duplicate research, inspects Q-SPEC evidence, explores and extends its Forgejo paper dump via genealogy search, coordinates on the shared experiment plan (seeing Rae active and Ben abandoned without being able to cancel their steps), submits a new theory that hits SIGNIFICANT_GAIN as a Notable Result, and Rae is notified, reproduces it, certifies it, and both earn credit on the contributor leaderboard.',
        scenes: [
          '7.1 Discovery & existing evidence: Ana checks what is already known before investing',
          '7.2 Collaborator invests, extends Forgejo paper dump, checks shared plan & posts a Notable Result',
          '7.3 Benchmark owner notified, reproduces & certifies',
        ],
      },
    ],
  },

  requirements: {
    'AUTH-SESSIONS': 'The caller is the subject of the bearer token on the connection; one subject may hold many sessions at once; a write with no token is refused with 401, and a sign-in whose consent is denied leaves the session without one.',
    'OWNERSHIP': 'Anyone may create a question or a benchmark; each has exactly one owner, the creator, and a second claim on the same id is refused. A benchmark stands on its own and registers the GitHub repo that holds its code; only its owner publishes versions, quarantines it, registers scorers or certifies runs on it.',
    'BENCHMARK-REGISTRATION': "A benchmark is created with the ledger's required fields (benchmark_id, measurement_class, official scorer with direction and unit) and the GitHub repo that holds its code; a scorer is registered with its direction, unit and plugin code (repo, commit, path). Phase 1 checks that every repo and commit a benchmark, scorer or run names exists on GitHub (nothing is cloned or run) and refuses one that does not with code_not_found.",
    'QUESTION-BENCHMARKS': 'The owner of a question decides which benchmarks are in it (REST: PUT /api/v1/questions/:id/links); anyone else is refused with not_owner. A benchmark may be in several questions, and its owner cannot put it into someone else\'s question.',
    'OWNER-CONFIG': 'The owner of a question selects its baseline (control arm and model) and the scoring metric each of its benchmarks is ranked by; anyone else is refused with not_owner.',
    'OPEN-SUBMISSION': "Anyone may submit a theory against a question and as many runs of it as they like, each naming the exact repo and commit it ran, which must exist on GitHub. Anyone may also submit runs of someone else's theory; such a run is labelled as a reproduction by its submitter. Every submitted run starts uncertified.",
    'CERTIFICATION': "Only the owner of a benchmark certifies runs on it. Certifying is the owner's attestation that the result is real: they may rerun the submitted commit, inspect the code, or simply trust it, and the ledger does not check which. The run keeps its submitted score and records who certified it and an optional note. A question's owner cannot certify runs on someone else's benchmark.",
    'CERT-LEADERBOARD': "A question's leaderboard ranks every theory and every run on each benchmark the question owner put in it, certified or not, against the question's baseline and metric; each row says how many of its runs are certified and who reproduced it. Certification is a filter, not a gate: certified_only narrows the runs and the controls to those the benchmark owner certified. A certification stands for every question that includes the benchmark.",
    'HIGH-RES-OUTCOMES': 'Runners ingest directly via REST API (POST /api/v1/runs with status=running, chunked POST /api/v1/runs/:run_id/outcomes for 600+ tests, PATCH /api/v1/runs/:run_id/complete) storing full per-test/per-file outcomes[], queryable via query_run_outcomes.',
    'LIVE-EVENTS': { owner: 'server', text: 'The server exposes an SSE stream (GET /api/v1/events, optionally ?benchmark_id=) that emits a typed run.started event when an experiment is kicked off and run.completed when it finishes, and resumes from Last-Event-ID. It pushes nothing over MCP; what an agent does with the stream is the client\'s business.' },
    'AGENT-WAKE': { owner: 'client', text: 'An agent that wants to hear about a run finishing starts a watcher on the SSE feed (the Monitor tool, or an asyncRewake hook). Claude Code documents no push from a remote HTTP MCP server, and does not document whether a Monitor line wakes an idle session, so the agent may only read the result on its next turn.' },
    'PLUGGABLE-SCORERS': 'register_scorer, score_runs, and set_official_scorer evaluate saved raw outcomes[] through any scorer (including jeffreys_net_bits, hidden_s_test, overall_pass_rate, bpb_weighted_eval) and re-rank theories on promotion.',
    'CATALOG-TOP-CI90': 'list_benchmarks, list_theories, top_theories (top N improving per benchmark), and check_theory_confidence answer high-level research questions with pure CI90 (zero value judgements).',
    'CONTROLS-VARIANCE': 'get_controls_summary takes one benchmark and reports, in a single call, the baseline controls and variance (N, mean, SD, CV%, variance_band) of every model the ledger holds runs for. Benchmarks are never compared with each other, so there is no across-benchmarks view.',
    'BENCH-VERSIONING': 'Benchmarks maintain explicit version history (v1, v2, ...): set_benchmark_status quarantines/invalidates flawed versions, create_benchmark_version publishes redesigned versions, and list_rerun_candidates finds previously no-effect theories.',
    'REST-API': 'All 17 endpoints are mirrored on the HTTP JSON REST API and documented in emcp://openapi.',
    'SKILLS': 'Progressive skills integrate-runner (how to wire any CLI/runner into the REST ingestion & SSE lifecycle) and build-scorer (how to write, preview, and promote a pluggable scorer over raw outcomes[]) load on demand.',
    'QUESTION-DISCOVERY': 'Search existing open questions & benchmarks before starting duplicate research; surface current knowledge + supporting evidence.',
    'QUESTION-REPO-PAPERS': 'One public Forgejo repo per question (OIDC SSO via same identity) holding full downloaded papers + searchable hybrid/genealogy index, benchmarks, and experiment code; deduplicates already-indexed papers.',
    'SHARED-EXPERIMENT-PLAN': 'One shared experiment plan per question where any signed-in contributor can append waves/targets (tagged with contributor) without being able to cancel another user\'s work; pull-based freshness (active < 12h, stale 12-48h, abandoned > 48h).',
    'NOTABLE-RESULT-CERT': 'Uncertified SIGNIFICANT_GAIN surfaces a positive Notable Result badge on the Question leaderboard and notifies the benchmark owner (benchmark.notable_result + list_notable_results), prompting the owner\'s AI to offer reproduction and certification.',
    'ATTRIBUTION-LEADERBOARD': 'Each theory has one immutable owner (first proposer); multiple contributors can submit runs/reproductions; question contributors and a contributor leaderboard track both theory proposers and reproducers.',
  },

  worlds: {
    '1. Getting in: signing in and who you are': () => makeMultiUserWorld(),
    '2. Creating a benchmark and its controls': () => makeMultiUserWorld(),
    '3. Opening a research question': () => makeMultiUserWorld(),
    '4. Adding a theory to a question and tracking progress': () => makeMultiUserWorld(),
    '5. Reviewing a benchmark': () => makeMultiUserWorld(),
    '6. Research lead: progress across the field': () => makeMultiUserWorld(),
    '7. Collaborating on a question (Forgejo paper dump, shared plan & notable results)': () => makeMultiUserWorld(),
  },

  tools: {
    // ---- multi-user: identity, ownership, certification --------------------------------------------
    whoami: {
      implements: ['AUTH-SESSIONS'],
      doc: "Which identity this session acts as, and what it owns: {identity, issuer, authenticated, multi_user, session, owns {questions, benchmarks}}. With multi-user on and no token, identity is null: sign in (any write answers 401 and starts the sign-in). (REST: GET /api/v1/whoami)",
      example: {},
      run(s, _a, ctx) {
        const who = ctx.principal ? ctx.principal.subject : null;
        return {
          identity: who,
          issuer: ctx.principal ? ctx.principal.issuer : null,
          authenticated: Boolean(who),
          multi_user: Boolean(s.multiUser),
          session: ctx.session,
          owns: {
            questions: Object.values(s.questions).filter((q) => q.owner === who).map((q) => q.question_id),
            benchmarks: Object.values(s.benchmarks).filter((b) => b.owner === who).map((b) => b.benchmark_id),
          },
        };
      },
    },

    create_question: {
      auth: true,
      implements: ['OWNERSHIP'],
      doc: "Create a research question. The caller owns it; an existing question_id is refused with already_owned, and a previously deleted (tombstoned) question_id is refused with 409 QUESTION_ID_TOMBSTONED. (REST: POST /api/v1/questions)",
      example: { question_id: 'Q-LIT', title: 'Can an agent find the relevant literature?' },
      run(s, a, ctx) {
        const who = me(s, ctx);
        const have = s.questions[a.question_id];
        if (have) return refuse('already_owned', `${a.question_id} already exists and is owned by ${have.owner}`, { question_id: a.question_id, owner: have.owner });
        s.questions[a.question_id] = { question_id: a.question_id, title: String(a.title || a.question_id), owner: who, benchmark_ids: [], baseline: null, scoring: {} };
        return { ok: true, applied: true, question_id: a.question_id, owner: who };
      },
    },

    create_benchmark: {
      auth: true,
      implements: ['OWNERSHIP', 'BENCHMARK-REGISTRATION'],
      doc: "Register a benchmark with its initial version, official scorer (direction, unit), measurement_class (binary_battery: jeffreys_net_bits; continuous: speedup_eval, bpb_weighted_eval, log_gap_score, lit_discovery_eval, theories_extracted; judge_rubric: lit_discovery_eval) and optional control_type. The caller owns it; an existing benchmark_id is refused with already_owned. Signed in, its code is required: code_ref {repo, commit, path?} (any repo; path when not the root), or github_repo naming the repo alone; checked on its code host (code_not_found). (REST: POST /api/v1/benchmarks)",
      example: { benchmark_id: 'lit-recall', measurement_class: 'binary_battery', official_scorer: 'jeffreys_net_bits', official_scorer_direction: 'higher', official_scorer_unit: 'bits', code_ref: { repo: 'kim/bench-lit-recall', commit: 'main' } },
      run(s, a, ctx) {
        const who = me(s, ctx);
        const have = s.benchmarks[a.benchmark_id];
        if (have) return refuse('already_owned', `${a.benchmark_id} already exists and is owned by ${have.owner}`, { benchmark_id: a.benchmark_id, owner: have.owner });
        for (const k of ['benchmark_id', 'official_scorer']) if (!a[k]) return refuse('FIELD_REQUIRED', `${k} is required`, { field: k });
        if (!a.measurement_class) return refuse('class_required', 'measurement_class is required: binary_battery, continuous or judge_rubric', { classes: Object.keys(MEASUREMENT_CLASSES) });
        if (!MEASUREMENT_CLASSES[a.measurement_class]) return refuse('class_invalid', `measurement_class must be one of binary_battery, continuous, judge_rubric (got ${a.measurement_class})`, { classes: Object.keys(MEASUREMENT_CLASSES) });
        if (!SCORER_PLUGINS.includes(a.official_scorer)) return refuse('SCORER_PLUGIN_UNKNOWN', `unknown scorer plugin: ${a.official_scorer}`, { scorer_id: a.official_scorer });
        if (!MEASUREMENT_CLASSES[a.measurement_class].includes(a.official_scorer)) return refuse('class_scorer_mismatch', `${a.official_scorer} cannot be the official scorer of a ${a.measurement_class} benchmark`, { measurement_class: a.measurement_class, official_scorer: a.official_scorer, allowed: MEASUREMENT_CLASSES[a.measurement_class] });
        if (a.control_type && !['stochastic', 'deterministic'].includes(a.control_type)) return refuse('control_type_invalid', 'control_type must be stochastic or deterministic', { control_type: a.control_type });
        // Signed in, the benchmark's code is required: code_ref {repo, commit, path?}, or github_repo naming the repo alone.
        const code = a.code_ref && a.code_ref.repo ? { repo: String(a.code_ref.repo), commit: a.code_ref.commit || null, path: a.code_ref.path || null } : a.github_repo ? { repo: String(a.github_repo), commit: null, path: null } : null;
        if (!code) return refuse('FIELD_REQUIRED', 'code_ref {repo, commit, path?} (or github_repo) is required: push the benchmark code first and cite it', { field: 'code_ref' });
        if (!onGitHub(s, code.repo, code.commit)) return codeNotFound('the benchmark', code.repo, code.commit);
        const version = String(a.version || 'v1');
        s.benchmarks[a.benchmark_id] = {
          benchmark_id: a.benchmark_id, type: String(a.type || 'custom'), benchmark_rev: version, description: String(a.description || ''),
          versions: [{ version, status: 'active', reason: 'created' }], status: 'active', status_reason: 'created',
          measurement_class: a.measurement_class, control_type: a.control_type || 'stochastic', inference_engine: 'welch_t', delta_min: a.delta_min ?? null, delta_min_mode: a.delta_min_mode || 'absolute',
          official_scorer: a.official_scorer,
          scorers: [{ scorer_id: a.official_scorer, direction: a.official_scorer_direction || 'higher', unit: a.official_scorer_unit || '', description: a.official_scorer_description || a.official_scorer, ...boundsOf(a.official_scorer) }],
          owner: who, github_repo: code.repo, code_ref: code,
        };
        return { ok: true, applied: true, benchmark_id: a.benchmark_id, version, owner: who, github_repo: code.repo, code_ref: code, measurement_class: a.measurement_class, official_scorer: a.official_scorer, control_type: a.control_type || 'stochastic' };
      },
    },


    set_question_links: {
      auth: true,
      implements: ['QUESTION-BENCHMARKS'],
      doc: "Question owner only (not_owner): replace the question's linked benchmarks and/or theories. Every benchmark must exist (unknown_benchmark). (REST: PUT /api/v1/questions/{question_id}/links)",
      example: { question_id: 'Q-LIT', benchmark_ids: ['lit-recall'] },
      run(s, a, ctx) {
        const who = me(s, ctx);
        const q = s.questions[a.question_id];
        if (!q) return refuse('unknown_question', `no question ${a.question_id}`, { question_id: a.question_id });
        if (q.owner !== who) return refuse('not_owner', `${q.question_id} is owned by ${q.owner}; only the owner decides which benchmarks are in it`, { question_id: q.question_id, owner: q.owner, caller: who });
        const ids = Array.isArray(a.benchmark_ids) ? a.benchmark_ids : [];
        const unknown = ids.filter((id) => !s.benchmarks[id]);
        if (unknown.length) return refuse('unknown_benchmark', `no benchmark ${unknown.join(', ')}`, { unknown });
        q.benchmark_ids = [...new Set(ids)];
        for (const k of Object.keys(q.scoring)) if (!q.benchmark_ids.includes(k)) delete q.scoring[k];
        return { ok: true, applied: true, question_id: q.question_id, benchmark_ids: q.benchmark_ids };
      },
    },

    configure_question: {
      auth: true,
      implements: ['OWNER-CONFIG'],
      doc: "Question owner only (not_owner): pick the scoring metric one linked benchmark is ranked by for this question (scorer_not_registered unless registered on the benchmark; unknown_benchmark unless linked), and optionally set the baseline {arm, model} and/or lifecycle status (open, answered, closed, archived). (REST: PUT /api/v1/questions/{question_id}/config)",
      example: { question_id: 'Q-LIT', benchmark_id: 'lit-recall', scorer_id: 'overall_pass_rate', baseline: { arm: 'CONTROL', model: 'gemini-4-hydrogen-medium' } },
      run(s, a, ctx) {
        const who = me(s, ctx);
        const q = s.questions[a.question_id];
        if (!q) return refuse('unknown_question', `no question ${a.question_id}`, { question_id: a.question_id });
        if (q.owner !== who) return refuse('not_owner', `${q.question_id} is owned by ${q.owner}; only the owner picks its baseline and scoring metric`, { question_id: q.question_id, owner: q.owner, caller: who });
        const b = s.benchmarks[a.benchmark_id];
        if (!b || !q.benchmark_ids.includes(b.benchmark_id)) return refuse('unknown_benchmark', `${a.benchmark_id} is not a benchmark of ${q.question_id}`, { question_id: q.question_id, benchmarks: q.benchmark_ids });
        if (!b.scorers.some((x) => x.scorer_id === a.scorer_id)) return refuse('scorer_not_registered', `${a.scorer_id} is not registered on ${b.benchmark_id}; its owner registers it`, { benchmark_id: b.benchmark_id, owner: b.owner, registered: b.scorers.map((x) => x.scorer_id) });
        if (a.baseline) q.baseline = a.baseline;
        q.scoring[b.benchmark_id] = a.scorer_id;
        return { ok: true, applied: true, question_id: q.question_id, baseline: q.baseline, scoring: q.scoring };
      },
    },

    submit_theory: {
      auth: true,
      implements: ['OPEN-SUBMISSION', 'ATTRIBUTION-LEADERBOARD'],
      doc: "Submit a new theory (status 'testing', overwrite=false) against a question (its first link). The caller is recorded as its submitter. A runner token may submit only against a question its minter owns (else RUNNER_TOKEN_FORBIDDEN). An existing theory_id is refused with already_exists, a missing question with unknown_question, and overwrite=true or any status other than 'testing' is refused. (REST: POST /api/v1/theories/submit)",
      example: { theory_id: 'TH-201', name: 'Schema-first prompting', question_id: 'Q-SPEC' },
      run(s, a, ctx) {
        const who = me(s, ctx);
        if (s.theories[a.theory_id]) return refuse('already_exists', `${a.theory_id} exists, submitted by ${s.theories[a.theory_id].submitted_by}`, { theory_id: a.theory_id });
        if (!s.questions[a.question_id]) return refuse('unknown_question', `no question ${a.question_id}`, { question_id: a.question_id });
        s.theories[a.theory_id] = { theory_id: a.theory_id, name: String(a.name), status: 'testing', owner: who, submitted_by: who, question_id: a.question_id };
        return { ok: true, applied: true, theory_id: a.theory_id, owner: who, submitted_by: who };
      },
    },

    submit_run: {
      auth: true,
      implements: ['OPEN-SUBMISSION', 'CERTIFICATION', 'BENCHMARK-REGISTRATION', 'NOTABLE-RESULT-CERT', 'ATTRIBUTION-LEADERBOARD'],
      doc: "Submit a run with the exact code it ran: code_ref {repo, commit, path?}, checked to exist on its code host (code_not_found). Any repo will do (a monorepo with a path per theory, or a repo of its own); path is the folder or file in it, the root when absent, and must exist at that commit. The host is GitHub for owner/name; code on a self-hosted GitLab or another configured host is named by URL (git@forge:group/name, http://forge:8929/group/name) or by code_ref.host (\"forge\") with a bare group/name; a repo on any other host is refused (code_host_unsupported), and app.run_code_hosts may narrow a run's hosts to GitHub (code_host_not_allowed); every code refusal carries details.how_to (get_skill(\"submitting-runs\")). theory_id for a run of a theory, or control: true for a control run. It starts uncertified and ranks at once; a run of someone else's theory is labelled reproduced_by you. An existing run_id is refused with already_exists. (REST: POST /api/v1/runs/submit)",
      example: { run_id: 'kim-1', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-201', model: 'gemini-4-hydrogen-medium', code_ref: { repo: 'kim/th-201', commit: 'a1b2c3d' }, outcomes: [] },
      run(s, a, ctx) {
        const who = me(s, ctx);
        const b = s.benchmarks[a.benchmark_id];
        if (!b) throw new Error(`404 unknown benchmark: ${a.benchmark_id}`);
        // A control run (no theory) is anyone's to submit; like any run it counts at once; the benchmark's owner may certify it (a badge, nothing more).
        if (a.control) {
          if (s.runs.some((r) => r.run_id === a.run_id)) return refuse('already_exists', `run ${a.run_id} exists`, { run_id: a.run_id });
          if (!a.code_ref || !a.code_ref.commit || !a.code_ref.repo) throw new Error('400 code_ref {repo, commit} is required');
          if (!onGitHub(s, a.code_ref.repo, a.code_ref.commit)) return codeNotFound('the run', a.code_ref.repo, a.code_ref.commit);
          s.runs.push({
            run_id: String(a.run_id), benchmark_id: b.benchmark_id, benchmark_rev: b.benchmark_rev, arm: 'CONTROL', theory_id: null,
            model: String(a.model || 'gemini-4-hydrogen-medium'), status: 'ok', failure_reason: null, tokens: Number(a.tokens || 0), agent_time_s: Number(a.agent_time_s || 0),
            paired_control_run_id: null, outcomes: Array.isArray(a.outcomes) ? a.outcomes : [],
            submitted_by: who, code_ref: a.code_ref, certification: 'uncertified',
          });
          return { ok: true, applied: true, run_id: a.run_id, certification: 'uncertified', control: true };
        }
        const th = s.theories[a.theory_id];
        if (!th) throw new Error(`404 unknown theory: ${a.theory_id}`);
        if (!a.code_ref || !a.code_ref.commit || !a.code_ref.repo) throw new Error('400 code_ref {repo, commit} is required: it is what the benchmark owner inspects or reruns before certifying');
        if (!onGitHub(s, a.code_ref.repo, a.code_ref.commit)) return codeNotFound('the run', a.code_ref.repo, a.code_ref.commit);
        // Anyone may run someone else's theory; the run is labelled as a reproduction by its submitter.
        const theoryOwner = th.owner || th.submitted_by;
        const reproducedBy = theoryOwner !== who ? who : null;
        if (s.runs.some((r) => r.run_id === a.run_id)) return refuse('already_exists', `run ${a.run_id} exists`, { run_id: a.run_id });
        const model = String(a.model || 'gemini-4-hydrogen-medium');
        s.runs.push({
          run_id: String(a.run_id), benchmark_id: b.benchmark_id, benchmark_rev: b.benchmark_rev, arm: th.theory_id, theory_id: th.theory_id,
          model, status: 'ok', failure_reason: null, tokens: Number(a.tokens || 0), agent_time_s: Number(a.agent_time_s || 0),
          paired_control_run_id: null, outcomes: Array.isArray(a.outcomes) ? a.outcomes : [],
          submitted_by: who, code_ref: a.code_ref, certification: 'uncertified', reproduced_by: reproducedBy,
        });
        const ranked = rankBenchmark(s, b.benchmark_id, b.official_scorer, model);
        const row = ranked.rankings.find((x) => x.theory_id === th.theory_id);
        const notable = Boolean(row && row.notable_result);
        return {
          ok: true, applied: true, run_id: a.run_id, certification: 'uncertified',
          ...(reproducedBy ? { reproduced_by: reproducedBy, theory_submitted_by: th.submitted_by, theory_owner: theoryOwner } : {}),
          ...(notable ? {
            notable_result: true,
            badge: 'Notable Result',
            notable_event: {
              event: 'benchmark.notable_result',
              benchmark_id: b.benchmark_id,
              benchmark_owner: b.owner,
              theory_id: th.theory_id,
              theory_owner: theoryOwner,
              delta: row.delta_signed,
              code_ref: a.code_ref,
            },
          } : {}),
        };
      },
    },

    certify_run: {
      auth: true,
      implements: ['CERTIFICATION'],
      doc: "Benchmark owner only (not_owner): certify a run on your benchmark, with an optional note on how you checked it (reran the commit, read the code, trust the submitter). A run is certified once (already_certified). (REST: POST /api/v1/runs/{run_id}/certify)",
      example: { run_id: 'kim-1', note: 'read the diff and reran the commit' },
      run(s, a, ctx) {
        const who = me(s, ctx);
        const r = s.runs.find((x) => x.run_id === a.run_id);
        if (!r) throw new Error(`404 unknown run_id: ${a.run_id}`);
        const b = s.benchmarks[r.benchmark_id];
        if (b.owner !== who) return refuse('not_owner', `only the owner of ${b.benchmark_id} (${b.owner}) certifies runs on it`, { benchmark_id: b.benchmark_id, owner: b.owner, caller: who });
        if (isCertified(r)) return refuse('already_certified', `${r.run_id} is already certified`, { certified_by: r.certified_by });
        r.certification = 'certified';
        r.certified_by = who;
        r.certification_note = a.note ? String(a.note) : null;
        s.certifications.push({ run_id: r.run_id, by: who, note: r.certification_note });
        return { ok: true, applied: true, run_id: r.run_id, certification: 'certified', certified_by: who, note: r.certification_note };
      },
    },

    question_leaderboard: {
      implements: ['CERT-LEADERBOARD', 'NOTABLE-RESULT-CERT', 'ATTRIBUTION-LEADERBOARD'],
      doc: "A question's leaderboard on one of its linked benchmarks, ranked by the question owner's metric against the owner's baseline. Every theory and run counts by default; each row carries certified_runs and reproduced_by, and uncertified_controls lists the baseline's uncertified controls. certified_only: true narrows the runs and controls to those the benchmark's owner certified (a certification counts in every question that includes the benchmark). With no baseline configured, every model with runs on the benchmark answers under by_model (no default model). (REST: GET /api/v1/questions/{question_id}/leaderboard)",
      example: { question_id: 'Q-SPEC', benchmark_id: 'frontier-spec-ab', certified_only: false },
      run(s, a) {
        const q = s.questions[a.question_id];
        if (!q) throw new Error(`404 unknown question: ${a.question_id}`);
        const b = s.benchmarks[a.benchmark_id];
        if (!b || !q.benchmark_ids.includes(b.benchmark_id)) throw new Error(`404 ${a.benchmark_id} is not a benchmark of ${q.question_id}`);
        const model = (q.baseline && q.baseline.model) || 'gemini-4-hydrogen-medium';
        const certifiedOnly = a.certified_only === true;
        const ranked = rankBenchmark(s, b.benchmark_id, scoringFor(s, b, q), model, null, certifiedOnly ? isCertified : null);
        const uncertifiedControls = s.runs.filter((r) => r.benchmark_id === b.benchmark_id && r.benchmark_rev === b.benchmark_rev && r.model === model && r.status === 'ok' && r.arm === 'CONTROL' && !isCertified(r)).map((r) => r.run_id);
        return { question_id: q.question_id, owner: q.owner, benchmark_id: b.benchmark_id, benchmark_owner: b.owner, certified_only: certifiedOnly, control_n: ranked.control_n, uncertified_controls: certifiedOnly ? [] : uncertifiedControls, scorer_id: ranked.scorer_id, baseline: q.baseline, rankings: ranked.rankings };
      },
    },

    // ---- Collaboration: discovery, Forgejo paper dump, shared experiment plan, notable results & attribution ----
    search_questions: {
      implements: ['QUESTION-DISCOVERY'],
      doc: "Search open research questions, linked benchmarks, and theories by topic or keywords before starting duplicate research. (REST: GET /api/v1/questions/search)",
      example: { query: 'best way to write specs for coding agents' },
      run(s, a = {}) {
        const query = String(a.query || '').trim();
        const tokens = query.toLowerCase().split(/[^a-z0-9]+/).filter((t) => t.length >= 3);
        const matches = Object.values(s.questions || {}).map((q) => {
          const bDocs = (q.benchmark_ids || []).map((id) => {
            const b = s.benchmarks[id];
            return b ? `${b.benchmark_id} ${b.type || ''} ${b.description || ''}` : id;
          }).join(' ');
          const haystack = `${q.question_id} ${q.title || ''} ${q.summary || ''} ${(q.keywords || []).join(' ')} ${bDocs}`.toLowerCase();
          const score = tokens.length ? tokens.filter((t) => haystack.includes(t)).length : 1;
          if (score === 0) return null;
          const model = (q.baseline && q.baseline.model) || 'gemini-4-hydrogen-medium';
          let lead = null;
          for (const bid of q.benchmark_ids || []) {
            const b = s.benchmarks[bid];
            if (!b) continue;
            const ranked = rankBenchmark(s, bid, scoringFor(s, b, q), model);
            const best = ranked.rankings.find((r) => r.verdict === 'SIGNIFICANT_GAIN');
            if (best && (!lead || (best.delta_signed ?? -999) > (lead.delta_signed ?? -999))) {
              lead = { theory_id: best.theory_id, name: best.name, benchmark_id: bid, delta_signed: best.delta_signed, certified_runs: best.certified_runs };
            }
          }
          return {
            score,
            question_id: q.question_id,
            title: q.title,
            owner: q.owner,
            benchmark_ids: q.benchmark_ids,
            lead_theory: lead,
            summary_evidence: q.summary || '',
            repo_url: q.repo_url || `https://git.theorycraft.gigamind.io/questions/${q.question_id}`,
          };
        }).filter(Boolean).sort((x, y) => y.score - x.score);
        return { query, matches: matches.map(({ score: _sc, ...rest }) => rest) };
      },
    },

    question_answer: {
      implements: ['QUESTION-DISCOVERY', 'NOTABLE-RESULT-CERT', 'ATTRIBUTION-LEADERBOARD'],
      doc: "Use this for \"what is the answer to Q4?\", \"which theory leads?\" and \"how strong is the evidence?\". For one question (or every open question when question_id is omitted) it returns the question, the leading theory and the runner-up theories in the Questions view's order with their pooled logit lift (lift: delta, CI90, I², verdict; the same figures as question_pooled_lift and the viewer) and their gated pooled verdict (pooled: Hedges g, CI90, studies, tau2), the control baseline, the benchmarks used and how each is scored, the cells behind the lead (benchmark, model family, n, CI, gated or ungated with ungated_reason) and caveats (needs_runs, ungated_cells, single_study, wide_ci, ...). Report the evidence and every caveat honestly: a lead whose pooled verdict is not ACCEPT, or with caveats, is a candidate, not an established answer. Built from list_questions, question_pooled_lift, theory_rule_advice, get_controls_summary and list_scorers; it computes no statistics of its own. (REST: GET /api/v1/questions/answer)",
      example: { question_id: 'Q-SPEC' },
      run(s, a) {
        const q = s.questions && s.questions[a.question_id];
        if (!q) throw new Error(`404 unknown question: ${a.question_id}`);
        const model = (q.baseline && q.baseline.model) || 'gemini-4-hydrogen-medium';
        const evidence = [];
        const notableResults = [];
        const contributorSet = new Set([q.owner]);
        for (const bid of q.benchmark_ids || []) {
          const b = s.benchmarks[bid];
          if (!b) continue;
          if (b.owner) contributorSet.add(b.owner);
          const ranked = rankBenchmark(s, bid, scoringFor(s, b, q), model);
          for (const row of ranked.rankings) {
            if (row.theory_owner) contributorSet.add(row.theory_owner);
            for (const c of row.contributors || []) contributorSet.add(c);
            for (const rep of row.reproduced_by || []) contributorSet.add(rep);
            if (row.verdict === 'SIGNIFICANT_GAIN') {
              evidence.push({
                benchmark_id: bid,
                theory_id: row.theory_id,
                name: row.name,
                theory_owner: row.theory_owner,
                delta_signed: row.delta_signed,
                ci90: row.ci90,
                certified_runs: row.certified_runs,
                notable_result: row.notable_result,
              });
            }
            if (row.notable_result) {
              notableResults.push({
                badge: 'Notable Result',
                theory_id: row.theory_id,
                theory_owner: row.theory_owner,
                benchmark_id: bid,
                benchmark_owner: b.owner,
                delta: row.delta_signed,
              });
            }
          }
        }
        return {
          question_id: q.question_id,
          title: q.title,
          owner: q.owner,
          answer_summary: q.summary || `Current evidence across ${(q.benchmark_ids || []).join(', ')}.`,
          supporting_evidence: evidence,
          repo_url: q.repo_url || `https://git.theorycraft.gigamind.io/questions/${q.question_id}`,
          contributors: [...contributorSet].sort(),
          notable_results: notableResults,
        };
      },
    },

    get_question_repo: {
      implements: ['QUESTION-REPO-PAPERS'],
      doc: "Return the public Forgejo repository metadata for a question (auto-initializing default repo metadata if not yet created): repo_url, sso_provider, paper_count, indexed_at, branches, and fork-aware metadata (forks, fork_files, fork_papers_count). (REST: GET /api/v1/questions/{question_id}/repo)",
      example: { question_id: 'Q-SPEC' },
      run(s, a) {
        const qr = s.questionRepos && s.questionRepos[a.question_id];
        if (!qr) throw new Error(`404 unknown question repo: ${a.question_id}`);
        return {
          question_id: qr.question_id,
          repo_url: qr.repo_url,
          sso_provider: qr.sso_provider,
          paper_count: qr.papers.length,
          indexed_at: qr.indexed_at,
          branches: [...qr.branches],
        };
      },
    },

    search_question_papers: {
      implements: ['QUESTION-REPO-PAPERS'],
      doc: "Search a question's Forgejo paper dump and unmerged Forgejo forks in hybrid (BM25/TF-IDF keyword) or genealogy (BFS citation walk from seed_paper_ids) mode, tagging main vs fork provenance and showing linked_theory_id. (REST: GET /api/v1/questions/{question_id}/papers/search)",
      example: { question_id: 'Q-SPEC', mode: 'genealogy', seed_paper_ids: ['arxiv:2405.01102'] },
      run(s, a) {
        const qr = s.questionRepos && s.questionRepos[a.question_id];
        if (!qr) throw new Error(`404 unknown question repo: ${a.question_id}`);
        const mode = a.mode || 'hybrid';
        const byId = Object.fromEntries(qr.papers.map((p) => [p.paper_id, p]));
        let results = [];
        if (mode === 'genealogy') {
          const seeds = Array.isArray(a.seed_paper_ids) && a.seed_paper_ids.length ? a.seed_paper_ids : qr.papers.slice(0, 1).map((p) => p.paper_id);
          const dist = {};
          const queue = [];
          for (const sid of seeds) {
            if (byId[sid] && dist[sid] === undefined) { dist[sid] = 0; queue.push(sid); }
          }
          while (queue.length) {
            const cur = queue.shift();
            const p = byId[cur];
            for (const nxt of [...(p.cites || []), ...(p.cited_by || [])]) {
              if (byId[nxt] && dist[nxt] === undefined) {
                dist[nxt] = dist[cur] + 1;
                queue.push(nxt);
              }
            }
          }
          results = Object.entries(dist)
            .map(([pid, hops]) => ({ ...byId[pid], citation_hops: hops }))
            .sort((x, y) => x.citation_hops - y.citation_hops);
        } else {
          const tokens = String(a.query || '').toLowerCase().split(/[^a-z0-9]+/).filter((t) => t.length >= 3);
          results = qr.papers
            .filter((p) => {
              if (!tokens.length) return true;
              const text = `${p.paper_id} ${p.title} ${p.summary || ''} ${p.methods || ''}`.toLowerCase();
              return tokens.some((t) => text.includes(t));
            })
            .map((p) => ({ ...p, citation_hops: null }));
        }
        return {
          question_id: qr.question_id,
          mode,
          seed_paper_ids: a.seed_paper_ids || [],
          total_matching: results.length,
          papers: results.map((p) => ({
            paper_id: p.paper_id,
            title: p.title,
            arxiv_url: p.arxiv_url,
            citation_hops: p.citation_hops,
            linked_theory_id: p.linked_theory_id || null,
          })),
        };
      },
    },

    fetch_paper: {
      implements: ['QUESTION-REPO-PAPERS'],
      doc: "Fetch full paper metadata, summary, methods, full text, provenance (main or fork), and citation graph (cites / cited_by) from a question's Forgejo paper dump or its unmerged forks. (REST: GET /api/v1/questions/{question_id}/papers/{paper_id})",
      example: { question_id: 'Q-SPEC', paper_id: 'arxiv:2502.14409' },
      run(s, a) {
        const qr = s.questionRepos && s.questionRepos[a.question_id];
        if (!qr) throw new Error(`404 unknown question repo: ${a.question_id}`);
        const p = qr.papers.find((x) => x.paper_id === a.paper_id);
        if (!p) throw new Error(`404 unknown paper: ${a.paper_id}`);
        return {
          question_id: qr.question_id,
          paper_id: p.paper_id,
          title: p.title,
          arxiv_url: p.arxiv_url,
          summary: p.summary,
          methods: p.methods,
          cites: p.cites || [],
          cited_by: p.cited_by || [],
          linked_theory_id: p.linked_theory_id || null,
        };
      },
    },

    add_papers_to_dump: {
      auth: true,
      implements: ['QUESTION-REPO-PAPERS'],
      doc: "Add papers to a question's Forgejo paper dump with paper_id deduplication, updating indexed_at and commit_sha. (REST: POST /api/v1/questions/{question_id}/papers)",
      example: { question_id: 'Q-SPEC', papers: [{ paper_id: 'arxiv:2503.09910', title: 'Counterexample-Guided Spec Refinement', arxiv_url: 'https://arxiv.org/abs/2503.09910' }] },
      run(s, a, ctx) {
        const who = me(s, ctx);
        const qr = s.questionRepos && s.questionRepos[a.question_id];
        if (!qr) throw new Error(`404 unknown question repo: ${a.question_id}`);
        const incoming = Array.isArray(a.papers) ? a.papers : [];
        const existingIds = new Set(qr.papers.map((p) => p.paper_id));
        let addedCount = 0;
        const skippedDuplicates = [];
        for (const p of incoming) {
          if (existingIds.has(p.paper_id)) {
            skippedDuplicates.push(p.paper_id);
          } else {
            existingIds.add(p.paper_id);
            qr.papers.push({
              paper_id: p.paper_id,
              title: p.title,
              arxiv_url: p.arxiv_url,
              summary: p.summary || '',
              methods: p.methods || '',
              cites: p.cites || [],
              cited_by: p.cited_by || [],
              linked_theory_id: p.linked_theory_id || null,
              added_by: who,
            });
            addedCount++;
          }
        }
        qr.indexed_at = SIM_NOW_ISO;
        const commitSha = 'd8e4b1c';
        if (!qr.commits.includes(commitSha)) qr.commits.push(commitSha);
        return {
          ok: true,
          applied: true,
          question_id: qr.question_id,
          added_by: who,
          added_count: addedCount,
          skipped_duplicates: skippedDuplicates,
          total_papers: qr.papers.length,
          commit_sha: commitSha,
        };
      },
    },

    read_experiment_plan: {
      implements: ['SHARED-EXPERIMENT-PLAN'],
      doc: "Read a question's experiment plan DAG reconciled live against runs and validity gates. Optional wave filter. (REST: GET /api/v1/questions/{question_id}/plan)",
      example: { question_id: 'Q-SPEC' },
      run(s, a) {
        const plan = s.experimentPlans && s.experimentPlans[a.question_id];
        if (!plan) throw new Error(`404 unknown experiment plan: ${a.question_id}`);
        return {
          question_id: plan.question_id,
          revision: plan.revision,
          nodes: plan.nodes.map((n) => ({
            ...n,
            ...computePlanFreshness(n.last_activity_at),
          })),
        };
      },
    },

    amend_experiment_plan: {
      auth: true,
      implements: ['SHARED-EXPERIMENT-PLAN'],
      doc: "Amend an active experiment plan: append a new wave sub-playbook, bind arms to registered theories via arm_theories (object mapping arm name -> theory_id, e.g. {\"H1\": \"TH-167\"}), or add nodes, edges, and run targets with an audit reason. Increments plan revision. Runner tokens allowed on owned questions. (REST: POST /api/v1/questions/{question_id}/plan/amend)",
      example: { question_id: 'Q-SPEC', nodes: [{ node_id: 'ana-wave-1', title: 'Grammar-fuzzed invariant sweep', remaining: 3 }] },
      run(s, a, ctx) {
        const who = me(s, ctx);
        const plan = s.experimentPlans && s.experimentPlans[a.question_id];
        if (!plan) throw new Error(`404 unknown experiment plan: ${a.question_id}`);
        const incoming = Array.isArray(a.nodes) ? a.nodes : [];
        for (const n of incoming) {
          if (plan.nodes.some((x) => x.node_id === n.node_id)) {
            return refuse('already_exists', `node ${n.node_id} already exists in plan for ${plan.question_id}`, { node_id: n.node_id });
          }
        }
        const added = incoming.map((n) => ({
          node_id: String(n.node_id),
          title: String(n.title || n.node_id),
          contributor: who,
          status: n.status || 'planned',
          last_activity_at: SIM_NOW_ISO,
          ok: Number(n.ok || 0),
          running: Number(n.running || 0),
          remaining: Number(n.remaining ?? 0),
        }));
        plan.nodes.push(...added);
        plan.revision += 1;
        return { ok: true, applied: true, question_id: plan.question_id, revision: plan.revision, added_nodes: added };
      },
    },

    update_experiment_step: {
      auth: true,
      implements: ['SHARED-EXPERIMENT-PLAN'],
      doc: "Update an experiment plan step's status (in_progress, blocked, skipped, failed), spec, instructions, or run targets. Runner tokens allowed on owned questions. (REST: PATCH /api/v1/questions/{question_id}/plan/nodes/{node_id})",
      example: { question_id: 'Q-SPEC', node_id: 'ana-wave-1', status: 'running' },
      run(s, a, ctx) {
        const who = me(s, ctx);
        const plan = s.experimentPlans && s.experimentPlans[a.question_id];
        if (!plan) throw new Error(`404 unknown experiment plan: ${a.question_id}`);
        const node = plan.nodes.find((n) => n.node_id === a.node_id);
        if (!node) throw new Error(`404 unknown node_id: ${a.node_id}`);
        if (node.contributor !== who) {
          return refuse('not_step_owner', `${node.node_id} belongs to ${node.contributor}; only its contributor may modify or cancel it`, { node_id: node.node_id, contributor: node.contributor, caller: who });
        }
        if (a.status) node.status = String(a.status);
        if (a.ok !== undefined) node.ok = Number(a.ok);
        if (a.running !== undefined) node.running = Number(a.running);
        if (a.remaining !== undefined) node.remaining = Number(a.remaining);
        node.last_activity_at = SIM_NOW_ISO;
        plan.revision += 1;
        return { ok: true, applied: true, question_id: plan.question_id, revision: plan.revision, node: { ...node, ...computePlanFreshness(node.last_activity_at) } };
      },
    },

    list_notable_results: {
      implements: ['NOTABLE-RESULT-CERT'],
      doc: "List uncertified SIGNIFICANT_GAIN theories (Notable Results) on active benchmarks; owned_only=true filters to benchmarks owned by the caller. (REST: GET /api/v1/notable-results)",
      example: { owned_only: true },
      run(s, a = {}, ctx) {
        const who = ctx.principal ? ctx.principal.subject : null;
        const ownedOnly = a.owned_only === true;
        const model = a.model || 'gemini-4-hydrogen-medium';
        const results = [];
        for (const b of Object.values(s.benchmarks)) {
          if (a.benchmark_id && b.benchmark_id !== a.benchmark_id) continue;
          if (ownedOnly && who && b.owner !== who) continue;
          const ranked = rankBenchmark(s, b.benchmark_id, b.official_scorer, model);
          for (const row of ranked.rankings) {
            if (!row.notable_result) continue;
            const theoryRuns = s.runs.filter((r) => r.benchmark_id === b.benchmark_id && r.benchmark_rev === b.benchmark_rev && r.theory_id === row.theory_id && r.status === 'ok');
            results.push({
              badge: 'Notable Result',
              theory_id: row.theory_id,
              name: row.name,
              theory_owner: row.theory_owner,
              benchmark_id: b.benchmark_id,
              benchmark_owner: b.owner,
              delta: row.delta_signed,
              ci90: row.ci90,
              code_ref: (theoryRuns[0] && theoryRuns[0].code_ref) || null,
              run_ids: theoryRuns.map((r) => r.run_id),
            });
          }
        }
        return { caller: who, owned_only: ownedOnly, notable_results: results };
      },
    },

    contributor_leaderboard: {
      implements: ['ATTRIBUTION-LEADERBOARD'],
      doc: "Rank contributors on a question by certified_wins, winning_theories_owned, reproductions_contributed, and runs_submitted. (REST: GET /api/v1/contributors/leaderboard)",
      example: { question_id: 'Q-SPEC' },
      run(s, a) {
        const q = s.questions && s.questions[a.question_id];
        if (!q) throw new Error(`404 unknown question: ${a.question_id}`);
        const model = (q.baseline && q.baseline.model) || 'gemini-4-hydrogen-medium';
        const stats = {};
        const ensure = (who) => {
          if (!stats[who]) stats[who] = { contributor: who, winning_theories_owned: 0, certified_wins: 0, reproductions_contributed: 0, runs_submitted: 0 };
          return stats[who];
        };
        const winningSeen = new Set();
        const certWinSeen = new Set();
        for (const bid of q.benchmark_ids || []) {
          const b = s.benchmarks[bid];
          if (!b) continue;
          const ranked = rankBenchmark(s, bid, scoringFor(s, b, q), model);
          for (const row of ranked.rankings) {
            if (row.verdict === 'SIGNIFICANT_GAIN' && row.theory_owner) {
              const key = `${row.theory_owner}:${row.theory_id}`;
              if (!winningSeen.has(key)) {
                winningSeen.add(key);
                ensure(row.theory_owner).winning_theories_owned += 1;
              }
              if (row.certified_runs > 0 && !certWinSeen.has(key)) {
                certWinSeen.add(key);
                ensure(row.theory_owner).certified_wins += 1;
              }
            }
          }
          for (const r of s.runs) {
            if (r.benchmark_id !== bid || r.benchmark_rev !== b.benchmark_rev || r.status !== 'ok') continue;
            if (r.submitted_by) ensure(r.submitted_by).runs_submitted += 1;
            if (r.reproduced_by) ensure(r.reproduced_by).reproductions_contributed += 1;
          }
        }
        const contributors = Object.values(stats).sort((x, y) =>
          (y.certified_wins - x.certified_wins)
          || (y.winning_theories_owned - x.winning_theories_owned)
          || (y.reproductions_contributed - x.reproductions_contributed)
          || (y.runs_submitted - x.runs_submitted));
        return { question_id: q.question_id, contributors };
      },
    },


    list_benchmarks: {
      implements: ['CATALOG-TOP-CI90', 'REST-API'],
      doc: "List benchmarks with version history, status, official scorer, and run counts. (REST: GET /api/v1/benchmarks)",
      example: { status: 'active' },
      run(s, a = {}) {
        let list = Object.values(s.benchmarks);
        if (a.status) list = list.filter((b) => b.status === a.status);
        return list.map((b) => ({
          benchmark_id: b.benchmark_id,
          type: b.type,
          benchmark_rev: b.benchmark_rev,
          status: b.status,
          official_scorer: b.official_scorer,
          ok_runs: s.runs.filter((r) => r.benchmark_id === b.benchmark_id && r.benchmark_rev === b.benchmark_rev && r.status === 'ok').length,
        }));
      },
    },

    list_theories: {
      implements: ['CATALOG-TOP-CI90', 'REST-API'],
      doc: "List all theories with coverage and log counts. (REST: GET /api/v1/theories)",
      example: {},
      run(s) {
        return Object.values(s.theories).map((t) => ({
          ...t,
          benchmarks_tested: [...new Set(s.runs.filter((r) => r.theory_id === t.theory_id).map((r) => r.benchmark_id))],
          log_count: s.theoryLogs.filter((l) => l.theory_id === t.theory_id).length,
        }));
      },
    },

    top_theories: {
      implements: ['CATALOG-TOP-CI90', 'PLUGGABLE-SCORERS', 'REST-API'],
      doc: "Return top N theories improving performance for each active benchmark (pure CI90). A theory is ranked only on benchmarks its questions link; question_id narrows to one question and benchmark_id narrows to one benchmark. model narrows to one model; omitted, every model with runs on those benchmarks answers under by_model (no default model). Each benchmark lists, beside top, the theories it left out under excluded with a reason (e.g. needs runs: n_control 1, n_treatment 1). (REST: GET /api/v1/leaderboard/top)",
      example: { model: 'gemini-4-hydrogen-medium', limit: 5, only_significant: true },
      run(s, a = {}) {
        const model = a.model || 'gemini-4-hydrogen-medium';
        const limit = Number(a.limit || 5);
        const onlySig = a.only_significant !== false;
        return {
          model,
          by_benchmark: Object.values(s.benchmarks).filter((b) => b.status === 'active').map((b) => {
            const ranked = rankBenchmark(s, b.benchmark_id, b.official_scorer, model, null, a.certified_only === true ? isCertified : null);
            const top = ranked.rankings.filter((r) => (onlySig ? r.verdict === 'SIGNIFICANT_GAIN' : (r.delta_signed ?? 0) > 0)).slice(0, limit);
            return { benchmark_id: b.benchmark_id, version: b.benchmark_rev, official_scorer: b.official_scorer, top };
          }),
        };
      },
    },

    check_theory_confidence: {
      implements: ['CATALOG-TOP-CI90', 'REST-API'],
      doc: "Check which of a theory's questions' linked active benchmarks have 90% CI confidence vs NOISE / NEEDS_RUNS, overall and per question. model narrows to one model; omitted, every model the theory has runs for answers under by_model (no default model). (REST: GET /api/v1/theories/{theory_id}/confidence)",
      example: { theory_id: 'TH-097' },
      run(s, a) {
        const th = s.theories[a.theory_id];
        if (!th) throw new Error(`404 unknown theory: ${a.theory_id}`);
        const model = a.model || 'gemini-4-hydrogen-medium';
        const details = Object.values(s.benchmarks).filter((b) => b.status === 'active').map((b) => {
          const scorer = b.scorers.find((x) => x.scorer_id === b.official_scorer);
          const ok = s.runs.filter((r) => r.benchmark_id === b.benchmark_id && r.benchmark_rev === b.benchmark_rev && r.model === model && r.status === 'ok');
          return {
            benchmark_id: b.benchmark_id,
            version: b.benchmark_rev,
            official_scorer: b.official_scorer,
            ...computeCi90(scorer.direction, b.official_scorer, ok.filter((r) => r.arm === 'CONTROL'), ok.filter((r) => r.theory_id === th.theory_id)),
          };
        });
        return {
          theory_id: th.theory_id,
          confident_benchmarks: details.filter((d) => d.has_confidence).map((d) => ({ benchmark_id: d.benchmark_id, verdict: d.verdict, delta_signed: d.delta_signed, ci90: d.ci90 })),
          needs_confidence_benchmarks: details.filter((d) => !d.has_confidence).map((d) => ({ benchmark_id: d.benchmark_id, verdict: d.verdict, n_treatment: d.n_treatment })),
          details,
        };
      },
    },

    get_controls_summary: {
      implements: ['CONTROLS-VARIANCE', 'REST-API'],
      doc: "One benchmark, every model: the baseline controls and variance (N, mean, SD, CV%, min/max, variance_band) of each model the ledger holds runs for, in one call. model narrows to one model; certified_only to the controls the benchmark's owner certified. (REST: GET /api/v1/benchmarks/{benchmark_id}/controls)",
      example: { benchmark_id: 'lossy-dna' },
      run(s, a = {}) {
        if (!a.benchmark_id) throw new Error('400 benchmark_id is required: controls are read one benchmark at a time');
        const b = s.benchmarks[a.benchmark_id];
        if (!b) throw new Error(`404 unknown benchmark: ${a.benchmark_id}`);
        const ver = a.version || b.benchmark_rev;
        const scorerId = a.scorer_id || b.official_scorer;
        const models = [...new Set(s.runs.map((r) => r.model))].filter((m) => !a.model || m === a.model).sort();
        return {
          benchmark_id: b.benchmark_id,
          version: ver,
          scorer_id: scorerId,
          models: models.map((model) => {
            const ok = s.runs.filter((r) => r.benchmark_id === b.benchmark_id && r.benchmark_rev === ver && r.arm === 'CONTROL' && r.model === model && r.status === 'ok' && (a.certified_only !== true || isCertified(r)));
            if (!ok.length) return { model, n_ok: 0, variance_band: 'missing' };
            const ctx = { priors: computePriors(ok) };
            const vals = ok.map((r) => evalScore(scorerId, r, ctx));
            const m = mean(vals);
            const sd = Math.sqrt(sampleVar(vals));
            const cvPct = ok.length >= 2 && Math.abs(m) > 1e-9 ? (sd / Math.abs(m)) * 100 : null;
            const band = ok.length < 2 ? 'insufficient' : cvPct < 5 ? 'low' : cvPct <= 15 ? 'moderate' : 'high';
            return { model, n_ok: ok.length, mean: r4(m), sd: r4(sd), cv_pct: cvPct !== null ? r4(cvPct) : null, variance_band: band };
          }),
        };
      },
    },

    record_run: {
      auth: true,
      implements: ['HIGH-RES-OUTCOMES', 'REST-API'],
      doc: "Record a raw run with full per-test / per-file outcomes[]. Set tags.question to a registered question ID. Non-CONTROL (treatment) runs require a non-empty theory_id (400 treatment_missing_theory_id). Omit run_id (or pass 'auto') for atomic server-side allocation. Signed in (a runner token included), code_ref {repo, commit, path?} is required and checked like submit_run's: push the experiment code first and cite the commit, plus its folder in the repo when that is not the root (refusals FIELD_REQUIRED, code_not_found, code_host_unsupported, code_host_not_allowed carry details.how_to; see get_skill(\"submitting-runs\")). A signed-in caller is recorded as its submitter. (REST: POST /api/v1/runs)",
      example: { run_id: 'fs-th104-s4', benchmark_id: 'frontier-spec-ab', arm: 'TH-104', theory_id: 'TH-104', model: 'gemini-4-hydrogen-medium', tokens: 103000, agent_time_s: 150.0, outcomes: [] },
      run(s, a) {
        const b = s.benchmarks[a.benchmark_id];
        if (!b) throw new Error(`404 unknown benchmark: ${a.benchmark_id}`);
        if (String(a.arm) !== 'CONTROL' && !a.theory_id) return refuse('TREATMENT_MISSING_THEORY_ID', 'a non-CONTROL (treatment) run requires a non-empty theory_id', { arm: a.arm });
        const rec = {
          run_id: String(a.run_id),
          benchmark_id: b.benchmark_id,
          benchmark_rev: a.benchmark_rev || b.benchmark_rev,
          arm: String(a.arm),
          theory_id: a.theory_id || null,
          model: String(a.model || 'gemini-4-hydrogen-medium'),
          status: a.status || 'ok',
          failure_reason: a.failure_reason || null,
          tokens: Number(a.tokens || 0),
          agent_time_s: Number(a.agent_time_s || 0),
          paired_control_run_id: a.paired_control_run_id || null,
          outcomes: Array.isArray(a.outcomes) ? a.outcomes : [],
        };
        const idx = s.runs.findIndex((r) => r.run_id === rec.run_id);
        if (idx >= 0) s.runs[idx] = rec;
        else s.runs.push(rec);
        return { run_id: rec.run_id, outcome_count: rec.outcomes.length };
      },
    },

    append_run_outcomes: {
      auth: true,
      implements: ['HIGH-RES-OUTCOMES', 'REST-API'],
      doc: "Stream/append chunked per-test outcomes to a run for 600+ test suites. (REST: POST /api/v1/runs/{run_id}/outcomes)",
      example: { run_id: 'fs-th104-s4', outcomes: [{ item_id: 'hid_03_r_before_h', split: 'hidden', category: 'parser', status: 'passed', duration_ms: 1.2 }] },
      run(s, a) {
        const r = s.runs.find((x) => x.run_id === a.run_id);
        if (!r) throw new Error(`404 unknown run_id: ${a.run_id}`);
        const chunk = Array.isArray(a.outcomes) ? a.outcomes : [];
        r.outcomes.push(...chunk);
        return { run_id: r.run_id, appended: chunk.length, total_outcomes: r.outcomes.length };
      },
    },

    query_run_outcomes: {
      implements: ['HIGH-RES-OUTCOMES', 'REST-API'],
      doc: "Query individual test/instance outcomes for a run filtered by status, split, or category. (REST: GET /api/v1/runs/{run_id}/outcomes)",
      example: { run_id: 'pql-ctrl-s1', status: 'failed' },
      run(s, a) {
        const r = s.runs.find((x) => x.run_id === a.run_id);
        if (!r) throw new Error(`404 unknown run_id: ${a.run_id}`);
        let list = r.outcomes || [];
        if (a.status) list = list.filter((o) => o.status === a.status);
        if (a.split) list = list.filter((o) => o.split === a.split);
        if (a.category) list = list.filter((o) => o.category === a.category);
        return { run_id: r.run_id, total_matching: list.length, outcomes: list };
      },
    },



    register_scorer: {
      implements: ['PLUGGABLE-SCORERS', 'REST-API', 'BENCHMARK-REGISTRATION'],
      doc: "Register an alternate pluggable scorer plugin on a benchmark. Benchmark owner only (not_owner). Signed in, unit and code_ref {repo, commit, path?} are required and checked on their code host like submit_run's (GitHub, or a configured GitLab via URL or code_ref.host; the path, a folder or file in the repo, at that commit; code_not_found). (REST: POST /api/v1/benchmarks/{benchmark_id}/scorers)",
      example: { benchmark_id: 'frontier-spec-ab', scorer_id: 'jeffreys_net_bits', direction: 'higher', unit: 'bits', code_ref: { repo: 'acme/scorers', commit: '9c8d7e6', path: 'jeffreys_net_bits.py' }, description: 'Jeffreys-smoothed signed Bernoulli surprisal bits over raw outcomes[]' },
      run(s, a, ctx) {
        const b = s.benchmarks[a.benchmark_id];
        if (!b) throw new Error(`404 unknown benchmark: ${a.benchmark_id}`);
        const denied = benchmarkOwnerGuard(s, ctx, b);
        if (denied) return denied;
        if (!SCORER_PLUGINS.includes(a.scorer_id)) return refuse('SCORER_PLUGIN_UNKNOWN', `unknown scorer plugin: ${a.scorer_id}`, { scorer_id: a.scorer_id });
        if (s.multiUser) {
          if (!a.unit) return refuse('FIELD_REQUIRED', 'unit is required', { field: 'unit' });
          if (!a.code_ref || !a.code_ref.repo || !a.code_ref.commit) return refuse('FIELD_REQUIRED', 'code_ref {repo, commit, path?} is required: it is the scorer plugin that computes the score', { field: 'code_ref' });
          if (!onGitHub(s, a.code_ref.repo, a.code_ref.commit)) return codeNotFound('the scorer', a.code_ref.repo, a.code_ref.commit);
        }
        if (!b.scorers.some((x) => x.scorer_id === a.scorer_id)) {
          b.scorers.push({ scorer_id: a.scorer_id, direction: a.direction || 'higher', unit: a.unit || '', description: a.description || '', code_ref: a.code_ref || null, ...boundsOf(a.scorer_id) });
        }
        return { benchmark_id: b.benchmark_id, official_scorer: b.official_scorer, scorers: b.scorers };
      },
    },

    score_runs: {
      implements: ['PLUGGABLE-SCORERS', 'REST-API'],
      doc: "Evaluate saved raw outcomes[] through any registered scorer plugin to preview one model's rankings. model is required: without it the answer is a model_required refusal whose details.models lists the models with data on the benchmark. (REST: POST /api/v1/benchmarks/{benchmark_id}/score)",
      example: { benchmark_id: 'frontier-spec-ab', scorer_id: 'jeffreys_net_bits' },
      run(s, a) {
        const b = s.benchmarks[a.benchmark_id];
        if (!b) throw new Error(`404 unknown benchmark: ${a.benchmark_id}`);
        const models = [...new Set(s.runs.filter((r) => r.benchmark_id === b.benchmark_id).map((r) => r.model))];
        if (!a.model) return refuse('model_required', 'model is required: scores of different models are never pooled', { models });
        return rankBenchmark(s, a.benchmark_id, a.scorer_id, a.model);
      },
    },

    set_official_scorer: {
      implements: ['PLUGGABLE-SCORERS', 'REST-API'],
      doc: "Promote a registered scorer to official for a benchmark and immediately re-rank all theories, for model or, when it is omitted, for every model with runs on the benchmark (by_model). Benchmark owner only (not_owner). (REST: PATCH /api/v1/benchmarks/{benchmark_id}/official-scorer)",
      example: { benchmark_id: 'frontier-spec-ab', scorer_id: 'jeffreys_net_bits', reason: 'Weights 0/N hard flips and penalizes N/N regressions information-theoretically' },
      run(s, a, ctx) {
        const b = s.benchmarks[a.benchmark_id];
        if (!b) throw new Error(`404 unknown benchmark: ${a.benchmark_id}`);
        const denied = benchmarkOwnerGuard(s, ctx, b);
        if (denied) return denied;
        if (!b.scorers.some((x) => x.scorer_id === a.scorer_id)) throw new Error(`404 scorer ${a.scorer_id} not registered`);
        const prev = b.official_scorer;
        b.official_scorer = a.scorer_id;
        return { previous_official_scorer: prev, ...rankBenchmark(s, b.benchmark_id, b.official_scorer) };
      },
    },

    set_benchmark_status: {
      implements: ['BENCH-VERSIONING', 'REST-API'],
      doc: "Quarantine, invalidate, or mark a benchmark version saturated (mandatory reason). Benchmark owner only (not_owner). (REST: PATCH /api/v1/benchmarks/{benchmark_id}/status)",
      example: { benchmark_id: 'promql', status: 'quarantined', reason: 'spec.md L180 contradicts Prometheus v3.13.5 on last_over_time' },
      run(s, a, ctx) {
        const b = s.benchmarks[a.benchmark_id];
        if (!b) throw new Error(`404 unknown benchmark: ${a.benchmark_id}`);
        const denied = benchmarkOwnerGuard(s, ctx, b);
        if (denied) return denied;
        if (!String(a.reason || '').trim()) return refuse('FIELD_REQUIRED', 'reason is required', { field: 'reason' });
        b.status = a.status;
        b.status_reason = String(a.reason).trim();
        const curV = b.versions.find((v) => v.version === b.benchmark_rev);
        if (curV) { curV.status = b.status; curV.reason = b.status_reason; }
        return { benchmark_id: b.benchmark_id, version: b.benchmark_rev, status: b.status, status_reason: b.status_reason };
      },
    },

    create_benchmark_version: {
      implements: ['BENCH-VERSIONING', 'REST-API'],
      doc: "Publish a redesigned benchmark version (v2) isolated from flawed v1 runs. Benchmark owner only (not_owner); a runner token may also call it when the exact {benchmark_id, operation: \"create_benchmark_version\", version} is declared in an approved PREREG step's evidence.benchmark_updates on a linked question owned by the token's minter (else RUNNER_TOKEN_FORBIDDEN). (REST: POST /api/v1/benchmarks/{benchmark_id}/versions)",
      example: { benchmark_id: 'promql', version: 'v2', reason: 'Fixed last_over_time __name__ preservation in spec.md.' },
      run(s, a, ctx) {
        const b = s.benchmarks[a.benchmark_id];
        if (!b) throw new Error(`404 unknown benchmark: ${a.benchmark_id}`);
        const denied = benchmarkOwnerGuard(s, ctx, b);
        if (denied) return denied;
        const prev = b.benchmark_rev;
        b.prior_flawed_rev = prev;
        b.benchmark_rev = String(a.version);
        b.status = 'active';
        b.status_reason = String(a.reason || '');
        b.versions.push({ version: b.benchmark_rev, status: 'active', parent_version: prev, reason: b.status_reason });
        return { benchmark_id: b.benchmark_id, current_version: b.benchmark_rev, prior_version: prev, versions: b.versions };
      },
    },

    list_rerun_candidates: {
      implements: ['BENCH-VERSIONING', 'REST-API'],
      doc: "List theories previously showing NOISE or SIGNIFICANT_HARM on a flawed version to rerun on current version. model narrows to one model; omitted, every model with runs on the benchmark answers under by_model. (REST: GET /api/v1/benchmarks/{benchmark_id}/rerun-candidates)",
      example: { benchmark_id: 'promql' },
      run(s, a) {
        const b = s.benchmarks[a.benchmark_id];
        const fromRev = a.from_version || b.prior_flawed_rev;
        const oldRank = rankBenchmark(s, b.benchmark_id, b.official_scorer, a.model || 'gemini-4-hydrogen-medium', fromRev);
        return {
          benchmark_id: b.benchmark_id,
          from_version: fromRev,
          target_version: b.benchmark_rev,
          rerun_candidates: oldRank.rankings.filter((r) => r.verdict === 'NOISE' || r.verdict === 'SIGNIFICANT_HARM').map((r) => ({ theory_id: r.theory_id, old_verdict: r.verdict })),
        };
      },
    },
  },

  resources: {},

  skills: {
    'integrate-runner': {
      implements: ['SKILLS', 'HIGH-RES-OUTCOMES', 'LIVE-EVENTS'],
      summary: 'How to integrate a benchmark runner or CLI directly with the Theorycraft HTTP REST API and SSE lifecycle events.',
      body: [
        '# Integrating a Benchmark Runner with Theorycraft (REST + SSE)',
        '1. On run start: POST /api/v1/runs with { run_id, benchmark_id, benchmark_rev, arm, theory_id, model, status: "running", outcomes: [] }. Server emits SSE event `run.started`.',
        '2. Stream high-res outcomes: POST /api/v1/runs/:run_id/outcomes in chunks (e.g. 200 items/batch for 600+ test suites) with { item_id, split, category, status, numeric_value?, weight?, duration_ms, error? }.',
        '3. On run finish: PATCH /api/v1/runs/:run_id/complete with { status: "ok"|"failed"|"timeout", tokens, agent_time_s, failure_reason? }. Server emits SSE event `run.completed`.',
        '4. Live subscription: connect to GET /api/v1/events (SSE) to receive `run.started` and `run.completed` in real time (dashboards, CLI watchers, or Antigravity background watchers).',
      ].join('\n'),
    },
    'build-scorer': {
      implements: ['SKILLS', 'PLUGGABLE-SCORERS'],
      summary: 'How to implement, register, preview, and promote a language-agnostic scorer plugin (JS/Python/Rust) for the Theorycraft server.',
      body: [
        '# Building a Pluggable Scorer Plugin (Language-Agnostic JSON Stdio Protocol)',
        '1. Drop an executable script or binary into `scorers/<scorer_id>` (e.g. `.mjs`, `.py`, or compiled Rust binary).',
        '2. `--describe` prints JSON metadata: `{ id, direction: "higher"|"lower", unit, applies_to, description }`.',
        '3. Batch scoring via stdin/stdout (1 subprocess spawn per benchmark):',
        '   - stdin:  `{ benchmark, priors, control_runs, runs }` (each run carries full raw `outcomes[]`)',
        '   - stdout: `{ scores: { "<run_id>": { value: <number>, details?: <object> } } }`',
        '4. Register & cache: call `register_scorer` (POST /api/v1/benchmarks/:id/scorers). Scores are cached in SQLite keyed by `(run_id, scorer_id, plugin_sha256)` so editing a plugin auto-invalidates only its cached scores.',
        '5. Preview safely with `score_runs` (POST /api/v1/benchmarks/:id/score), then promote with `set_official_scorer` (PATCH /api/v1/benchmarks/:id/official-scorer) to re-rank all tested theories.',
      ].join('\n'),
    },
  },

  events: {
    'run.started': {
      implements: ['LIVE-EVENTS'],
      doc: 'Emitted over SSE (GET /api/v1/events) when a runner kicks off an experiment via POST /api/v1/runs.',
      format: (p) => `Run started: ${p.run_id} (${p.benchmark_id} ${p.arm} on ${p.model})`,
    },
    'run.completed': {
      implements: ['LIVE-EVENTS'],
      doc: 'Emitted over SSE (GET /api/v1/events) when a runner finishes streaming outcomes and completes a run.',
      format: (p) => `Run completed: ${p.run_id} (${p.benchmark_id} ${p.arm}, status=${p.status}, outcomes=${p.total_outcomes})`,
    },
    'benchmark.notable_result': {
      implements: ['NOTABLE-RESULT-CERT', 'LIVE-EVENTS'],
      doc: 'Emitted over SSE (GET /api/v1/events) when an uncertified theory hits SIGNIFICANT_GAIN on a benchmark, notifying the benchmark owner.',
      format: (p) => `Notable Result on ${p.benchmark_id} (owner: ${p.benchmark_owner}): ${p.theory_id} by ${p.theory_owner} reached SIGNIFICANT_GAIN (delta=${p.delta})`,
    },
  },

  rest: {
    'GET /api/v1/events': {
      implements: ['LIVE-EVENTS', 'REST-API'],
      doc: 'SSE stream of live experiment lifecycle events (run.started, run.completed, benchmark.notable_result).',
      auth: 'optional',
      stream: 'sse',
      events: ['run.started', 'run.completed', 'benchmark.notable_result'],
    },
    'GET /api/v1/health': {
      implements: ['REST-API'],
      doc: 'Declarative health check for the Theorycraft experiment ledger API.',
      auth: false,
      status: 200,
      response: { ok: true, service: 'emcp-ledger', storage: 'sqlite' },
    },
    'GET /api/v1/benchmarks': {
      implements: ['CATALOG-TOP-CI90', 'REST-API'],
      tool: 'list_benchmarks',
      doc: 'List benchmarks with version history, status, official scorer, and ok run counts.',
      auth: 'optional',
      query: { status: 'active' },
      status: 200,
      run(s, req) {
        const q = req.query || {};
        let list = Object.values(s.benchmarks);
        if (q.status) list = list.filter((b) => b.status === q.status);
        return { benchmarks: list.map((b) => ({ benchmark_id: b.benchmark_id, type: b.type, version: b.benchmark_rev, status: b.status, official_scorer: b.official_scorer })) };
      },
    },
    'PATCH /api/v1/benchmarks/:id/status': {
      implements: ['BENCH-VERSIONING', 'REST-API'],
      tool: 'set_benchmark_status',
      doc: 'Quarantine, invalidate, or mark a benchmark version saturated (mandatory reason).',
      auth: 'required',
      body: { benchmark_id: 'promql', status: 'quarantined', reason: 'spec.md L180 contradicts Prometheus v3.13.5' },
      status: 200,
      errors: [400, 404],
      run(s, req) {
        const b = s.benchmarks[(req.body && req.body.benchmark_id) || 'promql'];
        if (!b) throw new Error('404 unknown benchmark');
        const reason = String((req.body && req.body.reason) || '').trim();
        if (!reason) throw new Error('400 reason is required');
        b.status = req.body.status;
        b.status_reason = reason;
        return { benchmark_id: b.benchmark_id, version: b.benchmark_rev, status: b.status, status_reason: b.status_reason };
      },
    },
    'POST /api/v1/benchmarks/:id/versions': {
      implements: ['BENCH-VERSIONING', 'REST-API'],
      tool: 'create_benchmark_version',
      doc: 'Publish a redesigned benchmark version (v2) isolated from flawed v1 runs.',
      auth: 'required',
      body: { benchmark_id: 'promql', version: 'v2', reason: 'Fixed last_over_time __name__ preservation' },
      status: 201,
      errors: [400, 404],
      run(s, req) {
        const b = s.benchmarks[(req.body && req.body.benchmark_id) || 'promql'];
        if (!b) throw new Error('404 unknown benchmark');
        const prev = b.benchmark_rev;
        b.prior_flawed_rev = prev;
        b.benchmark_rev = String(req.body.version);
        b.status = 'active';
        b.status_reason = String(req.body.reason || '');
        b.versions.push({ version: b.benchmark_rev, status: 'active', parent_version: prev, reason: b.status_reason });
        return { benchmark_id: b.benchmark_id, current_version: b.benchmark_rev, prior_version: prev };
      },
    },
    'GET /api/v1/benchmarks/:id/rerun-candidates': {
      implements: ['BENCH-VERSIONING', 'REST-API'],
      tool: 'list_rerun_candidates',
      doc: 'List theories previously showing NOISE/no-effect on a flawed version to rerun on current version.',
      auth: 'optional',
      query: { benchmark_id: 'promql', from_version: 'v1' },
      status: 200,
      run(s, req) {
        const q = req.query || {};
        const b = s.benchmarks[q.benchmark_id || 'promql'];
        const fromRev = q.from_version || b.prior_flawed_rev || 'v1';
        const oldRank = rankBenchmark(s, b.benchmark_id, b.official_scorer, q.model || 'gemini-4-hydrogen-medium', fromRev);
        return { benchmark_id: b.benchmark_id, from_version: fromRev, target_version: b.benchmark_rev, rerun_candidates: oldRank.rankings.filter((r) => r.verdict === 'NOISE' || r.verdict === 'SIGNIFICANT_HARM') };
      },
    },
    'GET /api/v1/controls': {
      implements: ['CONTROLS-VARIANCE', 'REST-API'],
      tool: 'get_controls_summary',
      doc: 'Per-model baseline controls & variance diagnostics (N, mean, SD, CV%, min/max, variance_band).',
      auth: 'optional',
      query: { model: 'gemini-4-neon-medium' },
      status: 200,
      run(s, req) {
        const model = (req.query && req.query.model) || 'gemini-4-hydrogen-medium';
        return {
          model,
          controls: Object.values(s.benchmarks).filter((b) => b.status === 'active').map((b) => {
            const ok = s.runs.filter((r) => r.benchmark_id === b.benchmark_id && r.benchmark_rev === b.benchmark_rev && r.arm === 'CONTROL' && r.model === model && r.status === 'ok');
            if (!ok.length) return { benchmark_id: b.benchmark_id, version: b.benchmark_rev, n_ok: 0, variance_band: 'missing' };
            const ctx = { priors: computePriors(ok) };
            const vals = ok.map((r) => evalScore(b.official_scorer, r, ctx));
            const m = mean(vals);
            const sd = Math.sqrt(sampleVar(vals));
            const cvPct = ok.length >= 2 && Math.abs(m) > 1e-9 ? (sd / Math.abs(m)) * 100 : null;
            const band = ok.length < 2 ? 'insufficient' : cvPct < 5 ? 'low' : cvPct <= 15 ? 'moderate' : 'high';
            return { benchmark_id: b.benchmark_id, version: b.benchmark_rev, n_ok: ok.length, mean: r4(m), sd: r4(sd), cv_pct: cvPct !== null ? r4(cvPct) : null, variance_band: band };
          }),
        };
      },
    },
    'POST /api/v1/runs': {
      implements: ['HIGH-RES-OUTCOMES', 'REST-API'],
      tool: 'record_run',
      doc: 'Runner ingestion endpoint: idempotently create/update a run with per-test or per-file outcomes[].',
      auth: 'required',
      body: { run_id: 'fs-th104-s4', benchmark_id: 'frontier-spec-ab', arm: 'TH-104', theory_id: 'TH-104', model: 'gemini-4-hydrogen-medium', tokens: 103000, agent_time_s: 150.0, outcomes: [{ item_id: 'vis_01_parse', split: 'visible', category: 'parser', status: 'passed', duration_ms: 1.2 }] },
      status: 201,
      errors: [400, 404],
      run(s, req) {
        const a = req.body || {};
        const b = s.benchmarks[a.benchmark_id];
        if (!b) throw new Error(`404 unknown benchmark: ${a.benchmark_id}`);
        if (!a.run_id || !a.arm) throw new Error('400 run_id and arm are required');
        const rec = {
          run_id: String(a.run_id),
          benchmark_id: b.benchmark_id,
          benchmark_rev: a.benchmark_rev || b.benchmark_rev,
          arm: String(a.arm),
          theory_id: a.theory_id || null,
          model: String(a.model || 'gemini-4-hydrogen-medium'),
          status: a.status || 'ok',
          failure_reason: a.failure_reason || null,
          tokens: Number(a.tokens || 0),
          agent_time_s: Number(a.agent_time_s || 0),
          paired_control_run_id: a.paired_control_run_id || null,
          outcomes: Array.isArray(a.outcomes) ? a.outcomes : [],
        };
        const idx = s.runs.findIndex((r) => r.run_id === rec.run_id);
        if (idx >= 0) s.runs[idx] = rec;
        else s.runs.push(rec);
        return { run_id: rec.run_id, outcome_count: rec.outcomes.length };
      },
    },
    'POST /api/v1/runs/:run_id/outcomes': {
      implements: ['HIGH-RES-OUTCOMES', 'REST-API'],
      tool: 'append_run_outcomes',
      doc: 'Stream/append chunked per-test outcomes[] to a run (designed for 600+ test suites).',
      auth: 'required',
      body: { run_id: 'fs-th104-s4', outcomes: [{ item_id: 'hid_03_r_before_h', split: 'hidden', category: 'parser', status: 'passed', duration_ms: 1.4 }] },
      status: 200,
      errors: [404],
      run(s, req) {
        const a = req.body || {};
        const r = s.runs.find((x) => x.run_id === a.run_id);
        if (!r) throw new Error(`404 unknown run_id: ${a.run_id}`);
        const chunk = Array.isArray(a.outcomes) ? a.outcomes : [];
        r.outcomes.push(...chunk);
        return { run_id: r.run_id, appended: chunk.length, total_outcomes: r.outcomes.length };
      },
    },
    'PATCH /api/v1/runs/:run_id/complete': {
      implements: ['HIGH-RES-OUTCOMES', 'LIVE-EVENTS', 'REST-API'],
      doc: 'Mark a running experiment complete (ok | failed | timeout), record final tokens/agent_time_s, and emit run.completed SSE event.',
      auth: 'required',
      body: { run_id: 'fs-th104-s4', status: 'ok', tokens: 103000, agent_time_s: 150.0 },
      status: 200,
      errors: [400, 404],
      run(s, req) {
        const a = req.body || {};
        const r = s.runs.find((x) => x.run_id === a.run_id);
        if (!r) throw new Error(`404 unknown run_id: ${a.run_id}`);
        r.status = a.status || 'ok';
        r.tokens = Number(a.tokens ?? r.tokens);
        r.agent_time_s = Number(a.agent_time_s ?? r.agent_time_s);
        r.failure_reason = a.failure_reason || null;
        return { run_id: r.run_id, status: r.status, total_outcomes: r.outcomes.length, event_emitted: 'run.completed' };
      },
    },
    'GET /api/v1/runs/:run_id/outcomes': {
      implements: ['HIGH-RES-OUTCOMES', 'REST-API'],
      tool: 'query_run_outcomes',
      doc: 'Query individual test/instance outcomes for a run filtered by status, split, or category.',
      auth: 'optional',
      query: { run_id: 'pql-ctrl-s1', status: 'failed' },
      status: 200,
      errors: [404],
      run(s, req) {
        const q = req.query || {};
        const r = s.runs.find((x) => x.run_id === q.run_id);
        if (!r) throw new Error(`404 unknown run_id: ${q.run_id}`);
        let list = r.outcomes || [];
        if (q.status) list = list.filter((o) => o.status === q.status);
        return { run_id: r.run_id, total_matching: list.length, outcomes: list };
      },
    },

    'POST /api/v1/benchmarks/:id/scorers': {
      implements: ['PLUGGABLE-SCORERS', 'REST-API'],
      tool: 'register_scorer',
      doc: 'Register an alternate pluggable scorer (e.g. jeffreys_net_bits) on a benchmark.',
      auth: 'required',
      body: { benchmark_id: 'frontier-spec-ab', scorer_id: 'jeffreys_net_bits', direction: 'higher', description: 'Jeffreys signed Bernoulli surprisal bits' },
      status: 201,
    },
    'POST /api/v1/benchmarks/:id/score': {
      implements: ['PLUGGABLE-SCORERS', 'REST-API'],
      tool: 'score_runs',
      doc: 'Preview saved raw outcomes[] through any registered scorer without mutating official rankings.',
      auth: 'optional',
      body: { benchmark_id: 'frontier-spec-ab', scorer_id: 'jeffreys_net_bits' },
      status: 200,
    },
    'PATCH /api/v1/benchmarks/:id/official-scorer': {
      implements: ['PLUGGABLE-SCORERS', 'REST-API'],
      tool: 'set_official_scorer',
      doc: 'Promote a scorer to official for a benchmark and immediately re-rank all tested theories.',
      auth: 'required',
      body: { benchmark_id: 'frontier-spec-ab', scorer_id: 'jeffreys_net_bits', reason: 'Information-theoretic weighting of hard flips & regressions' },
      status: 200,
    },
    'GET /api/v1/leaderboard/top': {
      implements: ['CATALOG-TOP-CI90', 'REST-API'],
      tool: 'top_theories',
      doc: 'Top N theories that improve performance for each active benchmark (CI90 ranked).',
      auth: 'optional',
      query: { model: 'gemini-4-hydrogen-medium', limit: 5, only_significant: true },
      status: 200,
    },
    'GET /api/v1/theories/:id/confidence': {
      implements: ['CATALOG-TOP-CI90', 'REST-API'],
      tool: 'check_theory_confidence',
      doc: 'Check which active benchmarks have 90% CI confidence vs NOISE / NEEDS_RUNS for a theory.',
      auth: 'optional',
      query: { model: 'gemini-4-hydrogen-medium' },
      status: 200,
    },
    'PUT /api/v1/theories/:id/benchmarks': {
      implements: ['CATALOG-TOP-CI90', 'REST-API'],
      doc: 'Map or update the list of relevant benchmark IDs for a theory.',
      auth: 'optional',
      body: { benchmark_ids: ['frontier-spec-ab', 'minimail-spec-ab'] },
      status: 200,
    },
  },

  invariants: [
    {

      tests: 'OWNERSHIP',
      label: 'every question and benchmark has exactly one owner, a known identity',
      check: (_ev, s) => !s.multiUser || [...Object.values(s.questions), ...Object.values(s.benchmarks)].every((x) => typeof x.owner === 'string' && s.identities[x.owner]),
    },
    {
      tests: 'CERTIFICATION',
      label: "a certified run was certified by the owner of its benchmark",
      check: (_ev, s) => !s.multiUser || s.runs.every((r) => !isCertified(r) || r.certified_by === s.benchmarks[r.benchmark_id].owner),
    },
    {
      tests: 'BENCH-VERSIONING',
      label: 'every quarantined benchmark carries a non-empty reason',
      check: (_ev, s) => Object.values(s.benchmarks).every((b) => b.status !== 'quarantined' || b.status_reason.length > 0),
    },
    {
      tests: 'HIGH-RES-OUTCOMES',
      label: 'every ok run stores non-empty per-item outcomes[]',
      check: (_ev, s) => s.runs.every((r) => r.status !== 'ok' || (Array.isArray(r.outcomes) && r.outcomes.length > 0)),
    },
    {
      tests: 'ATTRIBUTION-LEADERBOARD',
      label: 'every theory in multi-user mode has an immutable owner who is a known identity',
      check: (_ev, s) => !s.multiUser || Object.values(s.theories).every((t) => typeof t.owner === 'string' && s.identities[t.owner]),
    },
    {
      tests: 'SHARED-EXPERIMENT-PLAN',
      label: 'every shared experiment plan node is tagged with a contributor who is a known identity',
      check: (_ev, s) => !s.multiUser || !s.experimentPlans || Object.values(s.experimentPlans).every((p) => p.nodes.every((n) => typeof n.contributor === 'string' && s.identities[n.contributor])),
    },
  ],

  scenes: {
    '1. Getting in: signing in and who you are': [
      scene(
        'Signing in: a call with no token starts the sign-in, and the retried call acts as you',
        [
          start('rae-laptop', { agent: 'rae-laptop' }),
          user('Who am I in Theorycraft?'),
          call('whoami'),
          expect('AUTH-SESSIONS', 'with no token whoami answers identity null (a write would answer 401); nothing is guessed about who is asking, so the client starts the sign-in', (_s, last) => last.identity === null && last.authenticated === false),
          signIn('rae'),
          call('whoami'),
          expect('AUTH-SESSIONS', 'after the sign-in (register, pick the account at the identity provider, consent) the retried call acts as rae, the token\'s subject', (_s, last) => last.identity === 'rae'),
          say('You are rae, the account the identity provider signed in.'),
          stop(),
        ],
        [
          scene(
            'See what you own',
            [
              user('Which questions and benchmarks do I own?'),
              call('whoami'),
              expect('OWNERSHIP', 'whoami lists what the signed-in identity owns: the seeded question and the three seeded benchmarks', (_s, last) => last.identity === 'rae' && last.owns.questions.join() === 'Q-SPEC' && last.owns.benchmarks.length === 3),
              say('You own the spec question, Q-SPEC, and the three seeded benchmarks: frontier-spec-ab, lossy-dna and promql.'),
              stop(),
            ],
          ),
        ],
      ),
      scene(
        'A second session of the same account acts as the same identity',
        [
          start('rae-desktop', { agent: 'rae-desktop' }),
          user('Who am I on this machine?'),
          call('whoami'),
          expect('AUTH-SESSIONS', 'a new session holds no token yet: identity null', (_s, last) => last.identity === null && last.authenticated === false),
          signIn('rae'),
          call('whoami'),
          expect('AUTH-SESSIONS', 'the desktop session, signed in with the same account, acts as rae', (_s, last) => last.identity === 'rae'),
          say('Same account, second machine: you are rae here too.'),
          stop(),
        ],
      ),
      scene(
        'Someone who is not signed in is refused',
        [
          start('guest', { agent: 'guest' }),
          user('Create a question called Q-SPAM.'),
          call('create_question', { question_id: 'Q-SPAM', title: 'x' }),
          expect('AUTH-SESSIONS', 'the session with no token is refused with a 401 and nothing is created', (s, _l, tool) => /^401/.test((tool && tool.error) || '') && !s.questions['Q-SPAM']),
          say('I am not signed in, so I cannot create anything.'),
          stop(),
        ],
      ),
      scene(
        'Someone whose consent is denied at the identity provider stays refused',
        [
          start('guest-denied', { agent: 'guest-denied' }),
          user('Create a question called Q-SPAM.'),
          call('create_question', { question_id: 'Q-SPAM', title: 'x' }),
          expect('AUTH-SESSIONS', 'with no token the call is a 401 and the sign-in starts', (_s, _l, tool) => /^401/.test((tool && tool.error) || '')),
          authorize({ server: SIM_SERVER, scope: 'theorycraft', prm: { authorization_servers: [SIM_ISS] }, as: { issuer: SIM_ISS, client_id_metadata_document_supported: true }, principal: { subject: 'kim' }, consent: 'deny' }),
          call('create_question', { question_id: 'Q-SPAM', title: 'x' }),
          expect('AUTH-SESSIONS', 'a denied consent binds no token: the retried call is still a 401 and nothing is created', (s, _l, tool) => /^401/.test((tool && tool.error) || '') && !s.questions['Q-SPAM']),
          say('I refused consent at the identity provider, so I still cannot create anything.'),
          stop(),
        ],
      ),
    ],
    '2. Creating a benchmark and its controls': [
      scene(
        'Anyone adds a benchmark of their own and owns it',
        [
          start('kim', { agent: 'kim' }),
          signIn('kim'),
          user('Add my benchmark lit-recall: a pass/fail battery of literature lookups, higher is better. Its code is in kim/bench-lit-recall.'),
          call('create_benchmark', { benchmark_id: 'lit-recall', type: 'recall', description: 'Pass/fail battery of literature lookups', measurement_class: 'binary_battery', official_scorer: 'jeffreys_net_bits', official_scorer_direction: 'higher', official_scorer_unit: 'bits', control_type: 'stochastic', code_ref: { repo: 'kim/bench-lit-recall', commit: 'main' } }),
          expect('OWNERSHIP', 'kim owns lit-recall', (_s, last) => last.owner === 'kim'),
          expect('BENCHMARK-REGISTRATION', "the ledger records its measurement class, official scorer with direction and unit, and the GitHub repo that holds its code (checked to exist)", (s) => s.benchmarks['lit-recall'].measurement_class === 'binary_battery' && s.benchmarks['lit-recall'].scorers[0].unit === 'bits' && s.benchmarks['lit-recall'].github_repo === 'kim/bench-lit-recall'),
          say('lit-recall is yours: a binary battery, so its official scorer is jeffreys_net_bits (bits, higher is better), the one scorer the ledger allows for that class; with stochastic controls. Its code is in kim/bench-lit-recall, which exists on GitHub.'),
          stop(),
        ],
        [
          scene(
            'The benchmark owner registers a scorer on it',
            [
              loadSkill('build-scorer'),
              expect('SKILLS', 'build-scorer skill loads on demand', () => true),
              user('Register the hidden-test pass rate scorer on lit-recall too.'),
              call('register_scorer', { benchmark_id: 'lit-recall', scorer_id: 'hidden_s_test', direction: 'higher', unit: 'fraction', code_ref: { repo: 'acme/scorers', commit: '9c8d7e6', path: 'hidden_s_test.mjs' }, description: 'Pass rate over the hidden split of outcomes[]' }),
              expect('BENCHMARK-REGISTRATION', 'the owner registers a scorer with its direction, unit and plugin code (repo, commit, path, checked on GitHub); the official scorer is unchanged', (s) => { const x = s.benchmarks['lit-recall'].scorers.find((y) => y.scorer_id === 'hidden_s_test'); return x && x.unit === 'fraction' && x.code_ref.commit === '9c8d7e6' && s.benchmarks['lit-recall'].official_scorer === 'jeffreys_net_bits'; }),
              say('hidden_s_test (a fraction, higher is better) is registered on lit-recall from acme/scorers at 9c8d7e6. The official scorer is still jeffreys_net_bits.'),
              stop(),
            ],
          ),
        ],
      ),
      scene(
        'A benchmark whose code is not on GitHub is refused',
        [
          start('kim', { agent: 'kim' }),
          signIn('kim'),
          user('Add my benchmark lit-recall-2; its code is in kim/bench-lit-recall-2.'),
          call('create_benchmark', { benchmark_id: 'lit-recall-2', measurement_class: 'binary_battery', official_scorer: 'jeffreys_net_bits', official_scorer_direction: 'higher', official_scorer_unit: 'bits', code_ref: { repo: 'kim/bench-lit-recall-2', commit: 'main' } }),
          expect('BENCHMARK-REGISTRATION', 'a benchmark naming a repo that is not on GitHub is refused and nothing is created', (s, last) => last.code === 'code_not_found' && !s.benchmarks['lit-recall-2']),
          say('kim/bench-lit-recall-2 is not on GitHub, so the benchmark was not created. Push the code first, or check the repo name.'),
          stop(),
        ],
      ),
      scene(
        'Nobody else can claim a benchmark id that already exists',
        [
          start('ana', { agent: 'ana' }),
          signIn('ana'),
          user('Create a benchmark called frontier-spec-ab for me.'),
          call('create_benchmark', { benchmark_id: 'frontier-spec-ab', github_repo: 'ana/x', official_scorer: 'overall_pass_rate' }),
          expect('OWNERSHIP', 'ana cannot claim a benchmark id that exists; rae stays the owner', (s, last) => last.code === 'already_owned' && s.benchmarks['frontier-spec-ab'].owner === 'rae'),
          say('frontier-spec-ab already exists and belongs to rae, so I cannot create it.'),
          stop(),
        ],
      ),
      scene(
        'Only the owner of a benchmark can change it',
        [
          start('ana', { agent: 'ana' }),
          signIn('ana'),
          user('Quarantine frontier-spec-ab.'),
          call('set_benchmark_status', { benchmark_id: 'frontier-spec-ab', status: 'quarantined', reason: 'I dislike it' }),
          expect('OWNERSHIP', 'ana cannot change rae\'s benchmark; it stays active', (s, last) => last.code === 'not_owner' && s.benchmarks['frontier-spec-ab'].status === 'active'),
          say('frontier-spec-ab belongs to rae, so I cannot quarantine it.'),
          stop(),
        ],
      ),
      scene(
        'Anyone submits a control run on a benchmark; it starts uncertified',
        [
          start('kim', { agent: 'kim' }),
          signIn('kim'),
          user('Submit a control run of my own on frontier-spec-ab.'),
          meanwhile('Kim runs the unmodified harness on her machine', () => {}),
          call('submit_run', { run_id: 'kim-ctrl-1', control: true, benchmark_id: 'frontier-spec-ab', code_ref: { repo: 'kim/ctrl', commit: 'c0ffee' }, outcomes: fsOutcomes(['hid_01_dag', 'hid_02_fmt', 'vis_01_parse']) }),
          expect('OPEN-SUBMISSION', 'a control run starts uncertified like any run', (s, last) => last.control === true && s.runs.find((r) => r.run_id === 'kim-ctrl-1').certification === 'uncertified'),
          say("Your control run is recorded and counts in the frontier-spec-ab baseline straight away. If rae, who owns the benchmark, certifies it, it gets a certified badge: his word that the run is sound. That is all certification adds."),
          stop(),
        ],
      ),
      scene(
        'An uncertified control counts by default and is flagged',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          user('Show me the Q-SPEC leaderboard on frontier-spec-ab.'),
          call('question_leaderboard', { question_id: 'Q-SPEC', benchmark_id: 'frontier-spec-ab' }),
          expect('CERT-LEADERBOARD', "every control counts by default: the baseline is 4 controls, and kim's uncertified kim-ctrl-0 is flagged", (_s, last) => last.control_n === 4 && last.uncertified_controls.join() === 'kim-ctrl-0'),
          say("The baseline is four control runs. One of them, kim's kim-ctrl-0, is not certified yet."),
          stop(),
        ],
        [
          scene(
            'Narrow the baseline to certified controls',
            [
              user('Show it with certified runs only.'),
              call('question_leaderboard', { question_id: 'Q-SPEC', benchmark_id: 'frontier-spec-ab', certified_only: true }),
              expect('CERT-LEADERBOARD', 'certified_only leaves kim-ctrl-0 out: the baseline is the 3 certified controls', (_s, last) => last.certified_only && last.control_n === 3),
              say("With certified runs only, kim-ctrl-0 is left out: the baseline is the 3 certified controls, pass rate 0.611 (0.625 with all 4).\n\n| theory | runs | certified | pass rate | vs control | 90% CI | verdict |\n| --- | --- | --- | --- | --- | --- | --- |\n| TH-093 | 3 | 3 | 1.00 | +0.39 | +0.23 to +0.55 | gain |\n| TH-104 | 3 | 3 | 0.89 | +0.28 | +0.11 to +0.45 | gain |\n| TH-094 | 3 | 3 | 0.33 | -0.28 | -0.44 to -0.12 | harm |"),
              stop(),
            ],
          ),
          scene(
            'Once the benchmark owner certifies it, the control counts in the certified view too',
            [
              user("Kim's control uses the unmodified harness. Certify it."),
              meanwhile('Rae reads the harness config in kim/ctrl on GitHub', () => {}),
              call('certify_run', { run_id: 'kim-ctrl-0', note: 'read the harness config' }),
              call('question_leaderboard', { question_id: 'Q-SPEC', benchmark_id: 'frontier-spec-ab', certified_only: true }),
              expect('CERTIFICATION', 'once the benchmark owner certifies it, the control is in the certified baseline too (4 controls)', (_s, last) => last.control_n === 4),
              say('kim-ctrl-0 is certified, so the certified-only baseline is four controls as well.'),
              stop(),
            ],
          ),
        ],
      ),
    ],
    '3. Opening a research question': [
      scene(
        'Anyone creates an open research question and owns it',
        [
          start('ana', { agent: 'ana' }),
          signIn('ana'),
          user('Create a literature-recall question for me.'),
          call('create_question', { question_id: 'Q-LIT', title: 'Can an agent find the relevant literature?' }),
          expect('OWNERSHIP', 'ana creates Q-LIT and owns it', (s, last) => last.ok && s.questions['Q-LIT'].owner === 'ana'),
          say('Q-LIT is created and you own it.'),
          stop(),
        ],
        [
          scene(
            'The question owner decides which benchmarks are in the question',
            [
              user('Put the spec-fidelity benchmark, frontier-spec-ab, into Q-LIT.'),
              call('set_question_links', { question_id: 'Q-LIT', benchmark_ids: ['frontier-spec-ab'] }),
              expect('QUESTION-BENCHMARKS', 'the question owner puts frontier-spec-ab into Q-LIT without rae agreeing', (s, last) => last.ok && s.questions['Q-LIT'].benchmark_ids.join() === 'frontier-spec-ab' && s.benchmarks['frontier-spec-ab'].owner === 'rae'),
              say('frontier-spec-ab is in Q-LIT now. Rae still owns the benchmark.'),
              stop(),
            ],
            [
              scene(
                'A benchmark that does not exist is refused by name',
                [
                  user('Put the benchmark nope into Q-LIT.'),
                  call('set_question_links', { question_id: 'Q-LIT', benchmark_ids: ['nope'] }),
                  expect('QUESTION-BENCHMARKS', 'a benchmark that does not exist is refused by name and Q-LIT is unchanged', (s, last) => last.code === 'unknown_benchmark' && last.details.unknown.join() === 'nope' && s.questions['Q-LIT'].benchmark_ids.join() === 'frontier-spec-ab'),
                  say('There is no benchmark called nope, so Q-LIT is unchanged.'),
                  stop(),
                ],
              ),
              scene(
                'The question owner picks the baseline and the scoring metric',
                [
                  user('Set Q-LIT to rank frontier-spec-ab by the hidden-test pass rate against the Hydrogen control.'),
                  call('configure_question', { question_id: 'Q-LIT', benchmark_id: 'frontier-spec-ab', scorer_id: 'hidden_s_test', baseline: { arm: 'CONTROL', model: 'gemini-4-hydrogen-medium' } }),
                  expect('OWNER-CONFIG', 'the question owner sets the baseline and the metric', (s, last) => last.ok && s.questions['Q-LIT'].scoring['frontier-spec-ab'] === 'hidden_s_test' && s.questions['Q-LIT'].baseline.model === 'gemini-4-hydrogen-medium'),
                  say('Q-LIT ranks frontier-spec-ab by the hidden-test pass rate against Hydrogen.'),
                  stop(),
                ],
                [
                  scene(
                    'A metric must be registered on the benchmark first, by its owner',
                    [
                      user('Rank it by jeffreys_net_bits instead.'),
                      call('configure_question', { question_id: 'Q-LIT', benchmark_id: 'frontier-spec-ab', scorer_id: 'jeffreys_net_bits' }),
                      expect('OWNER-CONFIG', 'a scorer must be registered on the benchmark first, by the benchmark owner', (_s, last) => last.code === 'scorer_not_registered' && last.details.owner === 'rae'),
                      say('jeffreys_net_bits is not registered on frontier-spec-ab, and only rae can register it, so the ranking stays as it was.'),
                      stop(),
                    ],
                  ),
                ],
              ),
            ],
          ),
        ],
      ),
      scene(
        'A second claim on an existing question id is refused',
        [
          start('kim', { agent: 'kim' }),
          signIn('kim'),
          user('Create a question called Q-SPEC for me.'),
          call('create_question', { question_id: 'Q-SPEC', title: 'mine' }),
          expect('OWNERSHIP', 'a second claim on Q-SPEC is refused; rae stays the only owner', (s, last) => last.code === 'already_owned' && last.details.owner === 'rae' && s.questions['Q-SPEC'].owner === 'rae'),
          say('Q-SPEC already exists and belongs to rae, so I cannot create it.'),
          stop(),
        ],
      ),
      scene(
        'A benchmark owner cannot put the benchmark into someone else\'s question',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          user('Put lossy-dna into ana\'s Q-REASON.'),
          call('set_question_links', { question_id: 'Q-REASON', benchmark_ids: ['frontier-spec-ab', 'lossy-dna'] }),
          expect('QUESTION-BENCHMARKS', 'rae owns lossy-dna but not Q-REASON: refused with not_owner, Q-REASON unchanged', (s, last) => last.code === 'not_owner' && last.details.owner === 'ana' && s.questions['Q-REASON'].benchmark_ids.join() === 'frontier-spec-ab'),
          say('Q-REASON is ana\'s, so I cannot change which benchmarks are in it.'),
          stop(),
        ],
      ),
      scene(
        'Only the question owner changes its baseline',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          user('Change the Q-REASON baseline to Luna.'),
          call('configure_question', { question_id: 'Q-REASON', benchmark_id: 'frontier-spec-ab', scorer_id: 'overall_pass_rate', baseline: { arm: 'CONTROL', model: 'gpt-6-luna' } }),
          expect('OWNER-CONFIG', 'rae owns the benchmark but not the question: refused with not_owner, baseline unchanged', (s, last) => last.code === 'not_owner' && last.details.owner === 'ana' && s.questions['Q-REASON'].baseline.model === 'gemini-4-hydrogen-medium'),
          say('The baseline is ana\'s to choose, so it stays on Hydrogen.'),
          stop(),
        ],
      ),
    ],
    '4. Adding a theory to a question and tracking progress': [
      scene(
        'Anyone submits a theory and as many runs as they like',
        [
          start('kim', { agent: 'kim' }),
          signIn('kim'),
          user('Submit my theory TH-201 against the spec question and submit three runs of it.'),
          call('submit_theory', { theory_id: 'TH-201', name: 'Schema-first prompting', question_id: 'Q-SPEC' }),
          expect('OPEN-SUBMISSION', 'kim, who owns nothing in Q-SPEC, can submit a theory to it', (s, last) => last.ok && s.theories['TH-201'].submitted_by === 'kim'),
          meanwhile('Kim runs TH-201 three times on her own machine and pushes the code to GitHub', () => {}),
          call('submit_run', { run_id: 'kim-1', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-201', code_ref: { repo: 'kim/th-201', commit: 'a1b2c3d' }, tokens: 90000, agent_time_s: 140, outcomes: fsOutcomes() }),
          call('submit_run', { run_id: 'kim-2', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-201', code_ref: { repo: 'kim/th-201', commit: 'a1b2c3d' }, tokens: 92000, agent_time_s: 141, outcomes: fsOutcomes() }),
          call('submit_run', { run_id: 'kim-3', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-201', code_ref: { repo: 'kim/th-201', commit: 'a1b2c3d' }, tokens: 91000, agent_time_s: 139, outcomes: fsOutcomes() }),
          expect('OPEN-SUBMISSION', 'every submitted run starts uncertified', (s) => ['kim-1', 'kim-2', 'kim-3'].every((id) => s.runs.find((r) => r.run_id === id).certification === 'uncertified')),
          say('TH-201 and its three runs are submitted. Each run starts uncertified.'),
          stop(),
        ],
        [
          scene(
            'A run whose commit is not on GitHub is refused',
            [
              user('Submit a fourth run, from commit deadbee.'),
              call('submit_run', { run_id: 'kim-4', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-201', code_ref: { repo: 'kim/th-201', commit: 'deadbee' }, outcomes: fsOutcomes() }),
              expect('BENCHMARK-REGISTRATION', 'a run naming a commit that is not on GitHub is refused and not recorded', (s, last) => last.code === 'code_not_found' && !s.runs.some((r) => r.run_id === 'kim-4')),
              say('Commit deadbee is not in kim/th-201 on GitHub, so the run was not recorded. Push the commit, then submit it again.'),
              stop(),
            ],
          ),
        ],
      ),
      scene(
        'Every run ranks by default, certified or not',
        [
          start('ana', { agent: 'ana' }),
          signIn('ana'),
          user('Where does my theory TH-300 stand in Q-REASON?'),
          call('question_leaderboard', { question_id: 'Q-REASON', benchmark_id: 'frontier-spec-ab' }),
          expect('CERT-LEADERBOARD', 'TH-300 ranks on its two runs although neither is certified; the row says 0 certified', (_s, last) => last.rankings.some((r) => r.theory_id === 'TH-300' && r.n_treatment === 2 && r.certified_runs === 0)),
          say("Q-REASON on frontier-spec-ab, overall pass rate against the Hydrogen control (4 runs, pass rate 0.625). TH-300 ranks on its two runs; neither is certified yet.\n\n| theory | runs | certified | pass rate | vs control | 90% CI | verdict |\n| --- | --- | --- | --- | --- | --- | --- |\n| TH-093 | 3 | 3 | 1.00 | +0.38 | +0.28 to +0.47 | gain |\n| TH-300 | 2 | 0 | 1.00 | +0.38 | +0.28 to +0.47 | gain |\n| TH-104 | 3 | 3 | 0.89 | +0.26 | +0.12 to +0.41 | gain |\n| TH-094 | 3 | 3 | 0.33 | -0.29 | -0.39 to -0.19 | harm |"),
          stop(),
        ],
        [
          scene(
            'Narrow the leaderboard to certified runs',
            [
              user('Show only certified results.'),
              call('question_leaderboard', { question_id: 'Q-REASON', benchmark_id: 'frontier-spec-ab', certified_only: true }),
              expect('CERT-LEADERBOARD', 'certified_only drops TH-300, which has no certified run', (_s, last) => last.certified_only && !last.rankings.some((r) => r.theory_id === 'TH-300')),
              say("With certified runs only, TH-300 drops out (no certified run yet) and the control is the 3 certified runs, pass rate 0.611.\n\n| theory | runs | certified | pass rate | vs control | 90% CI | verdict |\n| --- | --- | --- | --- | --- | --- | --- |\n| TH-093 | 3 | 3 | 1.00 | +0.39 | +0.23 to +0.55 | gain |\n| TH-104 | 3 | 3 | 0.89 | +0.28 | +0.11 to +0.45 | gain |\n| TH-094 | 3 | 3 | 0.33 | -0.28 | -0.44 to -0.12 | harm |"),
              stop(),
            ],
          ),
        ],
      ),
      scene(
        "Anyone can rerun someone else's theory; the run is labelled as a reproduction",
        [
          start('kim', { agent: 'kim' }),
          signIn('kim'),
          user("I reran ana's TH-300 from her commit b4d1e5f. Submit my run."),
          meanwhile("Kim runs ana/th-300 at b4d1e5f on her machine", () => {}),
          call('submit_run', { run_id: 'kim-r1', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-300', code_ref: { repo: 'ana/th-300', commit: 'b4d1e5f' }, outcomes: fsOutcomes() }),
          expect('OPEN-SUBMISSION', "kim's run of ana's theory is recorded, uncertified, and labelled as reproduced by kim", (s, last) => last.reproduced_by === 'kim' && last.theory_submitted_by === 'ana' && s.runs.find((r) => r.run_id === 'kim-r1').certification === 'uncertified'),
          say("Your run of TH-300 is recorded as a reproduction by kim of ana's theory. Like any run it starts uncertified."),
          stop(),
        ],
      ),
      scene(
        'The owner of a question cannot certify runs on someone else\'s benchmark',
        [
          start('ana', { agent: 'ana' }),
          signIn('ana'),
          user('Certify my run ana-1 in Q-REASON.'),
          call('certify_run', { run_id: 'ana-1', note: 'looks fine to me' }),
          expect('CERTIFICATION', "a question's owner cannot certify runs on someone else's benchmark", (s, last) => last.code === 'not_owner' && last.details.owner === 'rae' && s.runs.find((r) => r.run_id === 'ana-1').certification === 'uncertified'),
          say('Q-REASON is yours, but rae owns frontier-spec-ab, so only he can certify runs on it. To certify runs yourself, create a benchmark of your own.'),
          stop(),
        ],
      ),
      scene(
        'The question owner reproduces a strong uncertified theory, then certifies it',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          user('Show me the Q-SPEC leaderboard on frontier-spec-ab.'),
          call('question_leaderboard', { question_id: 'Q-SPEC', benchmark_id: 'frontier-spec-ab' }),
          expect('CERT-LEADERBOARD', "ana's TH-300 ties for first with a significant gain, on runs nobody has certified", (_s, last) => last.rankings.slice(0, 2).some((r) => r.theory_id === 'TH-300' && r.verdict === 'SIGNIFICANT_GAIN' && r.certified_runs === 0)),
          say("TH-300, ana's theory, ties TH-093 for first with a significant gain, but none of its two runs is certified yet."),
          user("That's very good. I'll rerun her code myself before I believe it."),
          meanwhile('Rae runs ana/th-300 at b4d1e5f on their machine', () => {}),
          call('submit_run', { run_id: 'rae-r1', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-300', code_ref: { repo: 'ana/th-300', commit: 'b4d1e5f' }, outcomes: fsOutcomes() }),
          expect('OPEN-SUBMISSION', "rae's rerun is recorded as a reproduction by rae", (_s, last) => last.reproduced_by === 'rae'),
          user("My rerun matches hers. Certify ana's two runs and my reproduction."),
          call('certify_run', { run_id: 'ana-1', note: 'reproduced as rae-r1' }),
          call('certify_run', { run_id: 'ana-2', note: 'reproduced as rae-r1' }),
          call('certify_run', { run_id: 'rae-r1', note: 'my own rerun of b4d1e5f' }),
          expect('CERTIFICATION', 'the three runs are certified by rae, the benchmark owner, with their notes', (s) => ['ana-1', 'ana-2', 'rae-r1'].every((id) => { const r = s.runs.find((x) => x.run_id === id); return r.certification === 'certified' && r.certified_by === 'rae' && r.certification_note; })),
          call('question_leaderboard', { question_id: 'Q-SPEC', benchmark_id: 'frontier-spec-ab', certified_only: true }),
          expect('CERT-LEADERBOARD', 'with certified runs only, TH-300 ranks on 3 certified runs, reproduced by rae', (_s, last) => last.rankings.some((r) => r.theory_id === 'TH-300' && r.n_treatment === 3 && r.certified_runs === 3 && r.reproduced_by.join() === 'rae')),
          say("Your rerun matched, so ana's two runs and yours are certified. TH-300 now ranks in the certified-only view on three runs, one of them your reproduction."),
          stop(),
        ],
        [
          scene(
            'A run is certified once',
            [
              user('Certify ana-1 again, to be safe.'),
              call('certify_run', { run_id: 'ana-1' }),
              expect('CERTIFICATION', 'a run is certified once', (_s, last) => last.code === 'already_certified'),
              say('ana-1 is already certified, so nothing changed.'),
              stop(),
            ],
          ),
          scene(
            'A certification counts in every question that includes the benchmark',
            [
              user("Does that count in ana's Q-REASON too?"),
              call('question_leaderboard', { question_id: 'Q-REASON', benchmark_id: 'frontier-spec-ab', certified_only: true }),
              expect('CERT-LEADERBOARD', "Q-REASON's certified view ranks the same three certified runs: the certification belongs to the benchmark, not to a question", (_s, last) => last.rankings.some((r) => r.theory_id === 'TH-300' && r.certified_runs === 3) && last.owner === 'ana' && last.benchmark_owner === 'rae'),
              say("Yes. In ana's Q-REASON, TH-300 ranks on the same three certified runs, because a certification belongs to the benchmark."),
              stop(),
            ],
          ),
        ],
      ),
      scene(
        'Runner kicks off & completes a run via REST API, firing SSE events',
        [
          start('s0', { agent: 'analyst' }),
          loadSkill('integrate-runner'),
          expect('SKILLS', 'integrate-runner skill loads on demand', () => true),
          signIn('rae'),
          user('Tell me when the next frontier-spec-ab run completes.'),
          backgroundWatch('run.completed', { via: 'monitor', description: 'wait for the next frontier-spec-ab run to complete', command: "curl -N 'http://localhost:4190/api/v1/events?benchmark_id=frontier-spec-ab' | grep -m1 run.completed", endpoint: 'GET /api/v1/events' }),
          say('The ledger pushes nothing over MCP, so I started a Monitor on its SSE feed for frontier-spec-ab; it ends on the first run.completed.'),
          stop(),
          authorize({ server: SIM_SERVER, scope: 'theorycraft', prm: { authorization_servers: [SIM_ISS] }, as: { issuer: SIM_ISS }, extension: 'client-credentials', credentials: 'secret', clientId: 'runner', principal: { subject: 'runner' }, actor: 'runner' }),
          rest('POST', '/api/v1/runs', { actor: 'runner', body: { run_id: 'fs-th104-s4', benchmark_id: 'frontier-spec-ab', arm: 'TH-104', theory_id: 'TH-104', model: 'gemini-4-hydrogen-medium', status: 'running', tokens: 0, agent_time_s: 0, outcomes: [] } }),
          push('run.started', { run_id: 'fs-th104-s4', benchmark_id: 'frontier-spec-ab', arm: 'TH-104', model: 'gemini-4-hydrogen-medium' }),
          expect('LIVE-EVENTS', 'the server emits run.started on its SSE feed when the runner kicks off the experiment', (_s, _l, _t, _h, p) => Boolean(p)),
          expect('AGENT-WAKE', 'the HTTP server cannot push the agent: it is not woken by run.started', (_s, _l, _t, _h, p) => !(p && p.wakes)),
          stop(),
          rest('POST', '/api/v1/runs/:run_id/outcomes', { actor: 'runner', body: { run_id: 'fs-th104-s4', outcomes: [{ item_id: 'vis_01_parse', split: 'visible', category: 'parser', status: 'passed', duration_ms: 1.2 }, { item_id: 'hid_03_r_before_h', split: 'hidden', category: 'parser', status: 'passed', duration_ms: 1.4 }, { item_id: 'hid_18_fr202_cycle', split: 'hidden', category: 'linter', status: 'failed', duration_ms: 1.6, error: 'FR202 leaked missing_t' }] } }),
          expect('HIGH-RES-OUTCOMES', 'Runner streams chunked per-test outcomes via POST /api/v1/runs/:run_id/outcomes (200)', (_s, last, _t, _h, _p, _c, all) => all.rest.status === 200 && last.total_outcomes === 3),
          rest('PATCH', '/api/v1/runs/:run_id/complete', { actor: 'runner', body: { run_id: 'fs-th104-s4', status: 'ok', tokens: 103000, agent_time_s: 150.0 } }),
          expect('REST-API', 'Runner marks run complete via PATCH /api/v1/runs/:run_id/complete (200)', (_s, last, _t, _h, _p, _c, all) => all.rest.status === 200 && last.event_emitted === 'run.completed'),
          push('run.completed', { run_id: 'fs-th104-s4', benchmark_id: 'frontier-spec-ab', arm: 'TH-104', status: 'ok', total_outcomes: 3 }),
          expect('LIVE-EVENTS', 'the server emits run.completed on its SSE feed, which ends the agent\'s Monitor', (_s, _l, _t, _h, p) => Boolean(p)),
          expect('AGENT-WAKE', 'whether that Monitor line wakes the idle analyst is unverified in the Claude Code docs, so the replay does not show it waking', (_s, _l, _t, _h, p) => !(p && p.wakes)),
          rest('GET', '/api/v1/runs/:run_id/outcomes', { query: { run_id: 'fs-th104-s4', status: 'failed' } }),
          expect('HIGH-RES-OUTCOMES', 'Failed per-test outcomes and tracebacks are immediately queryable via REST', (_s, last, _t, _h, _p, _c, all) => all.rest.status === 200 && last.total_matching === 1 && last.outcomes[0].item_id === 'hid_18_fr202_cycle'),
          say('fs-th104-s4 completed (2/3 passed; hid_18_fr202_cycle failed with FR202 leaked missing_t).'),
          stop(),
        ],
      ),
      scene(
        'Try the Jeffreys surprisal scorer on frontier-spec-ab',
        [
          start('s1b', { agent: 'analyst' }),
          signIn('rae'),
          loadSkill('build-scorer'),
          expect('SKILLS', 'build-scorer skill loads on demand', () => true),
          user('Would weighting the hard flips by how surprising they are change the ranking on frontier-spec-ab? Try Jeffreys surprisal bits on our saved outcomes.'),
          call('register_scorer', { benchmark_id: 'frontier-spec-ab', scorer_id: 'jeffreys_net_bits', direction: 'higher', unit: 'bits', code_ref: { repo: 'acme/scorers', commit: '9c8d7e6', path: 'jeffreys_net_bits.py' }, description: 'Jeffreys signed Bernoulli surprisal bits over raw outcomes[]' }),
          call('score_runs', { benchmark_id: 'frontier-spec-ab', scorer_id: 'jeffreys_net_bits', model: 'gemini-4-hydrogen-medium' }),
          expect('PLUGGABLE-SCORERS', 'Previewing jeffreys_net_bits over saved raw outcomes[] ranks TH-093 and TH-300 level first, TH-104 next (all SIGNIFICANT_GAIN), TH-094 last (SIGNIFICANT_HARM); TH-300 shows 0 certified runs', (_s, last) => !last.is_official_scorer && last.rankings.slice(0, 2).map((r) => r.theory_id).sort().join() === 'TH-093,TH-300' && last.rankings[2].theory_id === 'TH-104' && last.rankings[3].theory_id === 'TH-094' && last.rankings[3].verdict === 'SIGNIFICANT_HARM' && last.rankings.find((r) => r.theory_id === 'TH-300').certified_runs === 0),
          say("Previewed on the saved outcomes, nothing rerun: TH-093 and ana's TH-300 are level first, TH-104 next (all significant gains), TH-094 last (a significant harm). TH-300's two runs are not certified yet. It is only a preview; the official scorer has not changed."),
          stop(),
        ],
        [
          scene(
            'Make the Jeffreys surprisal scorer official on frontier-spec-ab',
            [
              user('That ranking looks right. Make it the official scorer.'),
              call('set_official_scorer', { benchmark_id: 'frontier-spec-ab', scorer_id: 'jeffreys_net_bits', reason: 'Information-theoretic weighting of hard flips and regressions.' }),
              expect('PLUGGABLE-SCORERS', 'Promoted jeffreys_net_bits to official scorer and re-ranked all tested theories', (s, last) => s.benchmarks['frontier-spec-ab'].official_scorer === 'jeffreys_net_bits' && last.is_official_scorer),
              say('jeffreys_net_bits is now the official scorer on frontier-spec-ab, and the theories are re-ranked under it.'),
              stop(),
            ],
          ),
        ],
      ),
    ],
    '5. Reviewing a benchmark': [
      scene(
        'How much the lossy-dna baseline varies between models',
        [
          start('s3', { agent: 'analyst' }),
          user('How noisy is the lossy-dna baseline, and does it differ between models?'),
          call('get_controls_summary', { benchmark_id: 'lossy-dna' }),
          expect('CONTROLS-VARIANCE', 'one call returns every model the ledger knows: Hydrogen and Neon are low variance, Luna is not', (_s, last) => last.models.length === 3 && last.models.find((m) => m.model === 'gemini-4-hydrogen-medium').variance_band === 'low' && last.models.find((m) => m.model === 'gemini-4-neon-medium').variance_band === 'low' && ['moderate', 'high'].includes(last.models.find((m) => m.model === 'gpt-6-luna').variance_band)),
          say('On lossy-dna, Hydrogen and Neon give tight baselines (low variance). Luna is noisier, so a gain measured on Luna needs more control runs before it means anything.'),
          stop(),
        ],
      ),
      scene(
        'None of the theories move promql: find out why',
        [
          start('s4', { agent: 'owner' }),
          signIn('rae'),
          user('None of our theories move promql. Find out why.'),
          call('query_run_outcomes', { run_id: 'pql-ctrl-s1', status: 'failed' }),
          expect('HIGH-RES-OUTCOMES', 'Surfaces exact failing test IDs and error tracebacks on promql v1', (_s, last) => last.total_matching === 2 && last.outcomes.some((o) => o.item_id === 'pql_last_over_time_1m' && o.error.includes('spec.md L180'))),
          call('query_run_outcomes', { run_id: 'pql-th098-s1', status: 'failed' }),
          expect('HIGH-RES-OUTCOMES', 'the TH-098 run fails the same two tests as the control, so no theory can move them', (s, last) => { const ctrl = s.runs.find((r) => r.run_id === 'pql-ctrl-s1').outcomes.filter((o) => o.status === 'failed').map((o) => o.item_id).sort().join(); return last.outcomes.map((o) => o.item_id).sort().join() === ctrl; }),
          say('It is the benchmark, not the theories. Two tests fail in every run, control and theory alike: pql_last_over_time_1m, where spec.md L180 says to drop __name__ but Prometheus v3.13.5 keeps it, and pql_count_over_time_1h, a 1h range window mismatch against Prometheus. Nothing can pass them, so nothing can move the score.'),
          stop(),
        ],
        [
          scene(
            'Quarantine promql v1, fix the spec, publish v2 and list what to rerun',
            [
              user('Quarantine v1 and I will fix the spec.'),
              call('set_benchmark_status', { benchmark_id: 'promql', status: 'quarantined', reason: 'spec.md L180 contradicts Prometheus v3.13.5 on last_over_time.' }),
              meanwhile('Rae fixes spec.md L180 in the promql repo on GitHub', () => {}),
              user('The spec is fixed. Publish v2 and tell me what to rerun.'),
              call('create_benchmark_version', { benchmark_id: 'promql', version: 'v2', reason: 'Fixed last_over_time __name__ preservation in spec.md.' }),
              call('list_rerun_candidates', { benchmark_id: 'promql' }),
              expect('BENCH-VERSIONING', 'Lists TH-098 (previously NOISE on flawed v1) as rerun candidate for v2', (_s, last) => last.from_version === 'v1' && last.target_version === 'v2' && last.rerun_candidates.some((c) => c.theory_id === 'TH-098')),
              say('v1 is quarantined and v2 is published. TH-098 looked like noise only because of the broken spec, so it is the one to rerun on v2.'),
              stop(),
            ],
          ),
        ],
      ),

    ],
    '6. Research lead: progress across the field': [
      scene(
        'Which theories help on frontier-spec-ab',
        [
          start('s1c', { agent: 'analyst' }),
          user('Which theories actually help on frontier-spec-ab?'),
          call('top_theories', { model: 'gemini-4-hydrogen-medium', limit: 5, only_significant: true }),
          expect('CATALOG-TOP-CI90', 'the winners on frontier-spec-ab are TH-093 and TH-104, ranked by their change against the control', (_s, last) => { const fs = last.by_benchmark.find((b) => b.benchmark_id === 'frontier-spec-ab'); return fs.top[0].theory_id === 'TH-093' && fs.top.some((t) => t.theory_id === 'TH-104'); }),
          say('On frontier-spec-ab, TH-093 and TH-104 help, both with a 90% confidence interval that excludes zero.'),
          stop(),
        ],
      ),
      scene(
        'Where TH-097 still needs runs',
        [
          start('s2', { agent: 'researcher' }),
          user('Where does TH-097 still need runs before we can say anything about it?'),
          call('check_theory_confidence', { theory_id: 'TH-097' }),
          expect('CATALOG-TOP-CI90', 'TH-097 has CI90 confidence on lossy-dna and NEEDS_RUNS on frontier-spec-ab and promql', (_s, last) => last.confident_benchmarks[0].benchmark_id === 'lossy-dna' && last.needs_confidence_benchmarks.length === 2),
          say('TH-097 is settled on lossy-dna. It needs more runs on frontier-spec-ab and on promql before its effect there is more than noise.'),
          stop(),
        ],
      ),
    ],
    '7. Collaborating on a question (Forgejo paper dump, shared plan & notable results)': [
      scene(
        '7.1 Discovery & existing evidence: Ana checks what is already known before investing',
        [
          start('ana', { agent: 'ana' }),
          signIn('ana'),
          user("I'm writing specs for our coding agents and someone told me there's a better way than long prose docs. What's the best way to write specs? Has anyone done real research on this?"),
          call('search_questions', { query: 'best way to write specs for coding agents' }),
          expect('QUESTION-DISCOVERY', 'search_questions finds existing open question Q-SPEC linked to frontier-spec-ab before Ana duplicates research', (_s, last) => last.matches.length >= 1 && last.matches[0].question_id === 'Q-SPEC' && last.matches[0].benchmark_ids.includes('frontier-spec-ab')),
          call('question_answer', { question_id: 'Q-SPEC' }),
          expect('QUESTION-DISCOVERY', 'question_answer surfaces current answer summary, supporting evidence (TH-093, TH-104), Forgejo repo URL, and contributors', (_s, last) => last.question_id === 'Q-SPEC' && last.supporting_evidence.some((e) => e.theory_id === 'TH-093') && last.supporting_evidence.some((e) => e.theory_id === 'TH-104') && last.repo_url === 'https://git.theorycraft.gigamind.io/questions/Q-SPEC' && last.contributors.includes('rae')),
          say("Actually, yes — there's a small team already researching this openly on Theorycraft under Q-SPEC (frontier-spec-ab). Here's what their results show so far:\n\n• If you can exhaustively write out every case of your spec up front (e.g., hand-written Gherkin / typed invariants), that currently leads the board — TH-093 beats plain prose by +0.38 pass rate (3 certified runs).\n• When you can't specify everything exhaustively up front, requirements-by-simulation or an interactive Q&A pass like /grill-me is the strongest practical alternative — TH-104 beats plain prose by +0.26 pass rate (3 certified runs).\n\nIf you want, we can contribute to this question — I can pull the team's paper dump, search for other spec techniques they haven't tried yet, and test one against their benchmark."),
          stop(),
        ],
        [
          scene(
            '7.2 Collaborator invests, extends Forgejo paper dump, checks shared plan & posts a Notable Result',
            [
              user("That's super helpful — yeah, let's contribute to Q-SPEC. Pull their paper dump, see what other spec techniques haven't been tried yet, check what the team is already running so we don't duplicate work, and let's test a new approach."),
              call('get_question_repo', { question_id: 'Q-SPEC' }),
              expect('QUESTION-REPO-PAPERS', 'get_question_repo returns the public Forgejo repo URL with OIDC SSO, paper count, index timestamp, and branches', (_s, last) => last.repo_url === 'https://git.theorycraft.gigamind.io/questions/Q-SPEC' && last.sso_provider === SIM_ISS && last.paper_count === 3 && last.branches.includes('main')),
              call('search_question_papers', { question_id: 'Q-SPEC', mode: 'genealogy', seed_paper_ids: ['arxiv:2405.01102'] }),
              expect('QUESTION-REPO-PAPERS', 'genealogy search walks citations from seed paper and shows which papers are already linked to theories vs untested (arxiv:2502.14409)', (_s, last) => last.mode === 'genealogy' && last.papers.some((p) => p.paper_id === 'arxiv:2405.01102' && p.citation_hops === 0 && p.linked_theory_id === 'TH-093') && last.papers.some((p) => p.paper_id === 'arxiv:2502.14409' && p.citation_hops === 1 && p.linked_theory_id === null)),
              call('fetch_paper', { question_id: 'Q-SPEC', paper_id: 'arxiv:2502.14409' }),
              expect('QUESTION-REPO-PAPERS', 'fetch_paper returns full summary, methods, and citation list from the Forgejo paper dump', (_s, last) => last.paper_id === 'arxiv:2502.14409' && last.cites.includes('arxiv:2405.01102') && last.methods.length > 0),
              meanwhile('Ana discovers 2 new non-overlapping papers + 1 already-indexed paper (arxiv:2502.14409) in external search', () => {}),
              call('add_papers_to_dump', {
                question_id: 'Q-SPEC',
                papers: [
                  { paper_id: 'arxiv:2502.14409', title: 'Property-Based Grammar Fuzzing for Spec-Driven Synthesis', arxiv_url: 'https://arxiv.org/abs/2502.14409' },
                  { paper_id: 'arxiv:2503.09910', title: 'Counterexample-Guided Spec Refinement for Code Agents', arxiv_url: 'https://arxiv.org/abs/2503.09910', summary: 'Iteratively refines formal specs using failing fuzzer counterexamples.', methods: 'CEGIS loop over parser grammars.', cites: ['arxiv:2502.14409'] },
                  { paper_id: 'arxiv:2504.11204', title: 'Differential Oracle Testing for LLM-Generated Parsers', arxiv_url: 'https://arxiv.org/abs/2504.11204', summary: 'Cross-checks candidate parsers against differential grammar oracles.', methods: 'Differential property testing.', cites: ['arxiv:2401.08821'] },
                ],
              }),
              expect('QUESTION-REPO-PAPERS', 'add_papers_to_dump deduplicates the 1 overlapping paper, indexes the 2 new papers, and returns a Forgejo commit SHA', (_s, last) => last.added_count === 2 && last.skipped_duplicates.length === 1 && last.skipped_duplicates[0] === 'arxiv:2502.14409' && last.total_papers === 5 && Boolean(last.commit_sha)),
              call('read_experiment_plan', { question_id: 'Q-SPEC' }),
              expect('SHARED-EXPERIMENT-PLAN', 'shared experiment plan shows rae-wave-1 as active (2h ago) and ben-wave-1 as abandoned (52h ago)', (_s, last) => {
                const d = last.nodes.find((n) => n.node_id === 'rae-wave-1');
                const b = last.nodes.find((n) => n.node_id === 'ben-wave-1');
                return d && d.freshness === 'active' && d.contributor === 'rae' && b && b.freshness === 'abandoned' && b.contributor === 'ben';
              }),
              call('update_experiment_step', { question_id: 'Q-SPEC', node_id: 'ben-wave-1', status: 'cancelled' }),
              expect('SHARED-EXPERIMENT-PLAN', 'agency is enforced: Ana cannot cancel Ben\'s abandoned step (not_step_owner)', (s, last) => last.code === 'not_step_owner' && last.details.contributor === 'ben' && s.experimentPlans['Q-SPEC'].nodes.find((n) => n.node_id === 'ben-wave-1').status === 'running'),
              call('amend_experiment_plan', { question_id: 'Q-SPEC', nodes: [{ node_id: 'ana-wave-1', title: 'Grammar-fuzzed invariant counterexamples (TH-305)', remaining: 3 }] }),
              expect('SHARED-EXPERIMENT-PLAN', 'Ana appends her own contributor-tagged wave to the shared plan without disturbing others', (_s, last) => last.ok && last.added_nodes[0].contributor === 'ana' && last.added_nodes[0].node_id === 'ana-wave-1'),
              call('submit_theory', { theory_id: 'TH-305', name: 'Grammar-Fuzzed Invariant Counterexamples', question_id: 'Q-SPEC' }),
              expect('ATTRIBUTION-LEADERBOARD', 'submit_theory records Ana as the immutable owner of TH-305', (s, last) => last.ok && last.owner === 'ana' && s.theories['TH-305'].owner === 'ana'),
              meanwhile('Ana pushes TH-305 experiment code to Forgejo questions/Q-SPEC@f7a29e1 and runs 3 seeds on frontier-spec-ab', () => {}),
              call('submit_run', { run_id: 'ana-305-s1', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-305', code_ref: { repo: 'questions/Q-SPEC', commit: 'f7a29e1' }, tokens: 94000, agent_time_s: 142, outcomes: fsOutcomes() }),
              call('submit_run', { run_id: 'ana-305-s2', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-305', code_ref: { repo: 'questions/Q-SPEC', commit: 'f7a29e1' }, tokens: 96000, agent_time_s: 144, outcomes: fsOutcomes() }),
              call('submit_run', { run_id: 'ana-305-s3', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-305', code_ref: { repo: 'questions/Q-SPEC', commit: 'f7a29e1' }, tokens: 95000, agent_time_s: 143, outcomes: fsOutcomes() }),
              expect('NOTABLE-RESULT-CERT', 'hitting SIGNIFICANT_GAIN while uncertified flags notable_result and prepares benchmark.notable_result for benchmark owner rae', (_s, last) => last.notable_result === true && last.badge === 'Notable Result' && last.notable_event.benchmark_owner === 'rae'),
              push('benchmark.notable_result', { benchmark_id: 'frontier-spec-ab', benchmark_owner: 'rae', theory_id: 'TH-305', theory_owner: 'ana', delta: 0.375 }),
              expect('NOTABLE-RESULT-CERT', 'server emits benchmark.notable_result on the SSE feed for benchmark owner rae', (_s, _l, _t, _h, p) => Boolean(p)),
              call('question_leaderboard', { question_id: 'Q-SPEC', benchmark_id: 'frontier-spec-ab' }),
              expect('NOTABLE-RESULT-CERT', 'Q-SPEC leaderboard surfaces TH-305 with notable_result: true, badge Notable Result, and theory_owner ana while uncertified', (_s, last) => last.rankings.some((r) => r.theory_id === 'TH-305' && r.verdict === 'SIGNIFICANT_GAIN' && r.certified_runs === 0 && r.notable_result === true && r.badge === 'Notable Result' && r.theory_owner === 'ana')),
              say("Done! I indexed 2 new papers into Q-SPEC's Forgejo dump (1 duplicate skipped), appended your wave ana-wave-1 to the shared plan alongside Rae's active wave and Ben's abandoned wave (which stayed untouched), and submitted TH-305 with 3 runs from questions/Q-SPEC@f7a29e1. TH-305 hit SIGNIFICANT_GAIN (+0.375) and now carries a Notable Result badge on Q-SPEC; Rae has been notified as benchmark owner."),
              stop(),
            ],
          ),
        ],
      ),
      scene(
        '7.3 Benchmark owner notified, reproduces & certifies',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          user('Check my benchmarks for any notable results waiting on certification.'),
          call('list_notable_results', { owned_only: true }),
          expect('NOTABLE-RESULT-CERT', 'list_notable_results(owned_only: true) surfaces Ana\'s uncertified TH-300 Notable Result on rae\'s frontier-spec-ab', (_s, last) => last.owned_only === true && last.notable_results.some((n) => n.theory_id === 'TH-300' && n.theory_owner === 'ana' && n.benchmark_id === 'frontier-spec-ab' && n.benchmark_owner === 'rae' && n.badge === 'Notable Result')),
          say("Ana's theory TH-300 (Chain-of-verification) posted a Notable Result on your benchmark frontier-spec-ab (+0.375 pass rate across 2 uncertified runs at ana/th-300@b4d1e5f) — I'd like to inspect her commit and reproduce it to certify."),
          user("Go ahead: inspect her commit, run a reproduction, and if it matches, certify her runs and mine."),
          meanwhile('Rae inspects ana/th-300@b4d1e5f and runs an independent reproduction', () => {}),
          call('submit_run', { run_id: 'rae-300-r1', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-300', code_ref: { repo: 'ana/th-300', commit: 'b4d1e5f' }, tokens: 93000, agent_time_s: 139, outcomes: fsOutcomes() }),
          expect('ATTRIBUTION-LEADERBOARD', 'rae\'s rerun is labelled reproduced_by: rae while ana remains immutable owner of TH-300', (s, last) => last.reproduced_by === 'rae' && last.theory_owner === 'ana' && s.theories['TH-300'].owner === 'ana'),
          call('certify_run', { run_id: 'ana-1', note: 'reproduced as rae-300-r1' }),
          call('certify_run', { run_id: 'ana-2', note: 'reproduced as rae-300-r1' }),
          call('certify_run', { run_id: 'rae-300-r1', note: 'independent reproduction of b4d1e5f' }),
          call('question_leaderboard', { question_id: 'Q-SPEC', benchmark_id: 'frontier-spec-ab', certified_only: true }),
          expect('NOTABLE-RESULT-CERT', 'once certified, TH-300 ranks in certified_only view with 3 certified runs, reproduced_by rae, and notable_result clears', (_s, last) => last.rankings.some((r) => r.theory_id === 'TH-300' && r.certified_runs === 3 && r.notable_result === false && r.reproduced_by.includes('rae'))),
          call('contributor_leaderboard', { question_id: 'Q-SPEC' }),
          expect('ATTRIBUTION-LEADERBOARD', 'contributor_leaderboard credits ana for winning_theories_owned & certified_wins and rae for reproductions_contributed', (_s, last) => {
            const ana = last.contributors.find((c) => c.contributor === 'ana');
            const rae = last.contributors.find((c) => c.contributor === 'rae');
            return ana && ana.winning_theories_owned >= 1 && ana.certified_wins >= 1 && rae && rae.reproductions_contributed >= 1;
          }),
          say("Your reproduction matched Ana's runs, so all three runs of TH-300 are now certified on frontier-spec-ab. On Q-SPEC's contributor leaderboard, Ana is credited as the owner of the certified winning theory TH-300, and you are credited as its reproducer."),
          stop(),
        ],
      ),
    ],
  },
});
