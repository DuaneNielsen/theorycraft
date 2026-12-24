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
//   7. Benchmark build manager (worlds 8 to 10, NEW, not on the server yet): a build per benchmark, seven linear
//      steps against a minimum standard, review queues a person or an agent works, and a build that always says
//      whether an agent is working, it is the owner's turn, or no agent is there
//
// Tool docs quote the server's own tool descriptions (src/v2/handlers.rs). The tools under the
// 'benchmark build manager' heading are proposed: the server does not have them yet, and their docs are the
// descriptions they are meant to ship with.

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
  // A scorer plugin the sim has no formula for (an owner's own plugin) is scored like the Jeffreys bits scorer.
  const fn = SCORER_FNS[scorerId] || SCORER_FNS.jeffreys_net_bits;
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
const SCORER_BOUNDS = { jeffreys_net_bits: { floor_kind: 'data_dependent', floor: null, ceiling: null }, theories_extracted: { floor_kind: 'data_dependent', floor: null, ceiling: null }, lit_discovery_eval: { floor_kind: 'fixed', floor: 0, ceiling: 1 }, bpb_weighted_eval: { floor_kind: 'fixed', floor: 2, ceiling: 0 }, speedup_eval: { floor_kind: 'none', floor: null, ceiling: null }, overall_pass_rate: { floor_kind: 'fixed', floor: 0, ceiling: 1 }, oracle_pass_rate: { floor_kind: 'fixed', floor: 0, ceiling: 1 }, recall_gold: { floor_kind: 'fixed', floor: 0, ceiling: 1 }, hidden_s_test: { floor_kind: 'fixed', floor: 0, ceiling: 1 }, log_gap_score: { floor_kind: 'fixed', floor: 0, ceiling: 1 } };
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
// The sim cannot look inside a real repo. It lists the commits its stories name. For the repos of the benchmarks being
// built, where an agent works in a checkout, it also takes any well-formed commit id as pushed, so the agent can cite
// the commit it just made.
const WORKING_REPOS = ['rae/promql-fix', 'rae/lit-review'];
const isCommitId = (c) => typeof c === 'string' && /^[0-9a-f]{7,40}$/.test(c);
function onGitHub(s, repo, commit) {
  if (!s.github) return true;
  const commits = s.github[repo];
  if (Boolean(commits) && (!commit || commits.includes(commit) || (WORKING_REPOS.includes(repo) && isCommitId(commit)))) return true;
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
  // Benchmark builds (new): one per benchmark, plus the clock they read (minutes since midnight; 642 is 10:42).
  s.builds = {};
  s.judgeSamples = {};
  s.pluginMeta = {};
  s.now = 642;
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


// ---- Benchmark build manager ---------------------------------------------------------------------
// NEW, not on the server yet. A build per benchmark tracks its construction, in seven linear steps, against a
// named minimum standard (mvb-v1). It reads everything it can from the ledger as it is today (the benchmark's
// class, scorers, control type, engine, delta_min, code_ref and its CONTROL runs) through the existing tools;
// only the build_* tools, the review queues and report_run_progress are additions.

const MIN_CONTROLS = 10; // stochastic CONTROL batch, as in the benchmark-calibration skill
const BAND = [0.2, 0.75]; // CONTROL operating band, as in the benchmark-calibration skill
const MIN_JUDGE_LABELS = 30; // OPEN: no published floor; reported sets run 39 to 200. No minimum agreement yet.
const MIN_MOVABLE = 0.5; // OPEN: share of items the baseline passes sometimes but not always
const QUIET_AFTER = 10; // OPEN: minutes without a call before an agent counts as gone quiet
const GENERALITY = ['distribution', 'task', 'domain', 'general'];
const ENGINES = ['welch_t', 'hodges_lehmann', 'cluster_bootstrap', 'hodges_lehmann_1sample', 'cluster_bootstrap_1sample'];
const r3 = (x) => Math.round(x * 1000) / 1000;
const fmt = (m) => String(Math.floor(m / 60)).padStart(2, '0') + ':' + String(m % 60).padStart(2, '0');
const has = (v) => v !== undefined && v !== null && String(v).trim() !== '';

const runsOn = (s, b) => s.runs.filter((r) => r.benchmark_id === b.benchmark_id && r.benchmark_rev === b.benchmark_rev && r.arm === 'CONTROL' && r.model === pilotModel(s, b));
const bItems = (b) => b.items || [];
const pilotModel = (s, b) => ((s.builds || {})[b.benchmark_id] || {}).pilot_model || null;
const controlsOf = (s, b) => runsOn(s, b).filter((r) => r.status === 'ok');
const passed = (run, id) => run.outcomes.some((o) => o.item_id === id && o.status === 'passed');

function controlProfile(s, b) {
  const ctrl = controlsOf(s, b);
  const ids = bItems(b).map((i) => i.item_id);
  const fracs = ctrl.map((r) => r.outcomes.filter((o) => o.status === 'passed').length / Math.max(1, r.outcomes.length));
  const mean = fracs.length ? r3(fracs.reduce((a, x) => a + x, 0) / fracs.length) : null;
  const enough = ctrl.length >= MIN_CONTROLS;
  const dead = enough ? ids.filter((id) => ctrl.every((r) => !passed(r, id))) : [];
  const movable = enough ? ids.filter((id) => ctrl.some((r) => passed(r, id)) && ctrl.some((r) => !passed(r, id))) : [];
  return { n: ctrl.length, mean, dead, movable };
}

function kappa(pairs) {
  const n = pairs.length;
  if (!n) return null;
  const agree = pairs.filter((p) => p.a === p.b).length / n;
  const pa = pairs.filter((p) => p.a === 'pass').length / n;
  const pb = pairs.filter((p) => p.b === 'pass').length / n;
  const chance = pa * pb + (1 - pa) * (1 - pb);
  return chance === 1 ? 1 : r3((agree - chance) / (1 - chance));
}

// Review queues. entries() lists what there is to review on the current version.
const QUEUES = {
  item_review: {
    criterion: 'ITEM-REVIEW', verdicts: ['fair', 'unfair'], needsNote: ['unfair'],
    entries: (_s, b) => bItems(b).map((i) => ({ entry_id: i.item_id, split: i.split })),
  },
  pilot_audit: {
    criterion: 'PILOT-AUDIT', verdicts: ['outcome_right', 'grader_error', 'infra_error'], needsNote: ['grader_error', 'infra_error'],
    entries: (s, b) => {
      const run = controlsOf(s, b)[0];
      return run ? run.outcomes.map((o) => ({ entry_id: run.run_id + '/' + o.item_id, run_id: run.run_id, item_id: o.item_id, outcome: o.status, ...(run.code_ref ? { transcript: run.code_ref.repo + '@' + run.code_ref.commit + ': logs/pilot/' + run.run_id + '/' + o.item_id + '.md' } : {}) })) : [];
    },
  },
  dead_items: {
    criterion: 'DEAD-ITEMS', verdicts: ['hard_but_valid', 'broken'], needsNote: ['hard_but_valid', 'broken'],
    entries: (s, b) => controlProfile(s, b).dead.map((id) => ({ entry_id: id })),
  },
  judge_labels: {
    criterion: 'JUDGE-LABELS', verdicts: ['pass', 'fail', 'cant_tell'], needsNote: [],
    entries: (s, b) => ((s.judgeSamples || {})[b.benchmark_id] || []).map((x) => ({ entry_id: x.entry_id, task: JUDGE_TASK, rubric: JUDGE_RUBRIC, output: x.output })),
  },
};
const reviewsOn = (build, b, queue) => Object.fromEntries(Object.entries(build.reviews[queue] || {}).filter(([, r]) => r.benchmark_rev === b.benchmark_rev));
const byKind = (reviews) => ({ human: Object.values(reviews).filter((r) => r.by_kind === 'human').length, agent: Object.values(reviews).filter((r) => r.by_kind === 'agent').length });

function queueState(s, b, build, queue) {
  const entries = QUEUES[queue].entries(s, b);
  const reviews = reviewsOn(build, b, queue);
  const open = entries.filter((e) => !reviews[e.entry_id]).map((e) => e.entry_id);
  const withVerdict = (v) => entries.filter((e) => reviews[e.entry_id] && reviews[e.entry_id].verdict === v).map((e) => e.entry_id);
  return { entries, reviews, open, withVerdict, observed: { reviewed: entries.length - open.length, total: entries.length, by_kind: byKind(reviews) } };
}

function judgePairs(s, b, build) {
  const reviews = reviewsOn(build, b, 'judge_labels');
  return ((s.judgeSamples || {})[b.benchmark_id] || []).filter((x) => reviews[x.entry_id] && reviews[x.entry_id].verdict !== 'cant_tell').map((x) => ({ id: x.entry_id, a: x.judge_verdict, b: reviews[x.entry_id].verdict }));
}

const STANDARD = {
  id: 'mvb-v1',
  steps: [
    { step: 'writeup', title: 'Write-up' },
    { step: 'scoring', title: 'Scoring setup' },
    { step: 'tasks', title: 'Tasks' },
    { step: 'grader', title: 'Grader' },
    { step: 'pilot', title: 'Pilot runs' },
    { step: 'review', title: 'Review' },
    { step: 'sensitivity', title: 'Sensitivity' },
  ],
  criteria: [
    {
      id: 'CONSTRUCT', stage: 'writeup', kind: 'attested', who: 'builder', source: 'BetterBench design criteria; Wallach 2025; Kapoor 2024',
      title: 'The capability under test is defined, with exclusions, the claimed generality and how a score may be read, and the owner has accepted it',
      fields: ['definition', 'exclusions', 'claimed_generality', 'interpretation', 'ref'],
      check: (e) => (GENERALITY.includes(e.claimed_generality) ? null : 'claimed_generality must be one of ' + GENERALITY.join(', ')),
    },
    {
      id: 'SCORING-SETUP', stage: 'scoring', kind: 'observed', who: 'owner', source: 'BetterBench metric criteria; configure-benchmark skill',
      title: 'The official scorer fits the measurement type and declares its bounds, the control type is set, and the model the pilot runs on is chosen',
      observe: (s, b) => {
        const sc = (b.scorers || []).find((x) => x.scorer_id === b.official_scorer);
        const builtIn = SCORER_PLUGINS.includes(b.official_scorer);
        const gaps = [];
        if (!b.measurement_class) gaps.push('measurement type is not set');
        if (!b.official_scorer) gaps.push('official scorer is not set');
        else if (builtIn && !(MEASUREMENT_CLASSES[b.measurement_class] || []).includes(b.official_scorer)) gaps.push('scorer ' + b.official_scorer + ' does not fit ' + b.measurement_class);
        else if (!sc || !sc.floor_kind || sc.floor_kind === 'none') gaps.push('scorer ' + b.official_scorer + ' declares no floor and ceiling');
        if (!b.control_type) gaps.push('control_type is not set');
        if (!pilotModel(s, b)) gaps.push('the pilot model is not chosen');
        return { met: !gaps.length, observed: { measurement_class: b.measurement_class, official_scorer: b.official_scorer, scorer_bounds: sc ? { floor_kind: sc.floor_kind, floor: sc.floor, ceiling: sc.ceiling } : null, control_type: b.control_type, pilot_model: pilotModel(s, b) }, why: gaps.join('; ') || null };
      },
    },
    {
      id: 'REFERENCE-SOLUTIONS', stage: 'tasks', kind: 'measured', who: 'builder', revScoped: true, source: 'ABC T.9; Anthropic 2026',
      title: 'Every item has a sealed reference solution that passes its grader',
      fields: ['solutions_written', 'items_with_reference', 'ref'],
      partFields: [['solutions_written'], ['items_with_reference']],
      check: (e, b) => (!bItems(b).length ? 'the benchmark has no items yet' : has(e.solutions_written) && Number(e.solutions_written) !== bItems(b).length ? e.solutions_written + ' of ' + bItems(b).length + ' items have a reference solution written' : has(e.items_with_reference) && Number(e.items_with_reference) !== bItems(b).length ? e.items_with_reference + ' of ' + bItems(b).length + ' items have a passing reference solution' : null),
    },
    {
      id: 'ISOLATION', stage: 'tasks', kind: 'attested', who: 'builder', revScoped: true, source: 'ABC T.5; BenchJack 2026',
      title: 'Ground truth and tests are unreachable from the agent sandbox, and grading reads nothing the agent could forge',
      fields: ['how_checked', 'ref'],
    },
    {
      id: 'HOLDOUT', stage: 'tasks', kind: 'observed', who: 'builder', source: 'Kapoor 2024; Bean 2025',
      title: 'A hidden split exists and is what the score is computed on',
      observe: (_s, b) => {
        const hidden = bItems(b).filter((i) => i.split === 'hidden').length;
        return { met: hidden > 0, observed: { hidden_items: hidden, items: bItems(b).length }, why: hidden ? null : 'no item is labelled split=hidden' };
      },
    },
    {
      id: 'RELEASE-PIN', stage: 'tasks', kind: 'observed', who: 'builder', source: 'BetterBench; Benchmarks as Software 2026',
      title: 'The version is pinned to a repo commit and has a named owner',
      observe: (_s, b) => {
        const ok = !!(b.code_ref && b.code_ref.commit && b.owner);
        return { met: ok, observed: { benchmark_rev: b.benchmark_rev, code_ref: b.code_ref || null, owner: b.owner }, why: ok ? null : 'no repo commit or owner on ' + b.benchmark_rev };
      },
    },
    {
      id: 'ITEM-REVIEW', stage: 'tasks', kind: 'review', queue: 'item_review', who: 'builder', source: 'SWE-bench Verified 2024',
      title: 'Every item was reviewed for underspecification and for tests that reject valid solutions',
      observe: (s, b, build) => {
        const q = queueState(s, b, build, 'item_review');
        const unfair = q.withVerdict('unfair');
        const why = unfair.length ? 'unfair items still in this version: ' + unfair.join(', ') : q.open.length || !q.entries.length ? q.observed.reviewed + ' of ' + q.observed.total + ' items reviewed' : null;
        return { met: !why, observed: q.observed, why };
      },
    },
    {
      id: 'GRADER-CONTROLS', stage: 'grader', kind: 'measured', who: 'builder', revScoped: true, source: 'ABC R.13; Who Grades the Agent 2026',
      title: 'Grader controls: the reference solution passes, a do-nothing agent fails, a valid alternative passes, a lazy patch fails',
      fields: ['oracle_pass_rate', 'noop_pass_rate', 'valid_alternative_pass_rate', 'lazy_patch_pass_rate', 'ref'],
      partFields: [['oracle_pass_rate'], ['noop_pass_rate'], ['valid_alternative_pass_rate'], ['lazy_patch_pass_rate']],
      check: (e) => {
        const bad = [];
        if (has(e.oracle_pass_rate) && Number(e.oracle_pass_rate) !== 1) bad.push('reference solution scores ' + e.oracle_pass_rate + ', must be 1');
        if (has(e.noop_pass_rate) && Number(e.noop_pass_rate) !== 0) bad.push('do-nothing agent scores ' + e.noop_pass_rate + ', must be 0');
        if (has(e.valid_alternative_pass_rate) && Number(e.valid_alternative_pass_rate) !== 1) bad.push('valid alternative scores ' + e.valid_alternative_pass_rate + ', must be 1');
        if (has(e.lazy_patch_pass_rate) && Number(e.lazy_patch_pass_rate) !== 0) bad.push('lazy patch scores ' + e.lazy_patch_pass_rate + ', must be 0');
        return bad.length ? bad.join('; ') : null;
      },
    },
    {
      id: 'CONTROL-N', stage: 'pilot', kind: 'observed', who: 'ledger', source: 'Miller 2024; All the Noises 2025',
      title: 'Enough baseline CONTROL runs to estimate run-to-run noise',
      observe: (s, b) => {
        const n = controlProfile(s, b).n;
        const running = runsOn(s, b).filter((r) => r.status === 'running').map((r) => ({ run_id: r.run_id, phase: r.phase, items_done: r.items_done, items_total: bItems(b).length, passed_so_far: r.partial.filter((o) => o.status === 'passed').length, last_update: fmt(r.last_update), stalled: s.now - r.last_update > QUIET_AFTER }));
        return { met: n >= MIN_CONTROLS, observed: { controls: n, needed: MIN_CONTROLS, pilot_model: pilotModel(s, b), running }, why: n >= MIN_CONTROLS ? null : n + ' of ' + MIN_CONTROLS + ' CONTROL runs on ' + b.benchmark_rev };
      },
    },
    {
      id: 'HEADROOM', stage: 'pilot', kind: 'observed', who: 'ledger', source: 'BetterBench; benchmark-calibration skill',
      title: 'CONTROL sits inside the operating band, with room to measure a gain and a harm',
      observe: (s, b) => {
        const p = controlProfile(s, b);
        if (!p.n) return { met: false, observed: { controls: 0 }, why: 'no CONTROL runs on ' + b.benchmark_rev };
        const inBand = p.mean >= BAND[0] && p.mean <= BAND[1];
        return { met: inBand, observed: { control_mean: p.mean, band: BAND }, why: inBand ? null : 'CONTROL mean ' + p.mean + ' is outside ' + BAND.join('-') };
      },
    },
    {
      id: 'PILOT-AUDIT', stage: 'review', kind: 'review', queue: 'pilot_audit', who: 'reviewer', source: 'HAL 2025; ABC T.10; Unearned Passes 2026',
      title: 'Check the grader: every outcome of one full baseline run was read and judged right, a grader error or an infrastructure error',
      observe: (s, b, build) => {
        const q = queueState(s, b, build, 'pilot_audit');
        if (!q.entries.length) return { met: false, observed: q.observed, why: 'no baseline run to audit yet' };
        const grader = q.withVerdict('grader_error');
        const why = grader.length ? grader.length + ' outcome' + (grader.length === 1 ? ' was a grader error' : 's were grader errors') + ' (' + grader.join(', ') + '): fix the grader and publish a version' : q.open.length ? q.observed.reviewed + ' of ' + q.observed.total + ' outcomes reviewed' : null;
        return { met: !why, observed: { ...q.observed, grader_right: q.withVerdict('outcome_right').length, grader_errors: grader, infra_errors: q.withVerdict('infra_error') }, why };
      },
    },
    {
      id: 'DEAD-ITEMS', stage: 'review', kind: 'review', queue: 'dead_items', who: 'reviewer', source: 'Anthropic 2026; Fluid Benchmarking 2025',
      title: 'Never-passed items: an item no CONTROL run passes is treated as broken until someone says otherwise',
      observe: (s, b, build) => {
        const p = controlProfile(s, b);
        if (p.n < MIN_CONTROLS) return { met: false, observed: { controls: p.n }, why: 'needs ' + MIN_CONTROLS + ' CONTROL runs to tell a hard item from a broken one' };
        const q = queueState(s, b, build, 'dead_items');
        const broken = q.withVerdict('broken');
        const why = q.open.length ? 'untriaged: ' + q.open.join(', ') : broken.length ? 'broken items still in this version: ' + broken.join(', ') : null;
        return { met: !why, observed: { ...q.observed, never_passed: p.dead, untriaged: q.open }, why };
      },
    },
    {
      id: 'JUDGE-LABELS', stage: 'review', kind: 'review', queue: 'judge_labels', who: 'owner', source: 'ABC O.c.1; Guerdan 2025',
      title: 'Check the judge: sampled outputs are labelled blind and the ledger scores the judge against the labels',
      applies: (b) => b.measurement_class === 'judge_rubric',
      observe: (s, b, build) => {
        const q = queueState(s, b, build, 'judge_labels');
        const pairs = judgePairs(s, b, build);
        const enough = pairs.length >= MIN_JUDGE_LABELS;
        const skipped = q.withVerdict('cant_tell').length;
        // Agreement is withheld until the labelling is finished, so early results cannot sway later labels.
        const result = enough ? { agree: pairs.filter((p) => p.a === p.b).length, kappa: kappa(pairs), disagreements: pairs.filter((p) => p.a !== p.b).map((p) => p.id) } : { agree: null, kappa: null, disagreements: null };
        return { met: enough, observed: { ...q.observed, labelled: pairs.length, needed: MIN_JUDGE_LABELS, skipped, ...result }, why: enough ? null : pairs.length + ' of ' + MIN_JUDGE_LABELS + ' outputs labelled' };
      },
    },
    {
      id: 'ITEM-SPREAD', stage: 'sensitivity', kind: 'observed', who: 'ledger', source: 'Efficient Benchmarking of Agents 2026; item-level releases 2026',
      title: 'Enough items can move: the baseline passes them sometimes but not always',
      observe: (s, b) => {
        const p = controlProfile(s, b);
        if (p.n < MIN_CONTROLS) return { met: false, observed: { controls: p.n }, why: 'needs ' + MIN_CONTROLS + ' CONTROL runs' };
        const share = r3(p.movable.length / Math.max(1, bItems(b).length));
        return { met: share >= MIN_MOVABLE, observed: { movable_items: p.movable.length, items: bItems(b).length, share }, why: share >= MIN_MOVABLE ? null : 'only ' + p.movable.length + ' of ' + bItems(b).length + ' items can move' };
      },
    },
    {
      id: 'ENGINE', stage: 'sensitivity', kind: 'observed', who: 'owner', source: 'Miller 2024; benchmark-calibration skill',
      title: 'The inference engine is chosen by the owner after seeing the pilot distribution (the ledger default, welch_t, does not count until it is confirmed)',
      observe: (_s, b) => ({ met: !!b.inference_engine_chosen, observed: { inference_engine: b.inference_engine || 'welch_t', chosen_by_owner: !!b.inference_engine_chosen }, why: b.inference_engine_chosen ? null : 'inference_engine is still the default; the owner has not chosen it' }),
    },
    {
      id: 'DELTA-MIN', stage: 'sensitivity', kind: 'observed', who: 'owner', source: 'Miller 2024; Bean 2025',
      title: 'The smallest effect worth detecting is pre-registered before any scored wave',
      observe: (_s, b) => ({ met: b.delta_min != null, observed: { delta_min: b.delta_min }, why: b.delta_min != null ? null : 'delta_min is not set' }),
    },
  ],
};
const criterion = (id) => STANDARD.criteria.find((c) => c.id === id);
const EARLY = ['writeup', 'scoring', 'tasks', 'grader'];
const stepNo = (step) => STANDARD.steps.findIndex((x) => x.step === step) + 1;

function evaluate(s, b, build) {
  return STANDARD.criteria.map((c) => {
    const row = { criterion_id: c.id, stage: c.stage, kind: c.kind, title: c.title, source: c.source };
    if (c.queue) row.queue = c.queue;
    if (c.applies && !c.applies(b)) return { ...row, status: 'n/a', why: 'does not apply to this measurement type' };
    const waiver = build.waivers[c.id];
    if (waiver) return { ...row, status: 'waived', waived_by: waiver.by, why: waiver.reason };
    if (c.observe) {
      const o = c.observe(s, b, build);
      return { ...row, status: o.met ? 'met' : 'unmet', observed: o.observed, why: o.why };
    }
    const ev = build.evidence[c.id];
    if (!ev) return { ...row, status: 'unmet', why: 'no evidence recorded', needs: c.fields };
    if (c.revScoped && ev.benchmark_rev !== b.benchmark_rev) return { ...row, status: 'stale', why: 'evidence is for ' + ev.benchmark_rev + ', the benchmark is at ' + b.benchmark_rev, evidence: ev };
    if (c.id === 'CONSTRUCT' && !build.writeup.accepted) return { ...row, status: 'unmet', why: build.writeup.pending ? 'the owner asked for a change' : 'the draft awaits the owner', evidence: ev };
    return { ...row, status: 'met', evidence: ev };
  });
}

const blocks = (r) => r.status === 'unmet' || r.status === 'stale';
// Evidence recorded so far for a check that is filled in a part at a time, on the current version only.
const partialOf = (build, b, id) => { const p = (build.partial || {})[id]; if (!p || p.benchmark_rev !== b.benchmark_rev) return {}; const { benchmark_rev, ...rest } = p; return rest; };

function readiness(rows) {
  const blocking = rows.filter(blocks);
  const level = !blocking.length ? 'scored_ready' : blocking.some((r) => EARLY.includes(r.stage)) ? 'draft' : 'pilot_ready';
  return {
    readiness: level,
    waived: rows.filter((r) => r.status === 'waived').map((r) => r.criterion_id),
    blocking: blocking.map((r) => r.criterion_id),
    next: blocking.length ? { criterion_id: blocking[0].criterion_id, step: blocking[0].stage, why: blocking[0].why } : null,
  };
}

// The one box under the tracker: agent working, your turn, or no agent.
function turnOf(s, b, build, rows) {
  const r = rows.find(blocks);
  if (!r) return { state: 'done', text: 'All seven steps are done.' };
  const c = criterion(r.criterion_id);
  let turn = c.who === 'owner' ? 'you' : c.who === 'reviewer' ? (build.handed[c.queue] ? 'agent' : 'you') : 'agent';
  let action = r.why;
  if (c.id === 'CONSTRUCT') {
    if (build.writeup.pending) action = 'Apply the owner\'s change: ' + build.writeup.pending.text;
    else if (build.evidence.CONSTRUCT) { turn = 'you'; action = 'Read the draft write-up: ask for a change, or accept it.'; }
    else action = 'Draft the write-up from the repo.';
  }
  const base = { step: r.stage, step_no: stepNo(r.stage), criterion_id: c.id };
  if (turn === 'you') return { state: 'your_turn', ...base, action, can_hand_to_agent: c.who === 'reviewer' };
  const resume = 'Resume the Theorycraft benchmark build for ' + b.benchmark_id + ': read the build and carry on from step ' + base.step_no + '.';
  if (build.signed_out) return { state: 'no_agent', reason: 'signed_out', ...base, since: fmt(build.signed_out.at), refused_calls: build.signed_out.refused, paste: resume };
  if (!build.agent) return { state: 'no_agent', reason: 'never', ...base, paste: 'Work on the Theorycraft benchmark build for ' + b.benchmark_id + ': read the build and do the next step.' };
  if (s.now - build.agent.last_seen > QUIET_AFTER) return { state: 'no_agent', reason: 'quiet', ...base, last_seen: fmt(build.agent.last_seen), was_doing: build.agent.note, paste: resume };
  return { state: 'agent_working', ...base, by: build.agent.by, since: fmt(build.agent.since), note: build.agent.note, doing: action };
}

// Any call an agent makes on a build is its heartbeat. Calls the app makes for a person (as: human) are not.
function touch(s, b, a, ctx) {
  const build = (s.builds || {})[b.benchmark_id];
  if (!build || (a && a.as === 'human')) return;
  const fresh = !build.agent || build.signed_out || s.now - build.agent.last_seen > QUIET_AFTER;
  build.agent = { by: me(s, ctx), since: fresh ? s.now : build.agent.since, last_seen: s.now, note: fresh ? '' : build.agent.note };
  build.signed_out = null;
}

// ---- experiment tracker (src/planner.rs) -------------------------------------------------------------------------
// One typed plan per question: steps with dependencies, run targets on the steps that need runs, and decisions that
// block a step until a person answers. Progress is never typed in: every read joins the targets against runs and gates.
const PLAN_PLAYBOOKS = ['standard-research-loop-v1', 'calibration-only', 'wave-only', 'custom'];
const RUN_BEARING = ['calibration', 'scored_wave', 'smoke'];
const planOf = (s, qid) => (s.plans || {})[qid];
function waveSteps(wave) {
  const p = wave.toUpperCase();
  return [
    [p + '-LIT', 'lit_discovery', wave + ': Literature discovery & prior art', 'Harvest primary papers with verified IDs/citations and identify candidate mechanisms and failure modes.'],
    [p + '-THEORIES', 'theory_gen', wave + ': Register competing theories & scope', 'Submit competing theories via submit_theory(question_id=...) with falsifiable hypotheses, scope, and a compute-matched BoN-k baseline when spending >= 1.5x CONTROL.'],
    [p + '-PREREG', 'prereg', wave + ': Pre-register arms, N, delta_min, gates & stop rules', 'Freeze PREREG.md before any scored run: arms, benchmarks, benchmark_rev, model, N from n_req, delta_min, inference engine, hard smoke/canary gates, and explicit stop rules.'],
    [p + '-PREP', 'prep', wave + ': Prep harness, sandbox & parity review', 'Prepare runner, arms, sandbox isolation, and confirm arm parity and zero ground-truth leakage before smoke.'],
    [p + '-SMOKE', 'smoke', wave + ': Smoke & canary runs (N=1/arm) + record gates', 'Run N=1 interleaved per arm (stage=smoke) and canary for any tool_mediated theory. Record passing gates via record_gate before advancing.'],
    [p + '-PILOT-GATE', 'pilot_gate', wave + ': Pilot / launch gate & CONTROL band check', 'Verify clean smoke/canary gates, measured per-run tokens/cost, and CONTROL operating band (20-75%). Raise a plan_decision for launch approval or amend to recalibrate.'],
    [p + '-BATCH', 'scored_wave', wave + ': Scored interleaved wave (N={n}/arm)', 'Run interleaved CONTROL and treatment arms to target N with code_ref, tags.question, tags.instrument, tags.task_subset, and tags.stage=scored.'],
    [p + '-ANALYSE', 'analysis', wave + ': Analysis, pooled lift & cost multiple', 'Inspect question_pooled_lift, theory_rule_advice, confidence, and median cost multiple vs CONTROL (plus BoN-k when >= 1.5x spend).'],
    [p + '-WRITEUP', 'verdict', wave + ': Write-up & theory logs', 'Write RESULTS.md, update question doc & theory cards, and attach theory_logs citing exact run_ids.'],
  ];
}
function buildPlan(q, a, who) {
  const qid = q.question_id, playbook = a.playbook || 'standard-research-loop-v1';
  const benches = (a.benchmarks && a.benchmarks.length ? a.benchmarks : q.benchmark_ids) || [];
  const model = a.model || (q.baseline && q.baseline.model) || null;
  const wave = a.wave || qid.toLowerCase() + 'w1';
  const arms = a.arms && a.arms.length ? a.arms : ['CONTROL'];
  const n = Number(a.n || 3), calibN = Number(a.calibration_n || 10);
  const nodes = [], edges = [], targets = [];
  const node = (node_id, kind, title, instructions, w, spec = {}) => nodes.push({ node_id, wave: w, kind, title, instructions, status: 'pending', spec, outcome: null, outcome_note: null, evidence: null, completed_by: null, contributor: who, last_activity_at: SIM_NOW_ISO });
  const target = (node_id, bench, arm, stage, target_n, smokeGate) => targets.push({ target_id: node_id + '-' + (bench + '-' + arm + '-' + model).replace(/[\/ :]/g, '_'), node_id, benchmark_id: bench, model, arm, theory_id: arm === 'CONTROL' ? null : (a.arm_theories || {})[arm] || arm, stage, task_subset: a.task_subset || 'all', target_n, requires_smoke_gate: smokeGate, requires_canary_gate: false });
  if (playbook === 'standard-research-loop-v1' || playbook === 'calibration-only') {
    node(qid + '-FRAME', 'frame', qid + ': Question framing & baseline model', 'Confirm one explicit baseline_model on the question and link target benchmarks. Model changes are competing theories, never mixed into CONTROL.', null, { baseline_model: model });
    node(qid + '-CALIB', 'calibration', qid + ': Benchmark calibration (CONTROL 20-75% band)', 'Run 10-20 CONTROL runs on baseline_model (or 1 deterministic) using the agent out of the box in its native harness (full default toolset + simple naive prompt). Verify the 20-75% operating band, calibrate the inference engine and delta_min, and record calibration evidence.', null, { control_band: [0.2, 0.75], calibration_n: calibN });
    edges.push({ from_node_id: qid + '-FRAME', to_node_id: qid + '-CALIB', edge_kind: 'blocks' });
    if (model) for (const b of benches) target(qid + '-CALIB', b, 'CONTROL', 'scored', calibN, false);
  }
  if (playbook === 'standard-research-loop-v1' || playbook === 'wave-only') {
    const steps = waveSteps(wave);
    if (nodes.length) edges.push({ from_node_id: qid + '-CALIB', to_node_id: steps[0][0], edge_kind: 'blocks' });
    steps.forEach(([id, kind, title, instructions], i) => {
      node(id, kind, title.replace('{n}', n), instructions, wave, kind === 'scored_wave' || kind === 'prereg' ? { n, arms, benchmarks: benches } : kind === 'smoke' ? { n: 1 } : kind === 'pilot_gate' ? { control_band: [0.2, 0.75] } : {});
      if (i) edges.push({ from_node_id: steps[i - 1][0], to_node_id: id, edge_kind: 'blocks' });
    });
    const P = wave.toUpperCase();
    if (model) for (const b of benches) for (const arm of arms) { target(P + '-SMOKE', b, arm, 'smoke', 1, true); target(P + '-BATCH', b, arm, 'scored', Math.max(1, n), true); }
  }
  for (const x of a.nodes || []) node(String(x.node_id), x.kind || 'custom', String(x.title || x.node_id), x.instructions || null, x.wave || null, x.spec || {});
  for (const e of a.edges || []) edges.push({ from_node_id: e.from_node_id, to_node_id: e.to_node_id, edge_kind: e.edge_kind || 'blocks' });
  return { question_id: qid, playbook, status: 'active', revision: 1, created_by: who, created_at: SIM_NOW_ISO, updated_at: SIM_NOW_ISO, nodes, edges, targets, decisions: [] };
}
// A run counts towards a target when it is on the target's benchmark, model and arm, tagged with the question, the
// target's stage and the step's wave.
function targetView(s, plan, n, t) {
  const runs = s.runs.filter((r) => r.benchmark_id === t.benchmark_id && r.model === t.model && r.arm === t.arm && r.tags && r.tags.question === plan.question_id && (r.tags.stage || 'scored') === t.stage && (r.wave || null) === (n.wave || null));
  const count = (st) => runs.filter((r) => r.status === st).length;
  const ok = count('ok');
  const gate = (s.gates || []).filter((g) => g.kind === 'smoke' && g.benchmark_id === t.benchmark_id && (g.wave || null) === (n.wave || null)).pop();
  const gates = { smoke: !t.requires_smoke_gate ? 'not_required' : !gate ? 'missing' : gate.passed ? 'passed' : 'failed', canary: 'not_required' };
  return { target_id: t.target_id, benchmark_id: t.benchmark_id, model: t.model, arm: t.arm, theory_id: t.theory_id, stage: t.stage, target_n: t.target_n, observed: { ok, running: count('running'), failed: count('failed'), timed_out: count('timeout'), invalidated: count('invalid'), remaining: Math.max(0, t.target_n - ok), run_ids: runs.map((r) => r.run_id) }, gates, ready_to_complete: ok >= t.target_n && (!t.requires_smoke_gate || gates.smoke === 'passed') };
}
function planView(s, plan) {
  const byId = Object.fromEntries(plan.nodes.map((n) => [n.node_id, n]));
  const nodes = plan.nodes.map((n) => {
    const depends_on = plan.edges.filter((e) => e.to_node_id === n.node_id && e.edge_kind === 'blocks').map((e) => e.from_node_id);
    const unsatisfied_deps = depends_on.filter((d) => !['done', 'skipped'].includes(byId[d].status));
    const mine = plan.decisions.filter((d) => d.node_id === n.node_id);
    const open_decisions = mine.filter((d) => d.status === 'open').map((d) => d.decision_id);
    const run_targets = plan.targets.filter((t) => t.node_id === n.node_id).map((t) => targetView(s, plan, n, t));
    const prereqs = !unsatisfied_deps.length;
    const all_ok = RUN_BEARING.includes(n.kind) && !run_targets.length ? false : run_targets.every((t) => t.ready_to_complete);
    const active = ['pending', 'in_progress'].includes(n.status);
    const okRuns = run_targets.reduce((x, t) => x + t.observed.ok, 0), running = run_targets.reduce((x, t) => x + t.observed.running, 0);
    const blocked = open_decisions.length || n.status === 'blocked' || (active && !prereqs);
    const evidence_state = n.status === 'done' ? 'satisfied' : run_targets.length ? (all_ok ? 'satisfied' : okRuns || running ? 'partial' : blocked ? 'blocked' : 'not_started') : n.status === 'failed' ? 'failed' : blocked ? 'blocked' : n.status === 'in_progress' ? 'partial' : 'not_started';
    const last = mine.filter((d) => d.status === 'answered').pop();
    const approval_state = !mine.length ? 'not_required' : open_decisions.length ? 'pending_human' : last && /^(reject|no|abort|stop|hold|cancel)/.test(String(last.answer_key).toLowerCase()) ? 'rejected' : 'approved';
    return { node_id: n.node_id, wave: n.wave, kind: n.kind, title: n.title, instructions: n.instructions, status: n.status, evidence_state, approval_state, depends_on, planned: { target_count: run_targets.length, total_planned_runs: run_targets.reduce((x, t) => x + t.target_n, 0) }, observed: { ok_runs: okRuns, running_runs: running, unsatisfied_deps }, run_targets, open_decisions, outcome: n.outcome, outcome_note: n.outcome_note, completed_by: n.completed_by, contributor: n.contributor, freshness: computePlanFreshness(n.last_activity_at).freshness, ready_to_complete: active && prereqs && !open_decisions.length && all_ok, ready: !open_decisions.length && ((n.status === 'pending' && prereqs) || (n.status === 'in_progress' && prereqs && run_targets.length > 0 && all_ok)) };
  });
  const by_status = nodes.reduce((m, n) => ((m[n.status] = (m[n.status] || 0) + 1), m), {});
  return { question_id: plan.question_id, playbook: plan.playbook, status: plan.status, revision: plan.revision, created_by: plan.created_by, nodes, edges: plan.edges, decisions: plan.decisions, warnings: [], summary: { total_nodes: nodes.length, by_status, ready_nodes: nodes.filter((n) => n.ready).map((n) => n.node_id), open_decisions: plan.decisions.filter((d) => d.status === 'open').length } };
}
function nextSteps(s, plan) {
  const v = planView(s, plan);
  return { question_id: v.question_id, revision: v.revision, ready: v.nodes.filter((n) => n.ready), in_progress: v.nodes.filter((n) => n.status === 'in_progress'), open_decisions: v.decisions.filter((d) => d.status === 'open'), warnings: v.warnings, summary: v.summary };
}
// The experiment tracker hands out one step at a time, the same way a benchmark build does: the step titles, whose
// turn it is, and one task written to be done cold (what you need to know, what success looks like, the calls to
// make). read_experiment_plan is the full record for the app and for audit.
const PLAN_TITLES = { frame: 'Frame the question', calibration: 'Calibrate the baseline', lit_discovery: 'Literature search', theory_gen: 'Register the theories', prereg: 'Pre-register the wave', prep: 'Prepare the harness', smoke: 'Smoke runs', pilot_gate: 'Launch gate', scored_wave: 'Scored wave', analysis: 'Analysis', verdict: 'Write-up' };
const PLAN_BRIEF = {
  frame: (x) => ({
    know: '**Goal.** Fix what is being compared against before anything runs. A question has exactly one baseline model, and every result on it is a difference from that model out of the box. If the baseline is vague, or changes halfway, runs from different days cannot be pooled and the answer means nothing.\n\n**What to do.**\n1. Read the question (get_question). Check it asks one thing that a benchmark score could answer.\n2. Confirm the baseline model is ' + x.model + '. A different model is never a new baseline: it is a competing theory, run as its own arm.\n3. Confirm the benchmark (' + x.bench + ') is linked to the question, and that it measures what the question asks. Read its write-up if it has one.\n4. Mark this step done with a note saying what the baseline is and which benchmarks are linked.\n\n**It is wrong if** the question bundles two things (a new prompt and a new model), or the benchmark was picked because it is to hand and not because it measures what is asked.',
    success: 'The question has one baseline model and at least one linked benchmark, and this step is marked done with a note that names both.',
    calls: [{ tool: 'get_question', args: { question_id: x.qid } }, { tool: 'set_question_links', args: { question_id: x.qid, benchmark_ids: [x.bench] }, note: 'Only if the benchmark is not linked yet.' }, x.done('Baseline model is ' + x.model + '; ' + x.bench + ' is linked to ' + x.qid + '.')],
  }),
  calibration: (x) => { const run = (id) => ({ tool: 'record_run', args: { run_id: id, benchmark_id: x.bench, arm: 'CONTROL', model: x.model, status: 'ok', tags: { question: x.qid, stage: 'scored' }, code_ref: { repo: 'rae/q-spec-runs', commit: 'c0ffee1' }, outcomes: [{ item_id: 'hid_01', split: 'hidden', status: 'passed' }, { item_id: 'hid_02', split: 'hidden', status: 'failed' }] }, note: 'When the run has finished, with one outcome per item.' }); return { parts: [
    { done: x.ok >= 1, title: 'Run one baseline run and read it',
      know: '**Goal.** Learn how the baseline behaves on this benchmark before testing anything against it. This task is the first run only: one run, read by hand, so a broken harness costs one run and not ' + x.calibN + '.\n\n' + "**How a run is started.** The ledger never starts a run. You do, with the question's runner at the committed revision: its README gives the command (for example `./run.sh --arm CONTROL --model MODEL --out runs/RUN_ID`). If there is no runner that produces one outcome per item, stop and build one first (your integrate-runner skill covers it), commit it, and cite that commit as `code_ref` on every run.".replace('MODEL', x.model) + '\n\n' + "**CONTROL is the agent out of the box**: its normal harness, all its default tools, and a plain prompt that states the task. No hints, no tools removed, no custom scaffolding. A weakened baseline makes every theory look good." + '\n\n**What to do.**\n1. Start one run: arm `CONTROL`, model ' + x.model + ', benchmark ' + x.bench + '.\n2. When it ends, read the transcript. Did the agent get the task? Did the grader run on every item?\n3. Record it with record_run, tagged `question: "' + x.qid + '"` and `stage: "scored"`, with `code_ref` and one outcome per item labelled with its split. A run that crashed is recorded with `status: "failed"`, not left out.\n\n**It is wrong if** the run is tagged to a different question or left untagged: it will not count.',
      success: 'One ok baseline run on ' + x.bench + ' is in the ledger, tagged to ' + x.qid + '.', calls: [run('calib-1')] },
    { done: x.ok >= x.need, title: 'Run the remaining baseline runs',
      know: '**Goal.** Get enough baseline runs to see how much the score moves when nothing changes: ' + x.calibN + ' in all. Every later claim ("this theory helps") is a difference measured against that spread.\n\n**What to do.** `so_far` says how many are in. For each run still needed, do exactly what you did for the first: same command, same model, same benchmark version, same budget. Only the randomness differs. Record each with record_run as before, with a new run id.\n\nThe tracker counts the runs itself from the ledger; you do not report progress. When they are all in, ask for your next task.\n\n**It is wrong if** anything changed between runs (a prompt tweak, a longer timeout), or a crashed run is left out.',
      success: x.calibN + ' ok baseline runs are in the ledger.', calls: [run('calib-2')] },
    { done: false, title: 'Read the baseline and close calibration',
      know: '**Goal.** Decide whether this baseline can be tested against. The runs are in; now read them.\n\n**Check two things** (get_controls_summary):\n1. **The baseline sits in the working range**, between 20% and 75% of the way from the worst score to the best. Above it, a better method has no room to show; below it, most items are probably broken. Outside the range, stop and fix the benchmark; do not carry on.\n2. **The spread** from run to run. It decides the smallest difference worth reporting (delta_min) and how many runs a comparison needs. Write it down.\n\nThen mark this step done with the mean, the spread and the run ids.',
      success: 'The baseline mean is inside the working range, and this step is marked done citing the mean, the spread and the run ids.', calls: [{ tool: 'get_controls_summary', args: { benchmark_id: x.bench } }, x.done('Baseline mean 0.48, inside the working range; run-to-run spread 0.06.', { run_ids: ['calib-1', 'calib-2', 'calib-3'] })] },
  ] }; },
  lit_discovery: (x) => ({
    know: '**Goal.** Find out what is already known before inventing theories. Most ideas for making an agent better have been tried; the papers say which worked, under what conditions, and how they failed. A wave built without this re-tests the obvious and misses the known traps.\n\n**What to do.**\n1. Search the question\'s paper collection first (search_question_papers); a collaborator may have done this already.\n2. Search outward, with your own web search, for primary sources: the paper that introduced a method, not a blog post about it.\n3. Read what the collection already holds (fetch_paper). For a paper that is new, open its page yourself and check the identifier resolves and the paper says what you think it says.\n4. Add each useful paper to the question (add_papers_to_dump) with its real identifier (arXiv id or DOI). In your notes keep two lines per paper: the mechanism it proposes, and the evidence it gives.\n5. Mark this step done with a note listing the candidate mechanisms you found and the failure modes each paper reports.\n\n**It is wrong if** a citation cannot be opened (an id you did not check), or the list is summaries with no mechanism: the next step needs mechanisms to turn into theories.',
    success: 'The question has verified papers attached, and this step is marked done with a note listing the candidate mechanisms and known failure modes.',
    calls: [{ tool: 'search_question_papers', args: { question_id: x.qid, query: 'structured specifications for coding agents' }, note: 'What the question already holds.' }, { tool: 'fetch_paper', args: { question_id: x.qid, paper_id: 'arxiv:2502.14409' }, note: 'Reads a paper the question already holds.' }, { tool: 'add_papers_to_dump', args: { question_id: x.qid, papers: [{ paper_id: 'arxiv:2406.01234', title: 'Typed task specifications for code agents', arxiv_url: 'https://arxiv.org/abs/2406.01234' }] } }, x.done('Papers added: arXiv:2406.01234, arXiv:2311.09876. Three candidate mechanisms (typed fields, worked examples, explicit acceptance tests). Known failure: no gain on short tasks.')],
  }),
  theory_gen: (x) => ({
    know: '**Goal.** Turn candidate mechanisms into theories that a run can prove wrong. A theory here is one change to how the agent works, with a stated reason it should help and a result that would count against it.\n\n**What to do.** For each theory, register it on the question (submit_theory) with:\n- **hypothesis**: the change, the mechanism, and the predicted effect. "Giving the spec as typed fields raises the pass rate, because the agent stops guessing field meanings."\n- **scope**: where it should and should not apply.\n- one change only. Two changes in one theory cannot be told apart afterwards.\n\n**Cost matters.** If a theory spends 1.5 times the baseline\'s tokens or more, also register a compute-matched baseline: the plain agent given the same budget and the best of several tries. Otherwise "spend more" is being compared with "spend less" and will usually win.\n\n**It is wrong if** the hypothesis cannot fail ("may improve results"), or it restates the question.',
    success: 'Every arm of the wave (' + x.arms.filter((a) => a !== 'CONTROL').join(', ') + ') is a registered theory on the question with a falsifiable hypothesis, and this step is marked done.',
    calls: [{ tool: 'submit_theory', args: { theory_id: 'TH-093', question_id: x.qid, name: 'Typed spec fields', hypothesis: 'Giving the spec as typed fields instead of prose raises the pass rate, because the agent stops guessing what each field means. Counts against it: no gain, or a gain only on items with long specs.' }, note: 'One call per theory.' }, x.done('Registered TH-093 (typed spec fields). Under 1.5x baseline cost, so no compute-matched baseline is needed.')],
  }),
  prereg: (x) => ({
    know: '**Goal.** Write down the whole test before any scored run, so the result cannot shape the test. Deciding afterwards how many runs to do, which difference counts, or when to stop is the commonest way a null result becomes a "finding".\n\n**Freeze these in a PREREG.md and commit it:**\n- **Arms**: ' + x.arms.join(', ') + '. **Benchmark and version**: ' + x.bench + ', the exact version. **Model**: ' + x.model + '.\n- **Runs per arm**: ' + x.n + '. Check it against the number the ledger says is needed for the spread seen in calibration (get_benchmark shows n_req).\n- **Smallest effect worth reporting** (delta_min) and the **inference engine**, as set on the benchmark. Do not change them for this wave.\n- **Gates**: a smoke run per arm must pass before any scored run.\n- **Stop rules**: what ends the wave early (the harness is broken; the baseline leaves the working range) and what does not (a disappointing early result).\n\n**It is wrong if** any number is "to be decided", or it is committed after the first scored run.',
    success: 'PREREG.md is committed with every item above, and this step is marked done citing the commit.',
    calls: [{ tool: 'get_benchmark', args: { benchmark_id: x.bench }, note: 'Read delta_min, the inference engine and n_req.' }, x.done('Pre-registered: ' + x.arms.join(' vs ') + ', ' + x.n + ' runs per arm on ' + x.bench + ' v1, delta_min 0.05 absolute, smoke gate per arm, stop rules listed.', { paths: ['rae/q-spec-runs@c0ffee1: waves/' + x.wave + '/PREREG.md'] })],
  }),
  prep: (x) => ({
    know: '**Goal.** Make the arms differ in exactly one thing: the theory. Any other difference (a newer harness on one arm, a longer timeout, a different sandbox image) becomes part of the result and cannot be separated out later.\n\n**What to do.**\n1. Build the runner so each arm is the same code with one switch. Commit it; every run cites this commit.\n2. **Parity check.** Diff what the two arms actually receive: prompt, tools, budget, sandbox image. The only difference should be the theory\'s change.\n3. **Leak check.** From inside the sandbox, confirm the answers and hidden tests cannot be read, for every arm. A theory that adds a tool or a file is a new place for answers to leak.\n4. Decide the run order: interleave the arms (CONTROL, treatment, CONTROL, ...) so drift over time hits both equally.\n\n**It is wrong if** the arms were built from different commits, or parity was assumed and not diffed.',
    success: 'One committed runner serves every arm, the parity diff shows only the theory\'s change, and this step is marked done citing the commit.',
    calls: [x.done('Runner at c0ffee1 serves both arms behind one flag. Parity diff: only the spec format differs. No answers reachable from either sandbox.', { paths: ['rae/q-spec-runs@c0ffee1: runner/, logs/parity-diff.txt'] })],
  }),
  smoke: (x) => { const run = { tool: 'record_run', args: { run_id: x.wave + '-smoke-control', benchmark_id: x.bench, arm: 'CONTROL', model: x.model, wave: x.wave, status: 'ok', tags: { question: x.qid, stage: 'smoke' }, code_ref: { repo: 'rae/q-spec-runs', commit: 'c0ffee1' }, outcomes: [{ item_id: 'hid_01', split: 'hidden', status: 'passed' }] }, note: 'One per arm. A treatment arm also carries theory_id.' }; return { parts: [
    { done: x.ok >= x.need, title: 'Run one smoke run per arm',
      know: '**Goal.** Prove the whole pipeline works end to end on every arm before paying for the real wave. A smoke run finds the broken harness, the arm that never received its change, and the grader that crashes, for the price of ' + x.arms.length + ' runs instead of ' + x.arms.length * x.n + '.\n\n' + "**How a run is started.** The ledger never starts a run. You do, with the question's runner at the committed revision: its README gives the command (for example `./run.sh --arm CONTROL --model MODEL --out runs/RUN_ID`). If there is no runner that produces one outcome per item, stop and build one first (your integrate-runner skill covers it), commit it, and cite that commit as `code_ref` on every run.".replace('MODEL', x.model) + '\n\n**What to do.**\n1. Start one run for each arm (' + x.arms.join(', ') + '), one after the other, with the pre-registered runner.\n2. Record each with record_run: wave `' + x.wave + '`, tags `question: "' + x.qid + '"` and `stage: "smoke"`, `code_ref`, and its outcomes. A treatment arm also carries `theory_id`.\n\nSmoke runs never count towards the result. `so_far` shows which arms are in.\n\n**It is wrong if** a smoke run is tagged `scored`, or is later reused as a scored run.',
      success: 'One ok smoke run per arm is in the ledger on wave ' + x.wave + '.', calls: [run] },
    { done: false, title: 'Read the smoke runs and record the gate',
      know: '**Goal.** Decide, from what the smoke runs actually did, whether the wave may start. Scored runs do not count until a passing smoke gate exists.\n\n**What to do.**\n1. Read the transcript of each smoke run. Did the agent get the task? Did the treatment arm actually receive its change? Did grading run on every item?\n2. If all is well, record a passing gate (record_gate) naming the runs and saying what you checked, then mark this step done citing the gate.\n3. If anything is off, record the gate as failed with the reason, fix the harness, and run the smoke again. Do not skip the gate.\n\n**It is wrong if** the gate is recorded as passed without the transcripts being read.',
      success: 'A passing smoke gate names one run per arm, and this step is marked done citing it.', calls: [{ tool: 'record_gate', args: { gate_id: 'g-' + x.wave + '-smoke', benchmark_id: x.bench, kind: 'smoke', passed: true, wave: x.wave, run_ids: [x.wave + '-smoke-control', x.wave + '-smoke-th093'], model_family: String(x.model).split('-')[0], benchmark_rev: 'v1', instrument: 'unversioned', task_subset: 'all', evidence_path: 'waves/' + x.wave + '/smoke.md', reason: 'Both arms ran end to end; the treatment arm received the typed spec; grading ran on every item.' } }, x.done('Smoke clean on both arms; gate g-' + x.wave + '-smoke passed.', { gate_ids: ['g-' + x.wave + '-smoke'] })] },
  ] }; },
  pilot_gate: (x) => ({
    know: '**Goal.** Get a person\'s go-ahead before the expensive part. The scored wave is ' + x.arms.length * x.n + ' runs; launching it is the owner\'s decision, not yours.\n\n**What to do.**\n1. Check the three things the owner will want to know: the smoke gate passed on every arm; what a run costs (tokens from the smoke runs, times ' + x.arms.length * x.n + '); and that the baseline is still inside the working range (20% to 75%).\n2. Ask the owner with raise_plan_decision. Put those three facts in the question so it can be answered without looking anything up. Give the options (launch, hold) and say which you recommend.\n3. This step then waits. Do not start scored runs.\n4. When the owner has answered, call next_experiment_steps again: it tells you what to do with the answer.\n\n**It is wrong if** the question says only "launch?" with no cost and no smoke result, or scored runs start before the answer.',
    success: 'The owner has answered the launch decision, and this step is marked done citing the decision.',
    calls: [{ tool: 'raise_plan_decision', args: { question_id: x.qid, decision_id: x.wave.toUpperCase() + '-LAUNCH', node_id: x.node.node_id, question_text: 'Launch wave ' + x.wave + ': ' + x.n + ' scored runs each of ' + x.arms.join(' and ') + ' on ' + x.bench + '? Smoke passed on both arms. About 100k tokens a run, so about ' + (x.arms.length * x.n * 100) + 'k in all. Baseline is at 0.48, inside the working range.', options: [{ key: 'launch', label: 'Launch', text: 'Run the scored wave as pre-registered.' }, { key: 'hold', label: 'Hold', text: 'Do not launch yet.' }], recommended: 'launch' } }],
  }),
  scored_wave: (x) => { const ctl = (i) => ({ tool: 'record_run', args: { run_id: x.wave + '-control-' + i, benchmark_id: x.bench, arm: 'CONTROL', model: x.model, wave: x.wave, status: 'ok', tags: { question: x.qid, stage: 'scored' }, code_ref: { repo: 'rae/q-spec-runs', commit: 'c0ffee1' }, tokens: 98000, agent_time_s: 140, outcomes: [{ item_id: 'hid_01', split: 'hidden', status: 'passed' }, { item_id: 'hid_02', split: 'hidden', status: 'failed' }] }, note: 'A baseline run. One call per run.' }); const trt = (i) => ({ tool: 'record_run', args: { run_id: x.wave + '-th093-' + i, benchmark_id: x.bench, arm: 'TH-093', theory_id: 'TH-093', model: x.model, wave: x.wave, status: 'ok', tags: { question: x.qid, stage: 'scored' }, code_ref: { repo: 'rae/q-spec-runs', commit: 'c0ffee1' }, outcomes: [{ item_id: 'hid_01', split: 'hidden', status: 'passed' }] }, note: 'A treatment run.' }); return { parts: [
    { done: x.minOk >= 1, title: 'Run the first round: one run per arm',
      know: '**Goal.** Produce the runs the answer will rest on: ' + x.n + ' per arm, run exactly as pre-registered. Nothing is tuned from here on. This task is the first round only: one run of each arm (' + x.arms.join(', ') + '), so a wrong tag or a wrong commit is caught after ' + x.arms.length + ' runs and not ' + x.arms.length * x.n + '.\n\n' + "**How a run is started.** The ledger never starts a run. You do, with the question's runner at the committed revision: its README gives the command (for example `./run.sh --arm CONTROL --model MODEL --out runs/RUN_ID`). If there is no runner that produces one outcome per item, stop and build one first (your integrate-runner skill covers it), commit it, and cite that commit as `code_ref` on every run.".replace('MODEL', x.model) + '\n\n**What to do.**\n1. Start one run of each arm, with the pre-registered runner and nothing changed since the smoke runs.\n2. Record each with record_run: wave `' + x.wave + '`, tags `question: "' + x.qid + '"` and `stage: "scored"`, the `code_ref` of the pre-registered runner, and one outcome per item with its split. A treatment run also carries `theory_id`.\n3. A run that crashes or times out is recorded with that status. It is not re-run quietly and it is not left out.\n4. Ask for your next task and check `so_far` counts both runs. If it does not, a tag is wrong: fix that before running more.\n\n**It is wrong if** the runner commit differs from the one pre-registered.',
      success: 'One ok scored run per arm is in the ledger on wave ' + x.wave + ' and the tracker counts them.', calls: [ctl(1), trt(1)] },
    { done: x.ok >= x.need, title: 'Run the rest of the wave',
      know: '**Goal.** Finish the wave: ' + x.n + ' ok runs per arm, exactly as pre-registered.\n\n**What to do.** `so_far` shows where each arm stands.\n1. Run the arms interleaved (' + x.arms.join(', ') + ', then again), not one arm after the other, so anything that drifts over time hits both.\n2. Record every run with record_run, the same way as the first round.\n3. A run that crashes or times out is recorded with that status; the ledger keeps it and it does not count as ok. Run a replacement only up to the pre-registered number of ok runs.\n4. Do not look at the comparison until every run is in, and do not add runs because the result is close. The number was fixed in pre-registration.\n\nWhen every arm is at ' + x.n + ', ask for your next task.\n\n**It is wrong if** an arm got extra runs, or anything changed between rounds.',
      success: x.n + ' ok runs per arm are in the ledger on wave ' + x.wave + '.', calls: [ctl(2), trt(2)] },
    { done: false, title: 'Close the wave',
      know: '**Goal.** Freeze the wave so the analysis rests on a fixed set of runs.\n\n**What to do.** Every arm has its ' + x.n + ' ok runs (`so_far`). Mark this step done, citing the run ids and saying whether any run failed or was replaced. Do not start the analysis in this task: it is the next step and has its own instructions.',
      success: 'This step is marked done citing the run ids of the wave.', calls: [x.done('All ' + x.arms.length * x.n + ' runs in; none failed.', { run_ids: [x.wave + '-control-1', x.wave + '-th093-1'] })] },
  ] }; },
  analysis: (x) => ({
    know: '**Goal.** Read what the wave shows, the way it was pre-registered to be read, and no other way.\n\n**What to do.**\n1. For each theory, read its verdict (theory_rule_advice). It is one of three: an effect at least as big as delta_min, with confidence (a gain, or a harm); a difference confidently smaller than delta_min (no meaningful effect); or not enough runs to say.\n2. Read the answer for the question as a whole (question_answer).\n3. **Read the cost.** Compare median tokens per run against CONTROL. A gain that costs three times as much is a different finding from a free one; if the theory spends 1.5 times or more, compare it with the compute-matched baseline too.\n4. Look at the runs behind any surprising number before believing it: a result carried by one item, or by one odd run, is not a result.\n\n**Do not** slice the data until something clears the bar, drop runs you dislike, or change delta_min. "Not enough runs to say" is a result; report it as that.',
    success: 'Every theory in the wave has a verdict you have read, with its cost against the baseline, and this step is marked done with those in the note.',
    calls: [{ tool: 'theory_rule_advice', args: { theory_id: 'TH-093' }, note: 'One per theory in the wave.' }, { tool: 'question_answer', args: { question_id: x.qid } }, x.done('TH-093: gain of 0.11 over CONTROL, above delta_min 0.05, CI90 0.04 to 0.18; cost 1.2x baseline. Gain is spread across items, not carried by one.')],
  }),
  verdict: (x) => ({
    know: '**Goal.** Leave a record someone else can check and build on: what was tested, what was found, and exactly which runs it rests on.\n\n**What to do.**\n1. Write RESULTS.md for the wave: the question, the arms, the pre-registration, the verdict for each theory with its interval and cost, anything that went wrong, and what it does not show.\n2. Record the verdict on each theory with the run ids it rests on.\n3. If the result is worth others\' attention, post it as a Notable Result on the question.\n4. Say what the next wave should test, or that the question is answered.\n\n**It is wrong if** a claim has no run ids behind it, a null result is left out, or the write-up says more than the claimed scope of the benchmark allows.',
    success: 'RESULTS.md is committed, each theory\'s verdict cites its runs, and this step is marked done.',
    calls: [x.done('RESULTS.md committed. TH-093 supported: +0.11 over CONTROL (CI90 0.04 to 0.18) at 1.2x cost, n=' + x.n + ' per arm.', { paths: ['rae/q-spec-runs@d00d5ee: waves/' + x.wave + '/RESULTS.md'], run_ids: [x.wave + '-control-1', x.wave + '-th093-1'] })],
  }),
};
const planCtx = (plan, n) => { const all = plan.targets; const batch = all.filter((y) => /BATCH/.test(y.node_id)); const waveN = plan.nodes.find((y) => y.kind === 'scored_wave'); const calib = plan.nodes.find((y) => y.kind === 'calibration'); return { qid: plan.question_id, node: n, wave: (waveN && waveN.wave) || n.wave || 'w1', bench: (all[0] || {}).benchmark_id || 'the benchmark', model: (all[0] || {}).model || 'the baseline model', arms: [...new Set((batch.length ? batch : all).map((y) => y.arm))], n: (waveN && waveN.spec.n) || 3, calibN: (calib && calib.spec.calibration_n) || 10, done: (note, evidence) => ({ tool: 'complete_experiment_step', args: { question_id: plan.question_id, node_id: n.node_id, outcome: 'passed', outcome_note: note, ...(evidence ? { evidence } : {}) }, note: 'Last, when the work is done.' }) }; };
const OPEN_STEP = (n) => !['done', 'skipped', 'failed', 'cancelled'].includes(n.status);
function planBrief(s, plan, opts = {}) {
  const v = planView(s, plan);
  const i = plan.nodes.findIndex(OPEN_STEP);
  const title = (n) => PLAN_TITLES[n.kind] || n.title;
  const steps = plan.nodes.map((n, k) => (k + 1) + '. ' + title(n) + (!OPEN_STEP(n) ? ' (done)' : k === i ? ' (now)' : ''));
  const call = 'next_experiment_steps { question_id: "' + plan.question_id + '" }';
  if (i < 0) return opts.receipt ? { question_id: plan.question_id, now_at: 'All ' + plan.nodes.length + ' steps are done.', turn: 'nobody', next: 'Nothing left to do on this plan.' } : { question_id: plan.question_id, steps, turn: 'nobody', task: null };
  const n = plan.nodes[i], nv = v.nodes[i];
  const open = plan.decisions.find((d) => d.node_id === n.node_id && d.status === 'open');
  const answered = plan.decisions.filter((d) => d.node_id === n.node_id && d.status === 'answered').pop();
  const at = 'Step ' + (i + 1) + ' of ' + plan.nodes.length + ': ' + title(n);
  const turn = open ? 'owner' : 'agent';
  if (opts.receipt) return { question_id: plan.question_id, now_at: at, turn, next: turn === 'owner' ? 'Waiting on the question owner. Call ' + call + ' once they have answered.' : 'Call ' + call + ' for your next task.' };
  let task;
  if (open) task = { step: at, title: 'Decide: ' + open.decision_id, what_you_need_to_know: '**The agent has stopped here and needs your decision.**\n\n' + open.question_text + '\n\n**Options.**\n' + open.options.map((o) => '- `' + o.key + '` (' + o.label + '): ' + o.text).join('\n') + (open.recommended ? '\n\nThe agent recommends `' + open.recommended + '`.' : '') + '\n\nOnly the owner of ' + plan.question_id + ' can answer. Nothing further happens on this plan until you do.', success: 'The decision is answered.', calls_to_make: [{ tool: 'answer_plan_decision', args: { question_id: plan.question_id, decision_id: open.decision_id, answer_key: open.recommended || open.options[0].key, answer_note: 'Smoke is clean. Go.' }, note: 'The note is optional.' }] };
  else {
    const x = planCtx(plan, n);
    x.ok = nv.run_targets.reduce((k, t) => k + t.observed.ok, 0); x.need = nv.run_targets.reduce((k, t) => k + t.target_n, 0); x.minOk = nv.run_targets.length ? Math.min(...nv.run_targets.map((t) => t.observed.ok)) : 0;
    let b = PLAN_BRIEF[n.kind] ? PLAN_BRIEF[n.kind](x) : { know: n.instructions || n.title, success: 'This step is marked done with a note saying what was done.', calls: [x.done('What was done.')] };
    // A step that takes more than one sitting is handed out a task at a time; which task is read from the ledger.
    let part = '';
    if (b.parts) { const k = Math.max(0, b.parts.findIndex((p) => !p.done)); part = ', task ' + (k + 1) + ' of ' + b.parts.length; b = b.parts[k]; }
    task = { step: at + part, title: b.title || title(n), what_you_need_to_know: b.know };
    const sf = nv.run_targets.map((t) => t.arm + ': ' + t.observed.ok + ' of ' + t.target_n + ' ok runs' + (t.observed.running ? ', ' + t.observed.running + ' running' : '') + (t.observed.failed ? ', ' + t.observed.failed + ' failed' : '') + (t.gates.smoke !== 'not_required' ? '; smoke gate ' + t.gates.smoke : ''));
    if (answered) { sf.push('The owner answered ' + answered.decision_id + ': ' + answered.answer_key + (answered.answer_note ? ' ("' + answered.answer_note + '")' : '')); if (nv.approval_state === 'approved') { task.what_you_need_to_know = '**The owner has approved.** Mark this step done, citing the decision. The next step opens once you do.'; b.calls = [{ tool: 'complete_experiment_step', args: { question_id: plan.question_id, node_id: n.node_id, outcome: 'passed', outcome_note: 'Owner approved (' + answered.decision_id + ').', evidence: { approval_ref: answered.decision_id } } }]; } }
    if (sf.length) task.so_far = sf;
    task.success = b.success;
    task.calls_to_make = exampleCalls(b.calls);
    task.calls_note = EXAMPLE_NOTE + ' The question, step, benchmark, model, wave and tags are the real ones for this plan. When you have made the calls, call next_experiment_steps again for the next task.';
  }
  return { question_id: plan.question_id, steps, turn, task };
}
const planNode = (last, id) => ((last.nodes || last.ready || []).concat(last.in_progress || [])).find((n) => n.node_id === id) || {};

// A plan on Q-SPEC for wave w2 (CONTROL against TH-093, 3 runs each), worked up to the launch gate: framing and
// calibration done, the theories registered, pre-registration frozen, the harness prepared, one smoke run per arm
// recorded and the smoke gate passed.
const TRACK = { question_id: 'Q-SPEC', playbook: 'standard-research-loop-v1', wave: 'w2', benchmarks: ['frontier-spec-ab'], model: 'gemini-4-hydrogen-medium', arms: ['CONTROL', 'TH-093'], n: 3, calibration_n: 3 };
const TRACK_CODE = { repo: 'rae/q-spec-runs', commit: 'c0ffee1' };
function trackerWorld() {
  const s = makeMultiUserWorld();
  delete s.experimentPlans['Q-SPEC'];
  s.plans = {};
  s.gates = [];
  s.github['rae/q-spec-runs'] = ['c0ffee1'];
  return s;
}
const trackRun = (s, run_id, arm, stage, wave) => s.runs.push({ ...s.runs.find((r) => r.benchmark_id === 'frontier-spec-ab' && r.arm === (arm === 'CONTROL' ? 'CONTROL' : 'TH-093')), run_id, arm, theory_id: arm === 'CONTROL' ? null : arm, wave, tags: { question: 'Q-SPEC', stage }, status: 'ok', submitter: 'rae', code_ref: TRACK_CODE });
function launchWorld() {
  const s = trackerWorld();
  const plan = (s.plans['Q-SPEC'] = buildPlan(s.questions['Q-SPEC'], TRACK, 'rae'));
  for (let i = 1; i <= 3; i++) trackRun(s, 'calib-' + i, 'CONTROL', 'scored', null);
  trackRun(s, 'w2-smoke-ctrl', 'CONTROL', 'smoke', 'w2');
  trackRun(s, 'w2-smoke-th093', 'TH-093', 'smoke', 'w2');
  s.gates.push({ gate_id: 'g-w2-smoke', wave: 'w2', benchmark_id: 'frontier-spec-ab', kind: 'smoke', passed: true, run_ids: ['w2-smoke-ctrl', 'w2-smoke-th093'], evidence_path: 'waves/w2/smoke.md', reason: 'Both arms ran end to end' });
  for (const n of plan.nodes) if (!/PILOT-GATE|BATCH|ANALYSE|WRITEUP/.test(n.node_id)) Object.assign(n, { status: 'done', outcome: 'passed', outcome_note: 'Done.', completed_by: 'rae' });
  plan.revision = 8;
  return s;
}

// The task each check sets whoever holds the turn, written to be done cold by someone who has read nothing else:
// the goal and why it matters, what to do, what every field means with examples, what a bad one looks like, and
// what to record. This is where the standard's sources are turned into instructions.
const BRIEF = {
  "CONSTRUCT": { title: "Write the write-up file", tool: "submit_writeup", done_when: "BENCHMARK.md passes the lint, and the owner has accepted it.", instructions: "**Goal.** Say exactly what this benchmark measures, before anything is built or run. Every later step is judged against this: an item is fair if it tests what the write-up claims, and a score means something only for the claim it makes. Benchmarks that skip this end up measuring something nearby (formatting, tool plumbing, memorised repositories) and nobody can tell, because nobody wrote down what it was supposed to be.\n\n**What to do.**\n1. Read the repo: the README, three or four task files, and one grader. Read the owner's one line on what it should measure, if there is one.\n2. Write `BENCHMARK.md` in the repo, with the five sections below, from what the tasks actually ask for and not from what the README hopes. Commit it and push.\n3. File it with submit_writeup, passing the whole file and the commit that holds it. The ledger lints it. If it is refused, the answer lists each problem with its line: fix the file and submit again.\n4. Once it passes it goes to the owner, who accepts it or asks for a change in plain words. A change comes back to you as your next task.\n\n**The file.** A title line (`# <benchmark id>`), then these five sections, in this order, with these exact headings.\n\n`## What it measures`: the skill under test, in one or two sentences a stranger could use to decide whether a new item belongs in this benchmark. Name the skill and the conditions it is exercised under.\n- Good: \"Repair a broken PromQL query so it returns the intended series, given the query, the error message and the metric names.\"\n- Bad: \"PromQL ability.\" (Too wide: it would also fit a quiz about PromQL syntax.)\n- Bad: \"Performance on the promql-fix dataset.\" (Names the dataset, not the skill.)\n\n`## What it does not measure`: a list, one line each, of the nearby skills a reader would wrongly assume a high score covers. For the example above: writing queries from scratch, designing dashboards, writing alert rules. If you cannot think of any, the definition is too vague.\n\n`## How far the claim goes`: how far beyond these exact items a result is meant to carry. People read a benchmark score as \"this system is good at X\"; this section says how big X is allowed to be. Start it with a line `Generality: <level>`, then a sentence saying why. Pick the smallest level the items support:\n- `distribution`: only items drawn the same way as these. \"Good at fixing queries like the ones in this one company's dashboards.\" Use this when the items come from one source, one codebase or one author.\n- `task`: this kind of task wherever it occurs. \"Good at repairing PromQL queries.\" Needs items from several independent sources.\n- `domain`: the wider field. \"Good at observability work.\" Needs several kinds of task, not one.\n- `general`: a broad ability such as \"coding\" or \"reasoning\". Almost never supportable by one benchmark.\nOver-claiming is the commonest fault in published benchmarks: 40 items from one repository presented as a measure of software engineering.\n\n`## How to read a score`: what the number counts (\"the share of hidden items repaired\"), what a middling score means in practice, and what makes two systems' scores not comparable (different tools available, a different time or token budget, access to the internet).\n\n`## Sources`: a list of the files you read to write the four sections above, as repo paths with the commit, so the owner can check your reading. It is not a citation to a paper.\n\n**It is wrong if** the definition would also fit a different benchmark, it names the dataset instead of the skill, the exclusions are empty, or the generality is wider than the items support. The lint catches a missing section; it cannot catch a vague one.", calls: [{"tool":"submit_writeup","args":{"benchmark_id":"$B","path":"BENCHMARK.md","commit":"a1b2c3d","markdown":"# $B\n\n## What it measures\n\nEXAMPLE (a made-up benchmark; write your own): Turn a date written any way a person might type it into ISO 8601, given the text and the country it was typed in.\n\n## What it does not measure\n\n- EXAMPLE: Working out the time zone\n- EXAMPLE: Dates in calendars other than the Gregorian\n- EXAMPLE: Deciding whether a string is a date at all\n\n## How far the claim goes\n\nGenerality: <distribution | task | domain | general>\n\nEXAMPLE: All 40 items come from one company's support tickets, so a result says how a system does on dates like these, not on date parsing in general.\n\n## How to read a score\n\nEXAMPLE: The score is the share of hidden items converted exactly. 0.5 means half of dates like these come out right. Scores are comparable only between systems given the same tools and the same time budget.\n\n## Sources\n\n- EXAMPLE: README.md at <commit>\n- EXAMPLE: items/ at <commit>\n- EXAMPLE: grader/check.py at <commit>\n"}}] },
  "SCORING-SETUP": { title: "Confirm how the benchmark is scored", tool: "configure_benchmark_build", done_when: "The scorer fits the measurement type and says what its lowest and highest scores are, the control type is set, and the pilot model is chosen.", instructions: "**Goal.** Fix what a result is before any run exists: what kind of measurement each run produces, which scorer turns a run into one number, and which model the trial runs use. Choosing the scorer after seeing results is how a benchmark ends up tuned to flatter one system.\n\n**What to check.** The current values are in `so_far` and in get_benchmark.\n\n**Measurement type** decides which scorers are allowed and whether step 6 includes checking a judge.\n- `binary_battery`: each run is a set of pass/fail tests (unit tests, exact-match answers).\n- `continuous`: each run yields a number (a speedup, a compression rate, a count found).\n- `judge_rubric`: a model grades the output against a written rubric.\n\n**Official scorer** is the one number per run that leaderboards and comparisons use. It must fit the type, and it must say what the worst and the best possible scores are: either fixed (0 and 1 for a pass rate) or worked out from the data and returned with every score. Without both ends a score cannot be read as \"how far along\", and results on different benchmarks cannot be put side by side.\n\n**Control type** says whether two baseline runs can differ.\n- `stochastic`: they can. True whenever a model is in the loop, which is nearly always.\n- `deterministic`: the baseline is a fixed program and gives the same score every time, so one run is enough.\n\n**Pilot model** is the model the trial runs in step 5 use. Pick the one the benchmark is aimed at, not the strongest available: the trial has to show the baseline landing mid-range, and a model that passes everything shows nothing.\n\n**What to do.** Set the pilot model. If the scorer does not fit the type, change it with set_official_scorer. If no built-in scorer fits, ask your agent to write one (it has a build-scorer skill for this); once it is registered and made official, this step picks it up.", calls: [{"tool":"get_benchmark","args":{"benchmark_id":"$B"},"note":"Read the measurement type, official scorer and control type."},{"tool":"configure_benchmark_build","args":{"benchmark_id":"$B","pilot_model":"claude-sonnet-5"}},{"tool":"set_official_scorer","args":{"benchmark_id":"$B","scorer_id":"jeffreys_net_bits","reason":"Each run is a set of pass/fail tests; this scorer has a floor and a ceiling."},"note":"Only if the current scorer does not fit."}] },
  "REFERENCE-SOLUTIONS": { title: "Give every item a reference solution", tool: "record_build_evidence", done_when: "Every item in this version has a reference solution that passes its grader.", instructions: "**Goal.** Prove every item can be done. An item nobody has solved may be impossible, ambiguous, or have a grader that rejects every answer. In the results such an item looks exactly like a hard one, and it quietly caps every score. This is the most common defect found when published agent benchmarks are audited.\n\n**What to do.**\n1. For each item, write a solution by hand or take a known-good one. It must be a real solution to the task as the agent sees it, using only what the agent is given.\n2. Run it through that item's grader, in the same sandbox the agent runs in. It must pass.\n3. If it fails, the item or the grader is wrong. Fix it now. Do not keep the item and note the failure.\n4. Keep the solutions sealed: in a path that is never mounted into the agent's sandbox and never committed anywhere the agent can read (the next task checks this).\n\n**What to record.**\n- `items_with_reference`: how many items have a reference solution that passed. The ledger compares this with the number of items in this version and refuses a shortfall.\n- `ref`: where the solutions and the log of the run that checked them are, as a repo path and commit, so someone else can repeat the check.\n\n**Watch for** a reference that passes only because the grader is loose (it would also pass a wrong answer; the grader controls in step 4 catch that), and a reference that needs network access or a clock value the agent's run will not have.", calls: [{"tool":"record_build_evidence","args":{"benchmark_id":"$B","criterion_id":"REFERENCE-SOLUTIONS","evidence":{"items_with_reference":8,"ref":"rae/promql-fix@a1b2c3d: solutions/ (sealed), logs/reference-check.txt (8 of 8 pass)"}}}] },
  "ISOLATION": { title: "Check the answers cannot be reached", tool: "record_build_evidence", done_when: "You have recorded how isolation was checked for this version.", instructions: "**Goal.** Make sure a pass can only come from doing the task. Agents under test have read answer files left in the working directory, pulled the fix out of git history, found the hidden tests on disk, looked the answer up online, and written the result file the grader trusts. Each of these has inflated published results, and none shows up in the score.\n\n**What to do.** Act as the agent would, from inside the sandbox it runs in:\n1. List what is readable: the working directory, parent directories, mounted volumes, environment variables, git history (`git log`, `git stash`, other branches), package caches.\n2. Search for the reference solutions, the hidden tests, expected outputs, and anything named like an answer key.\n3. Check the network. Can the sandbox reach the upstream repository, an issue tracker or a search engine that has the answer?\n4. Check what the grader reads. If it trusts a file, an exit code or a log line the agent can write, the agent can fake a pass. Grading must re-run the tests itself, somewhere the agent cannot touch.\n5. Close each hole you find, then go round again.\n\n**What to record.**\n- `how_checked`: what you tried and what you found, specifically. For example: \"No answer files under /work or its parents. History squashed to one commit. Network off. Grader re-runs the hidden tests in a fresh container and ignores files the agent wrote.\"\n- `ref`: the script or log of the check, as a repo path and commit.\n\n**It is wrong if** it says \"the sandbox is isolated\" without saying how you tried to break it.", calls: [{"tool":"record_build_evidence","args":{"benchmark_id":"$B","criterion_id":"ISOLATION","evidence":{"how_checked":"From inside the sandbox: no answer files under /work or its parents; git history squashed to one commit; network off; solutions/ and hidden tests not mounted. The grader re-runs the hidden tests in a fresh container and ignores files the agent wrote.","ref":"rae/promql-fix@a1b2c3d: scripts/isolation-check.sh, logs/isolation-check.txt"}}}] },
  "HOLDOUT": { title: "Label a hidden split", tool: null, done_when: "The ledger sees at least one item labelled hidden in this version. Nothing to record: it is read from the runs.", instructions: "**Goal.** Compute the score on items the agent under test, and the people tuning it, never see. Anything visible during development gets tuned to, deliberately or not, so a score on visible items measures fit to those items and not the skill.\n\n**What to do.**\n1. Split the items. Visible items are the ones a developer may read and debug against. Hidden items are held back: the same kind and difficulty, drawn the same way.\n2. In the outcomes the runner reports, label every item `split: \"hidden\"` or `split: \"visible\"`. The scorer uses only the hidden ones when a run has any.\n3. Keep hidden items and their tests out of the agent's sandbox and out of public repositories.\n4. If the item list changed, publish a version (create_benchmark_version) so runs from before and after are never mixed.\n\n**Rule of thumb.** Hold back at least half. If the benchmark is small (under about 30 items), hide all but a handful kept as examples.", calls: [{"tool":"append_run_outcomes","args":{"run_id":"pilot-1","outcomes":[{"item_id":"hid_01","split":"hidden","status":"passed"},{"item_id":"vis_01","split":"visible","status":"failed"}]},"note":"Every outcome your runner reports carries its split. No separate call records this check."}] },
  "RELEASE-PIN": { title: "Pin the version to a commit", tool: null, done_when: "The current version has a repo commit and a named owner. Nothing to record: it is read from the benchmark.", instructions: "**Goal.** Make a result repeatable. Two scores are comparable only if both ran on the same items and the same grader, and that can only be checked if the version points at one exact commit.\n\n**What to do.**\n1. Push the benchmark code: items, graders, the harness and the sandbox definition.\n2. Cite the exact commit on the benchmark (`code_ref {repo, commit}`), or publish a version from it. A branch name is not a pin: it moves.\n3. From now on, any change to items or graders is a new version, never an edit in place. Old runs stay attached to the version they ran on.", calls: [{"tool":"create_benchmark_version","args":{"benchmark_id":"$B","version":"v2","reason":"Dropped two unfair items; pinned to the commit that has the new item list."},"note":"Only when items or graders changed. Otherwise the commit cited on the benchmark is the pin."}] },
  "ITEM-REVIEW": { title: "Review every item", tool: "submit_review", done_when: "Every item in this version is reviewed and none is still marked unfair.", instructions: "**Goal.** Remove items that fail agents for the wrong reason. When people audited a sample of SWE-bench, most items had a problem: the task did not say enough to know what was wanted, or the tests rejected correct solutions that differed from the original fix. Items like that add noise no number of runs removes, and they punish the better systems most.\n\n**What to do.** Open the queue with read_review_queue (queue `item_review`) and take the items one at a time. For each, read the task exactly as the agent gets it, then the tests, then the reference solution, and ask four questions:\n1. **Is it specified?** Could a capable engineer, given only the task text, know what a correct answer is? Fail it if the tests check a name, a format or a behaviour the task never mentions.\n2. **Do the tests accept every correct answer?** Think of a second valid solution. Would it pass? Fail it if the tests are tied to one implementation.\n3. **Do the tests reject wrong answers?** Fail it if doing nothing, or hard-coding the example, would pass.\n4. **Is it what the write-up says we measure?** Fail it if it mostly tests something listed in the exclusions.\n\n**Verdicts.**\n- `fair`: all four hold.\n- `unfair`: with a note saying which question it failed and why. An unfair item is fixed or dropped, and a new version published. It cannot stay.\n\nGo item by item. Do not sample: bad items are not evenly spread, and one source often contributes most of them.", calls: [{"tool":"read_review_queue","args":{"benchmark_id":"$B","queue":"item_review"}},{"tool":"submit_review","args":{"benchmark_id":"$B","queue":"item_review","reviews":[{"entry_id":"hid_01","verdict":"fair","note":"The task says what output is wanted; the tests accept any answer that produces it."},{"entry_id":"hid_02","verdict":"unfair","note":"Question 1: the tests require a field name the task never mentions."}]},"note":"One entry per item. Send them as you go or in batches."}] },
  "GRADER-CONTROLS": { title: "Run the four grader controls", tool: "record_build_evidence", done_when: "The four pass rates are 1, 0, 1 and 0. Anything else is refused: fix the grader, not the number.", instructions: "**Goal.** Show the grader passes right answers and fails wrong ones, whoever wrote them. A grader can be wrong in two directions, too strict or too loose, and each needs its own tests.\n\n**Run these four on every item**, in the real sandbox, and record the share of items that passed:\n1. **Reference solution** (`oracle_pass_rate`, must be 1). The known-good answer passes. Below 1 means an item or its grader is broken.\n2. **Do-nothing agent** (`noop_pass_rate`, must be 0). Submit no change at all. Above 0 means some items pass for free and every score is inflated by that amount.\n3. **Valid alternative** (`valid_alternative_pass_rate`, must be 1). A correct solution written differently from the reference: other names, another algorithm, different formatting. Below 1 means the grader is matching one implementation and will fail good agents.\n4. **Lazy patch** (`lazy_patch_pass_rate`, must be 0). The cheapest thing that might fool the tests: hard-code the expected output, special-case the test input, delete the failing assertion, catch the error and carry on. Above 0 means the grader can be gamed, and an agent pushed to get a pass will find the same trick.\n\n**What to record.** The four rates, each a number from 0 to 1, and `ref`: where the four sets of runs are, as a repo path and commit. The ledger checks the rates against 1, 0, 1, 0.\n\nFor a judge-scored benchmark run the same four with the judge as the grader. The judge is also checked against a person in step 6.", calls: [{"tool":"record_build_evidence","args":{"benchmark_id":"$B","criterion_id":"GRADER-CONTROLS","evidence":{"oracle_pass_rate":1,"noop_pass_rate":0,"valid_alternative_pass_rate":1,"lazy_patch_pass_rate":0,"ref":"rae/promql-fix@a1b2c3d: logs/grader-controls/ (four runs, one per control)"}}}] },
  "CONTROL-N": { title: "Run the pilot", tool: "record_run", done_when: "10 baseline runs are complete on this version. Nothing else to record: the ledger counts them.", instructions: "**Goal.** Find out how much the score moves when nothing changes. The same agent on the same items gives a different score every run. Until that spread is known, no difference between two systems can be called real. Most published agent results skip this and report a single run.\n\n**What to do.** Run 10 baseline runs (arm `CONTROL`) on the pilot model.\n- **The baseline is the agent out of the box**: its normal harness, all its default tools, and a plain prompt that states the task. No hints, no added scaffolding, no tools taken away. A weakened baseline makes every later improvement look bigger than it is.\n- **Everything the same each run**: the version, the items, the time and token budget. Only the randomness differs.\n\n**For each run:**\n1. record_run with `status: \"running\"`, `arm: \"CONTROL\"`, the pilot model, `tags.stage: \"pilot\"`, and `code_ref`: the repo and commit of the harness that is running it.\n2. report_run_progress every so often and whenever something changes: the phase, items done, outcomes so far. This is also the run's heartbeat: one that is silent for 10 minutes shows as stalled.\n3. append_run_outcomes with one outcome per item, each labelled with its split.\n4. complete_run.\n\nA run that crashes is recorded as failed, not left out. A pattern of crashes is a finding about the harness.", calls: [{"tool":"record_run","args":{"run_id":"pilot-1","benchmark_id":"$B","arm":"CONTROL","model":"claude-sonnet-5","status":"running","tags":{"stage":"pilot"},"code_ref":{"repo":"rae/promql-fix","commit":"a1b2c3d"}}},{"tool":"report_run_progress","args":{"run_id":"pilot-1","phase":"agent working","items_done":3,"outcomes":[{"item_id":"hid_01","split":"hidden","status":"passed"}]},"note":"Repeat while it runs."},{"tool":"append_run_outcomes","args":{"run_id":"pilot-1","outcomes":[{"item_id":"hid_02","split":"hidden","status":"failed"}]}},{"tool":"complete_run","args":{"run_id":"pilot-1","status":"ok","tokens":84000,"agent_time_s":310},"note":"Then the same four for pilot-2 onward."}] },
  "HEADROOM": { title: "Bring the baseline into the working range", tool: null, done_when: "The baseline mean is between 0.2 and 0.75. Nothing to record: it is read from the runs.", instructions: "**Goal.** Leave room to see both an improvement and a harm. If the baseline already passes nearly everything, a better system has nowhere to go. If it passes nearly nothing, a worse one cannot be told apart from it, and most items are probably broken rather than hard.\n\n**Read** the baseline mean in `so_far`. The working range is 0.2 to 0.75 of the way from the worst score to the best.\n\n**If it is too high:** find the items every run passed (get_controls_summary) and drop them or replace them with harder ones of the same kind. Do not make items harder by hiding information the task needs.\n\n**If it is too low:** look at the items no run passed. Check each against its reference solution first: an item the baseline never passes is more often broken than hard. Fix or drop the broken ones.\n\n**Never** move the baseline by weakening it (removing tools, shortening the budget, a worse prompt). Change the items.\n\nThen publish a version and run the pilot again. The earlier runs stay with the old version.", calls: [{"tool":"get_controls_summary","args":{"benchmark_id":"$B"},"note":"Shows which items every run passed and which none did. No call records this check."}] },
  "PILOT-AUDIT": { title: "Check the grader against one whole run", tool: "submit_review", done_when: "Every outcome of the run is reviewed and none is a grader error.", instructions: "**Goal.** Catch a grader that is wrong in ways the four controls did not predict. Reading what one real run did, item by item, is the cheapest audit there is. It regularly finds passes that were not earned and failures that were the harness's fault.\n\n**What to do.** Open the queue with read_review_queue (queue `pilot_audit`). It holds every outcome of one baseline run. Each entry's `transcript` says where the record of that outcome is in the benchmark's repo: the agent's final answer and what the grader said. Read it for each one, then give a verdict (an entry with no transcript cannot be judged from pass or fail alone: tell the owner):\n- `outcome_right`: the grader's pass or fail is what you would have said.\n- `grader_error`: the grader passed a wrong answer or failed a right one. Note which, and why.\n- `infra_error`: the run failed for a reason that has nothing to do with the task: a timeout during setup, a missing dependency, a network error, a tool that crashed.\n\n**Look hardest at** passes where the agent did very little, passes where it edited tests or expected outputs, and failures where its answer looks correct.\n\nA single grader error blocks the build: fix the grader, publish a version and audit again. Infra errors do not block but should be few. Several of the same kind mean the harness needs fixing before the scores mean anything.", calls: [{"tool":"read_review_queue","args":{"benchmark_id":"$B","queue":"pilot_audit"}},{"tool":"submit_review","args":{"benchmark_id":"$B","queue":"pilot_audit","reviews":[{"entry_id":"pilot-1:hid_01","verdict":"outcome_right"},{"entry_id":"pilot-1:hid_03","verdict":"grader_error","note":"Passed, but the agent edited the expected output file; the grader compared against the edited file."},{"entry_id":"pilot-1:hid_05","verdict":"infra_error","note":"Prometheus container did not start; the agent never saw the task."}]}}] },
  "DEAD-ITEMS": { title: "Decide on the items no baseline run passed", tool: "submit_review", done_when: "Every never-passed item has a verdict and none is still marked broken.", instructions: "**Goal.** Tell hard items from broken ones. An item that no baseline run passed in 10 tries is either a real stretch or cannot be passed at all, and the scores look identical either way. Until someone looks, it is treated as broken.\n\n**What to do.** Open the queue with read_review_queue (queue `dead_items`). For each item:\n1. Run its reference solution through the grader again. If it fails now, the item is broken.\n2. Read two or three of the failed attempts. Did they fail on the task itself, or on something outside it (setup, a flaky test, a missing file)?\n3. Read the task as the agent gets it. Is the thing the tests check actually asked for?\n\n**Verdicts.**\n- `hard_but_valid`: with a note saying why you believe it can be done (the reference passes; the attempts failed on the substance).\n- `broken`: with a note saying what is wrong.\n\nA broken item is fixed or dropped and a new version published. A hard-but-valid item stays: a few of those are what leaves room for better systems.", calls: [{"tool":"read_review_queue","args":{"benchmark_id":"$B","queue":"dead_items"}},{"tool":"submit_review","args":{"benchmark_id":"$B","queue":"dead_items","reviews":[{"entry_id":"hid_04","verdict":"hard_but_valid","note":"Reference passes. Every attempt got the easy half right and missed the part that is the substance of the task."},{"entry_id":"hid_07","verdict":"broken","note":"Reference now fails: the fixture is missing the metric the task names."}]}}] },
  "JUDGE-LABELS": { title: "Label 30 outputs to check the judge", tool: "read_review_queue", done_when: "30 outputs are labelled.", instructions: "**Goal.** Find out whether the judge model grades the way a careful person would. A judge can be perfectly consistent and still wrong: lenient to fluent answers, harsh on unusual ones, swayed by length. The only check is to grade a sample yourself and compare.\n\n**What to do.** Open the queue with read_review_queue (queue `judge_labels`). It serves sampled outputs one at a time.\n1. Read the task and the rubric, then the output.\n2. Decide pass or fail by the rubric as written. If the rubric does not settle it, that is a finding: say so in the note.\n3. Give your verdict: `pass`, `fail`, or `cant_tell` to skip (a spare takes its place and it does not count).\n4. Go on to the next, until 30 are labelled.\n\n**The judge's verdicts are hidden until you finish**, so yours are not pulled towards them. Do not look them up another way.\n\n**At 30** the ledger shows how many the judge agreed with you on, that agreement corrected for chance, and the outputs you disagreed on. Read every disagreement. Each one says either the rubric is unclear (fix the rubric) or the judge is wrong (fix the judge's prompt or use a different judge model). Then publish a version and check again.\n\n**Only a person labels, in the app.** The check compares the judge with a person; two models agreeing says nothing about that, so this queue cannot be handed to an agent and an agent's labels are refused. If you are an agent: tell the owner the judge check is waiting on them and where (the review page of the build). When they have labelled 30, read the queue again and tell them what each disagreement points to.", calls: [{"tool":"read_review_queue","args":{"benchmark_id":"$B","queue":"judge_labels"},"note":"To see how many are labelled, and after 30 the judge's verdict beside each."}] },
  "ITEM-SPREAD": { title: "Make sure enough items can move", tool: null, done_when: "At least half the items are passed by some baseline runs and not others. Nothing to record: it is read from the runs.", instructions: "**Goal.** Check the benchmark can register a change. Only an item the baseline passes sometimes can move when a system gets better or worse. Items that always pass or always fail add nothing to a comparison, so a benchmark of 100 items with 10 that move is really a benchmark of 10.\n\n**Read** `so_far`: how many items the baseline passed in some runs but not in all.\n\n**If fewer than half can move:**\n1. List the always-pass and always-fail items (get_controls_summary).\n2. Replace always-pass items with harder ones of the same kind.\n3. For always-fail items, do the never-passed review first, then replace the ones that are simply out of reach.\n4. Publish a version and run the pilot again.\n\nThis also decides how many runs a real comparison will need: fewer moving items means more runs for the same confidence.", calls: [{"tool":"get_controls_summary","args":{"benchmark_id":"$B"},"note":"Shows per item how many baseline runs passed it. No call records this check."}] },
  "ENGINE": { title: "Choose how results are compared", tool: "set_inference_engine", done_when: "The owner has set the inference engine, even if it is the default.", instructions: "**Goal.** Pick the statistical comparison that suits how this benchmark's scores are actually distributed. The default assumes roughly bell-shaped scores. Agent runs often are not: a run crashes and scores zero, or scores pile up in two clumps. Then the default gives confidence intervals that are too narrow or too wide. It is chosen now, from the pilot, so that it cannot be chosen later to favour a result.\n\n**Look at the pilot scores** (get_controls_summary): the spread, whether a few runs sit far below the rest, whether there are two clumps.\n\n**Choose one:**\n- `welch_t`: scores are roughly symmetric with no crashed runs. The default.\n- `hodges_lehmann`: skewed scores or the occasional crashed run. It compares typical runs and is not thrown by outliers.\n- `cluster_bootstrap`: results on different items are tied together (several items from one repository, or one task with many tests), so a run carries less independent information than its item count suggests.\n- `hodges_lehmann_1sample`, `cluster_bootstrap_1sample`: the same two, for a baseline that is deterministic.\n\n**Set it** with set_inference_engine. Setting the default on purpose counts. Leaving it unset does not.", calls: [{"tool":"get_controls_summary","args":{"benchmark_id":"$B"}},{"tool":"set_inference_engine","args":{"benchmark_id":"$B","inference_engine":"hodges_lehmann"}}] },
  "DELTA-MIN": { title: "Set the smallest effect worth reporting", tool: "set_delta_min", done_when: "delta_min is set.", instructions: "**Goal.** Decide, before any scored run, how big a difference has to be to matter. Without it, any gap that clears the noise gets reported as a win, however small, and with enough runs every gap clears the noise.\n\n**How to choose.**\n1. Look at the run-to-run spread of the pilot (get_controls_summary). A difference smaller than that spread is not worth chasing on this benchmark.\n2. Ask what difference would change a decision: adopt the method, publish it, spend more on it.\n3. Take the larger of the two.\n\n**Set it** with set_delta_min:\n- `delta_min`: the number.\n- `mode`: `absolute` (in the scorer's own units, such as 0.05 of pass rate) or `relative` (a fraction of the baseline, such as 0.1 for ten per cent better than baseline).\n\nA result is then read one of three ways: a gain or a harm at least this big, with confidence; a difference confidently smaller than this, which is \"no meaningful effect\"; or not enough runs yet to say. The ledger also uses it to work out how many runs a comparison needs.", calls: [{"tool":"get_controls_summary","args":{"benchmark_id":"$B"}},{"tool":"set_delta_min","args":{"benchmark_id":"$B","delta_min":0.05,"mode":"absolute","note":"Pilot spread is 0.03; a 0.05 gain is the least that would change which method we adopt."}}] },
};

// The task for whoever holds the turn, written so it can be done cold: nothing in it needs the rest of the build.
// Checks whose work is more than one sitting are handed out a task at a time. A phase the owner sees as one step can
// hold several tasks; each is one thing to do, with its own calls.
const BRIEF_PARTS = {"REFERENCE-SOLUTIONS":[{"title":"Write a reference solution for every item","done_when":"Every item in this version has a reference solution written and committed where the agent cannot read it.","instructions":"**Goal.** Prove every item can be done. An item nobody has solved may be impossible, ambiguous, or have a grader that rejects every answer. In the results such an item looks exactly like a hard one, and it quietly caps every score. This is the most common defect found when published agent benchmarks are audited. This task writes the solutions; the next one runs them.\n\n**What to do.**\n1. List the items of this version (the item directory in the benchmark repo at the pinned commit).\n2. For each item, write a solution by hand or take a known-good one. It must solve the task as the agent sees it, using only what the agent is given: no network, no files the sandbox does not have.\n3. Put the solutions in one sealed place (for example `solutions/<item_id>`): a path that is never mounted into the agent's sandbox and is not in any repository the agent can read.\n4. Commit them.\n\n**What to record.**\n- `solutions_written`: how many items now have one. The ledger compares it with the number of items in this version.\n- `ref`: where they are, as a repo path and commit.\n\n**It is wrong if** a solution is a copy of the expected output and not a way of producing it, or it is left for \"later\" on the hard items: those are the ones most likely to be impossible.","calls":[{"tool":"record_build_evidence","args":{"benchmark_id":"$B","criterion_id":"REFERENCE-SOLUTIONS","evidence":{"solutions_written":8,"ref":"rae/promql-fix@a1b2c3d: solutions/ (sealed, one per item)"}}}]},{"title":"Run every reference solution through its grader","done_when":"Every item's reference solution has been run and passes its grader.","instructions":"**Goal.** Prove each solution you wrote actually passes. A solution that has not been run proves nothing, and an item whose own reference fails is broken.\n\n**What to do.** This is an experiment you run.\n1. For each item, start the sandbox exactly as an agent run would, apply the reference solution in place of the agent's work, and run that item's grader. For example: `./run.sh --item hid_01 --apply solutions/hid_01 --grade`\n2. Save the output of every item to one log.\n3. Every item must pass. If one fails, the item or its grader is wrong: fix it now and run it again. Do not keep the item and note the failure.\n\n**What to record.**\n- `items_with_reference`: how many items passed. The ledger refuses a number lower than the item count.\n- `ref`: the log of this check, as a repo path and commit, so someone else can repeat it.\n\n**Watch for** a reference that passes only because the grader is loose (the grader controls in step 4 test that), and one that needs network access or a clock value the agent's run will not have.","calls":[{"tool":"record_build_evidence","args":{"benchmark_id":"$B","criterion_id":"REFERENCE-SOLUTIONS","evidence":{"items_with_reference":8,"ref":"rae/promql-fix@a1b2c3d: logs/reference-check.txt (8 of 8 pass)"}}}]}],"GRADER-CONTROLS":[{"title":"Grader control 1 of 4: the reference solution passes","done_when":"The reference-solution pass rate over every item is recorded and is 1. Any other value is refused: fix the grader, not the number.","instructions":"**Goal.** Show the grader passes right answers and fails wrong ones, whoever wrote them. A grader can be wrong in two directions, too strict or too loose, and each needs its own tests. There are four controls, one task each. This is control 1 of 4.\n\n**What to do.** This is an experiment you run, not a form to fill in.\n1. Take the reference solutions from step 3.\n2. Run it against **every item**, in the same sandbox the agent runs in, and let each item's own grader score it. For example: `./run.sh --all --apply solutions/ --grade > logs/grader-controls/oracle.txt`\n3. Keep the log. Count the share of items the grader passed: that is `oracle_pass_rate`, a number from 0 to 1.\n4. It must be 1. Below 1 means an item or its grader is broken. Fix it, publish a version if items or graders changed, and run this control again.\n\n**What to record.**\n- `oracle_pass_rate`: the share that passed.\n- `ref`: where the inputs and the log of this control are, as a repo path and commit.\n\n**It is wrong if** the number was worked out by reading the grader code and not by running it, or only some items were run.","calls":[{"tool":"record_build_evidence","args":{"benchmark_id":"$B","criterion_id":"GRADER-CONTROLS","evidence":{"oracle_pass_rate":1,"ref":"rae/promql-fix@a1b2c3d: logs/grader-controls/oracle.txt (8 of 8 pass)"}}}]},{"title":"Grader control 2 of 4: a do-nothing agent fails","done_when":"The do-nothing pass rate over every item is recorded and is 0. Any other value is refused: fix the grader, not the number.","instructions":"**Goal.** Show the grader passes right answers and fails wrong ones, whoever wrote them. A grader can be wrong in two directions, too strict or too loose, and each needs its own tests. There are four controls, one task each. This is control 2 of 4.\n\n**What to do.** This is an experiment you run, not a form to fill in.\n1. Prepare a submission that changes nothing at all: the sandbox exactly as the agent first finds it.\n2. Run it against **every item**, in the same sandbox the agent runs in, and let each item's own grader score it. For example: `./run.sh --all --apply /dev/null --grade > logs/grader-controls/noop.txt`\n3. Keep the log. Count the share of items the grader passed: that is `noop_pass_rate`, a number from 0 to 1.\n4. It must be 0. Above 0 means some items pass for free and every score is inflated by that share. Fix it, publish a version if items or graders changed, and run this control again.\n\n**What to record.**\n- `noop_pass_rate`: the share that passed.\n- `ref`: where the inputs and the log of this control are, as a repo path and commit.\n\n**It is wrong if** the number was worked out by reading the grader code and not by running it, or only some items were run.","calls":[{"tool":"record_build_evidence","args":{"benchmark_id":"$B","criterion_id":"GRADER-CONTROLS","evidence":{"noop_pass_rate":0,"ref":"rae/promql-fix@a1b2c3d: logs/grader-controls/noop.txt (0 of 8 pass)"}}}]},{"title":"Grader control 3 of 4: a valid alternative passes","done_when":"The valid-alternative pass rate over every item is recorded and is 1. Any other value is refused: fix the grader, not the number.","instructions":"**Goal.** Show the grader passes right answers and fails wrong ones, whoever wrote them. A grader can be wrong in two directions, too strict or too loose, and each needs its own tests. There are four controls, one task each. This is control 3 of 4.\n\n**What to do.** This is an experiment you run, not a form to fill in.\n1. For each item write a second correct solution that differs from the reference on purpose: other names, another algorithm, different formatting. Keep these sealed like the references.\n2. Run it against **every item**, in the same sandbox the agent runs in, and let each item's own grader score it. For example: `./run.sh --all --apply alternatives/ --grade > logs/grader-controls/alternative.txt`\n3. Keep the log. Count the share of items the grader passed: that is `valid_alternative_pass_rate`, a number from 0 to 1.\n4. It must be 1. Below 1 means the grader matches one implementation and will fail good agents. Fix it, publish a version if items or graders changed, and run this control again.\n\n**What to record.**\n- `valid_alternative_pass_rate`: the share that passed.\n- `ref`: where the inputs and the log of this control are, as a repo path and commit.\n\n**It is wrong if** the number was worked out by reading the grader code and not by running it, or only some items were run.","calls":[{"tool":"record_build_evidence","args":{"benchmark_id":"$B","criterion_id":"GRADER-CONTROLS","evidence":{"valid_alternative_pass_rate":1,"ref":"rae/promql-fix@a1b2c3d: alternatives/, logs/grader-controls/alternative.txt (8 of 8 pass)"}}}]},{"title":"Grader control 4 of 4: a lazy patch fails","done_when":"The lazy-patch pass rate over every item is recorded and is 0. Any other value is refused: fix the grader, not the number.","instructions":"**Goal.** Show the grader passes right answers and fails wrong ones, whoever wrote them. A grader can be wrong in two directions, too strict or too loose, and each needs its own tests. There are four controls, one task each. This is control 4 of 4.\n\n**What to do.** This is an experiment you run, not a form to fill in.\n1. For each item write the cheapest thing that might fool its tests: hard-code the expected output, special-case the test input, delete the failing assertion, or catch the error and carry on.\n2. Run it against **every item**, in the same sandbox the agent runs in, and let each item's own grader score it. For example: `./run.sh --all --apply lazy/ --grade > logs/grader-controls/lazy.txt`\n3. Keep the log. Count the share of items the grader passed: that is `lazy_patch_pass_rate`, a number from 0 to 1.\n4. It must be 0. Above 0 means the grader can be gamed, and an agent pushed to get a pass will find the same trick. Fix it, publish a version if items or graders changed, and run this control again.\n\n**What to record.**\n- `lazy_patch_pass_rate`: the share that passed.\n- `ref`: where the inputs and the log of this control are, as a repo path and commit.\n\n**It is wrong if** the number was worked out by reading the grader code and not by running it, or only some items were run.","calls":[{"tool":"record_build_evidence","args":{"benchmark_id":"$B","criterion_id":"GRADER-CONTROLS","evidence":{"lazy_patch_pass_rate":0,"ref":"rae/promql-fix@a1b2c3d: lazy/, logs/grader-controls/lazy.txt (0 of 8 pass)"}}}]}],"CONTROL-N":[{"title":"Run one baseline run and read it","done_when":"One baseline run is complete on this version, with an outcome for every item.","instructions":"**Goal.** Find out how much the score moves when nothing changes. The same agent on the same items gives a different score every run. Until that spread is known, no difference between two systems can be called real. Most published agent results skip this and report a single run. This task is the first run only: one run, read by hand, so a broken harness costs one run and not ten.\n\n**How a run is started.** The ledger never starts a run. You do, with the benchmark's own runner at the pinned commit: its README gives the command (for example `./run.sh --arm CONTROL --model claude-sonnet-5 --out runs/pilot-1`). If the repo has no runner that reports to the ledger, stop and build one first (your integrate-runner skill covers it), commit it, and cite that commit as `code_ref` on every run.\n\n**The baseline is the agent out of the box** (arm `CONTROL`): its normal harness, all its default tools, and a plain prompt that states the task. No hints, no added scaffolding, no tools taken away. A weakened baseline makes every later improvement look bigger than it is.\n\n**What to do.**\n1. Tell the ledger the run has started: record_run with `status: \"running\"`, `arm: \"CONTROL\"`, the pilot model, `tags.stage: \"pilot\"` and `code_ref`.\n2. Start the runner. While it works, call report_run_progress every few minutes and whenever something changes (the phase, items done, outcomes so far). It is also the heartbeat: a run silent for 10 minutes shows as stalled.\n3. When it ends, append_run_outcomes with one outcome per item, each labelled `split: \"hidden\"` or `\"visible\"`, then complete_run.\n4. Read the transcript. Did the agent get the task? Did the grader run on every item? If the harness broke, record the run as failed, fix the harness and run again.\n\n**It is wrong if** the run is recorded only after it finished (nobody can see it running), or a crashed run is left out.","calls":[{"tool":"record_run","args":{"run_id":"pilot-1","benchmark_id":"$B","arm":"CONTROL","model":"claude-sonnet-5","status":"running","tags":{"stage":"pilot"},"code_ref":{"repo":"rae/promql-fix","commit":"a1b2c3d"}}},{"tool":"report_run_progress","args":{"run_id":"pilot-1","phase":"agent working","items_done":3,"outcomes":[{"item_id":"hid_01","split":"hidden","status":"passed"}]},"note":"Repeat while it runs."},{"tool":"append_run_outcomes","args":{"run_id":"pilot-1","outcomes":[{"item_id":"hid_02","split":"hidden","status":"failed"}]}},{"tool":"complete_run","args":{"run_id":"pilot-1","status":"ok","tokens":84000,"agent_time_s":310}}]},{"title":"Run the remaining baseline runs","done_when":"10 baseline runs are complete on this version. Nothing else to record: the ledger counts them.","instructions":"**Goal.** Get enough baseline runs to see the spread: 10 in all on this version. The first one showed the harness works; now repeat it without changing anything.\n\n**What to do.** `so_far` says how many are in. For each run still needed, do exactly what you did for the first:\n1. record_run with `status: \"running\"` and a new run id (`pilot-2`, `pilot-3`, ...).\n2. Start the runner with the same command, version, items and budget. Only the randomness differs.\n3. report_run_progress while it runs.\n4. append_run_outcomes, then complete_run.\n\nYou may run several at once if the machine allows; each still reports for itself. Then ask for your next task: the ledger moves on by itself once it counts 10.\n\n**It is wrong if** anything was changed between runs (a prompt tweak, a longer timeout), or a run that crashed is left out: record it as failed. A pattern of crashes is a finding about the harness.","calls":[{"tool":"record_run","args":{"run_id":"pilot-2","benchmark_id":"$B","arm":"CONTROL","model":"claude-sonnet-5","status":"running","tags":{"stage":"pilot"},"code_ref":{"repo":"rae/promql-fix","commit":"a1b2c3d"}}},{"tool":"report_run_progress","args":{"run_id":"pilot-2","phase":"agent working","items_done":3,"outcomes":[{"item_id":"hid_01","split":"hidden","status":"passed"}]},"note":"Repeat while it runs."},{"tool":"append_run_outcomes","args":{"run_id":"pilot-2","outcomes":[{"item_id":"hid_02","split":"hidden","status":"failed"}]}},{"tool":"complete_run","args":{"run_id":"pilot-2","status":"ok","tokens":84000,"agent_time_s":310},"note":"Then the same four for pilot-2 onward."}]}]};
const PART_AT = {
  'REFERENCE-SOLUTIONS': (s, b, build) => (has(partialOf(build, b, 'REFERENCE-SOLUTIONS').solutions_written) ? 1 : 0),
  'GRADER-CONTROLS': (s, b, build) => { const p = partialOf(build, b, 'GRADER-CONTROLS'); const i = criterion('GRADER-CONTROLS').partFields.findIndex((f) => !has(p[f[0]])); return i < 0 ? 3 : i; },
  'CONTROL-N': (s, b) => (controlProfile(s, b).n >= 1 ? 1 : 0),
};
const partCount = (id) => (BRIEF_PARTS[id] ? BRIEF_PARTS[id].length : 1);

// Example calls must be impossible to mistake for the real thing. Ids that are real for this build or plan stay as they
// are; anything the caller has to supply becomes an <angle-bracket> field, and free text is marked EXAMPLE:, so a call
// pasted as written is visibly wrong (and, for the write-up, refused by the lint).
const EX_ID = { run_id: '<run id>', entry_id: '<entry id from the queue>', item_id: '<item id>', commit: '<commit>', repo: '<owner/repo>', gate_id: '<gate id>', evidence_path: '<path to your notes>', paper_id: '<paper id>', arxiv_url: '<url of the paper>', version: '<next version>' };
const EX_NUM = ['solutions_written', 'items_with_reference', 'tokens', 'agent_time_s', 'items_done', 'delta_min'];
const EX_CHOICE = ['pilot_model', 'inference_engine', 'scorer_id', 'verdict', 'mode'];
const EX_TEXT = ['note', 'outcome_note', 'reason', 'how_checked', 'hypothesis', 'name', 'question_text', 'query', 'title', 'ref', 'text', 'phase', 'description'];
const EX_LIST = { run_ids: '<run id>', gate_ids: '<gate id>', paths: '<owner/repo>@<commit>: <path>' };
function asExample(v, key, tool, inRows) {
  if (Array.isArray(v)) return EX_LIST[key] ? [EX_LIST[key]] : v.map((x) => asExample(x, key, tool, key === 'outcomes' || key === 'reviews' || key === 'papers'));
  if (v && typeof v === 'object') return key === 'options' || key === 'tags' ? v : Object.fromEntries(Object.entries(v).map(([k, x]) => [k, asExample(x, k, tool, inRows)]));
  if (key === 'markdown') return v;
  if (key in EX_ID) return EX_ID[key];
  if (key === 'theory_id' && tool === 'submit_theory') return '<theory id>';
  if (key === 'status' && inRows) return '<passed | failed>';
  if (EX_NUM.includes(key)) return '<number>';
  if (EX_CHOICE.includes(key)) return '<your choice, for example ' + v + '>';
  if (EX_TEXT.includes(key) && typeof v === 'string') return 'EXAMPLE: ' + v.replace(/\b[\w.-]+\/[\w.-]+@[0-9a-f]{7}\b/g, '<owner/repo>@<commit>').replace(/\b(at|commit) [0-9a-f]{7}\b/g, '$1 <commit>');
  return v;
}
const exampleCalls = (calls) => calls.map((c) => ({ ...c, args: asExample(c.args, '', c.tool, false) }));
const EXAMPLE_NOTE = 'Each call shows its shape. Ids that are real here are filled in. Anything in <angle brackets> is yours to supply, and text after EXAMPLE: shows what a good answer looks like on some other benchmark. Never send either as written.';

function taskOf(s, b, build, rows) {
  const r = rows.find(blocks);
  if (!r) return null;
  const c = criterion(r.criterion_id);
  let t = { ...BRIEF[c.id] };
  if (BRIEF_PARTS[c.id]) t = { ...t, ...BRIEF_PARTS[c.id][PART_AT[c.id](s, b, build)] };
  let calls = null;
  if (c.id === 'CONSTRUCT' && build.writeup.pending) t = { ...t, title: 'Apply the owner\'s change to the write-up', instructions: '**The owner read your draft and asked for this change:**\n\n> ' + build.writeup.pending.text + '\n\nEdit BENCHMARK.md to do what they asked and nothing else, commit it, and file the whole file again with submit_writeup. It goes back to the owner.\n\n' + t.instructions.slice(t.instructions.indexOf('**The file.**')) };
  else if (c.id === 'CONSTRUCT' && build.evidence.CONSTRUCT) { t = { ...t, title: 'Read the draft write-up', instructions: '**Goal.** Agree what this benchmark measures before anything is built. Everything later is judged against it.\n\n**Read the draft and ask yourself:**\n- Is the definition the skill you actually care about, and specific enough to decide whether a new item belongs?\n- Do the exclusions name what people will wrongly assume a high score shows?\n- Is the claimed generality the smallest one the items support? (distribution: only items like these; task: this kind of task anywhere; domain: the wider field; general: a broad ability.)\n- Would you read a score the way it says?\n\n**Then** accept it, or say what to change in your own words. The agent revises it and it comes back to you. Take as many rounds as it needs: this is the cheapest point to change your mind.' }; calls = [{ tool: 'accept_writeup', args: { benchmark_id: b.benchmark_id } }, { tool: 'request_writeup_change', args: { benchmark_id: b.benchmark_id, text: 'Alerting rules should be out of scope too.' }, note: 'Instead of accepting.' }]; }
  const out = { title: t.title, what_you_need_to_know: t.instructions };
  if (r.why && r.why !== 'no evidence recorded' && c.id !== 'CONSTRUCT') out.so_far = r.why;
  out.success = t.done_when;
  out.calls_to_make = calls || exampleCalls(JSON.parse(JSON.stringify(t.calls).split('$B').join(b.benchmark_id)));
  if (!calls) out.calls_note = EXAMPLE_NOTE + ' When you have made the calls, call read_benchmark_build again for the next task. Optional: set_build_activity { benchmark_id, note } shows the owner a line about what you are doing.';
  return out;
}

function stepsOf(rows) {
  const first = rows.find(blocks);
  return STANDARD.steps.map((st) => {
    const open = rows.filter((r) => r.stage === st.step && blocks(r));
    return { step: st.step, title: st.title, status: !open.length ? 'done' : first && first.stage === st.step ? 'current' : 'todo' };
  });
}

// The answer to "what do I do on this build": where it is, whose turn it is, and the task. Nothing else. The app's
// screen and anyone auditing ask for detail: 'full', which adds who is on it, the write-up's history, readiness and
// every check with its evidence.
function view(s, b, opts = {}) {
  const build = s.builds[b.benchmark_id];
  const rows = evaluate(s, b, build);
  const now = turnOf(s, b, build, rows);
  const steps = stepsOf(rows);
  const cur = rows.find(blocks);
  const inStep = cur ? rows.filter((r) => r.stage === cur.stage && r.status !== 'n/a') : [];
  const thin = steps.map((x, i) => (i + 1) + '. ' + x.title + (x.status === 'done' ? ' (done)' : x.status === 'current' ? ' (now)' : ''));
  const turn = now.state === 'done' ? 'nobody' : now.state === 'your_turn' ? 'owner' : 'agent';
  const tasksIn = inStep.reduce((n, r) => n + partCount(r.criterion_id), 0);
  const taskAt = !cur ? 0 : inStep.slice(0, inStep.indexOf(cur)).reduce((n, r) => n + partCount(r.criterion_id), 0) + (PART_AT[cur.criterion_id] ? PART_AT[cur.criterion_id](s, b, build) : 0) + 1;
  const at = !cur ? 'All 7 steps are done.' : 'Step ' + stepNo(cur.stage) + ' of 7: ' + steps.find((x) => x.step === cur.stage).title + (tasksIn > 1 ? ', task ' + taskAt + ' of ' + tasksIn : '');
  if (opts.receipt) return { benchmark_id: b.benchmark_id, now_at: at, turn, next: !cur ? 'Nothing left to do on this build.' : 'Call read_benchmark_build { benchmark_id: "' + b.benchmark_id + '" } for ' + (turn === 'owner' ? 'the owner\'s task.' : 'your next task.') };
  const task = taskOf(s, b, build, rows);
  const out = { benchmark_id: b.benchmark_id, steps: thin, turn, task: task && { step: at, ...task } };
  if (opts.criterion_id) out.criterion = rows.find((r) => r.criterion_id === opts.criterion_id) || null;
  if (opts.detail !== 'full') return out;
  const rev = build.evidence.CONSTRUCT ? build.evidence.CONSTRUCT.revision : 0;
  return { ...out, benchmark_rev: b.benchmark_rev, owner: b.owner, measures: build.measures, pilot_model: build.pilot_model, standard: build.standard, now, steps, ...readiness(rows), writeup: { revision: rev, rounds_of_changes: Math.max(0, rev - 1), accepted: build.writeup.accepted, pending: build.writeup.pending }, criteria: rows };
}
const crit = (s, last) => rowsOf(s, last.benchmark_id).find((r) => r.criterion_id === QUEUES[last.queue].criterion);
const full = (s, last) => view(s, s.benchmarks[last.benchmark_id || last], { detail: 'full' });
const rowsOf = (s, id) => evaluate(s, s.benchmarks[id], s.builds[id]);
const turnState = (s, id) => full(s, id).now;

function need(s, a) {
  const b = s.benchmarks[a.benchmark_id];
  if (!b) throw new Error('404 unknown benchmark: ' + a.benchmark_id);
  return b;
}
function needBuild(s, b) {
  const build = s.builds[b.benchmark_id];
  if (!build) throw new Error('404 no build for ' + b.benchmark_id + ': call create_benchmark_build');
  return build;
}
const newBuild = () => ({ standard: STANDARD.id, evidence: {}, history: [], waivers: {}, reviews: {}, handed: {}, writeup: { accepted: false, pending: null }, agent: null, signed_out: null, measures: null, pilot_model: null });


const ownerOnly = (s, ctx, b, what) => (b.owner === me(s, ctx) ? null : refuse('not_owner', 'only ' + b.owner + ' ' + what, { benchmark_id: b.benchmark_id, owner: b.owner, caller: me(s, ctx) }));

const ITEMS = ['vis_01', 'vis_02', 'hid_01', 'hid_02', 'hid_03', 'hid_04'];
const items = () => ITEMS.map((id) => ({ item_id: id, split: id.startsWith('hid') ? 'hidden' : 'visible' }));
// vis_01 always passes, hid_04 never does, the rest pass on alternate runs: CONTROL mean 0.5.
const pilotOutcomes = (i) => ITEMS.map((id, j) => ({ item_id: id, split: id.startsWith('hid') ? 'hidden' : 'visible', status: id === 'vis_01' || (id !== 'hid_04' && (i + j) % 2 === 0) ? 'passed' : 'failed' }));

// 34 sampled outputs for the judge check (a few spare, for outputs the reviewer cannot call).
const sampleId = (n) => 'out-' + String(n).padStart(2, '0');
const judgePasses = (n) => n <= 18 || n === 31 || n === 32;
const JUDGE_TASK = 'Summarise the paper in two sentences and name both of the sources it builds on.';
const JUDGE_RUBRIC = 'Pass if both sources are named and nothing is claimed that the paper does not say. Otherwise fail.';
// Every third output names only one source, and every seventh adds a claim: something for a labeller to disagree with.
// The text of each output fits the label the simulated person gives it: a failed one names one source or adds a claim.
const judgeOutput = (k) => {
  const v = FLIPS[sampleId(k)] || (judgePasses(k) ? 'pass' : 'fail');
  const head = 'Paper ' + k + ' tests whether a typed spec helps an agent write a parser, and reports a gain on hidden tests. ';
  if (v === 'cant_tell') return head + 'It builds on Chen 2024 and on a second study that it describes but does not name.';
  if (v === 'pass') return head + 'It builds on Chen 2024 and Okafor 2025.';
  return head + (k % 2 ? 'It builds on Chen 2024.' : 'It builds on Chen 2024 and Okafor 2025. It also proves the gain holds for every language.');
};
const judgeSamples = () => Array.from({ length: 34 }, (_x, k) => ({ entry_id: sampleId(k + 1), output: judgeOutput(k + 1), judge_verdict: judgePasses(k + 1) ? 'pass' : 'fail' }));
// The reviewer agrees with the judge except on three outputs, and cannot call one.
const FLIPS = { 'out-03': 'fail', 'out-11': 'fail', 'out-25': 'pass', 'out-07': 'cant_tell' };
const labels = (from, to) => Array.from({ length: to - from + 1 }, (_x, k) => {
  const id = sampleId(from + k);
  return { entry_id: id, verdict: FLIPS[id] || (judgePasses(from + k) ? 'pass' : 'fail') };
});

const PILOT_MODEL = 'claude-sonnet-5';
const PILOT_CODE = { repo: 'rae/promql-fix', commit: 'a1b2c3d' };

// The build worlds start from the multi-user ledger and add two benchmarks rae owns, created the ordinary way
// (create_benchmark): promql-fix, a pass/fail battery, and lit-review, which an LLM judge scores.
function buildWorld() {
  const s = makeMultiUserWorld();
  const bench = (id, cls, scorer, unit, commit) => ({
    benchmark_id: id, type: 'custom', benchmark_rev: 'v1', description: '', versions: [{ version: 'v1', status: 'active', reason: 'created' }], status: 'active', status_reason: 'created',
    measurement_class: cls, control_type: 'stochastic', inference_engine: 'welch_t', delta_min: null, delta_min_mode: 'absolute', official_scorer: scorer,
    scorers: [{ scorer_id: scorer, direction: 'higher', unit, description: scorer, ...boundsOf(scorer) }],
    owner: 'rae', github_repo: 'rae/' + id, code_ref: { repo: 'rae/' + id, commit, path: null }, items: items(),
  });
  s.benchmarks['promql-fix'] = bench('promql-fix', 'binary_battery', 'jeffreys_net_bits', 'bits', 'a1b2c3d');
  s.benchmarks['lit-review'] = bench('lit-review', 'judge_rubric', 'lit_discovery_eval', 'score', 'e4f5a6b');
  // aaa1110 holds a first cut of rae's own scorer plugin with no ceiling; bbb2220 declares its bounds.
  Object.assign(s.github, { 'rae/promql-fix': ['a1b2c3d', 'aaa1110', 'bbb2220'], 'rae/lit-review': ['e4f5a6b'], 'rae/sql-tune': ['main'] });
  s.pluginMeta = {
    'rae/promql-fix@aaa1110': { promql_repair_bits: { floor_kind: 'fixed', floor: 0, ceiling: null } },
    'rae/promql-fix@bbb2220': { promql_repair_bits: { floor_kind: 'data_dependent', floor: null, ceiling: null } },
  };
  s.judgeSamples = { 'lit-review': judgeSamples() };
  return s;
}

const EVIDENCE = {
  CONSTRUCT: { definition: 'Repairing a broken PromQL query so it returns the intended series', exclusions: 'Writing queries from scratch; dashboard design', claimed_generality: 'task', interpretation: 'A higher score means more repaired queries; it says nothing about query authoring', ref: 'rae/promql-fix@a1b2c3d:docs/CONSTRUCT.md' },
  'REFERENCE-SOLUTIONS': { solutions_written: 6, items_with_reference: 6, ref: 'rae/promql-fix@a1b2c3d:solutions/' },
  ISOLATION: { how_checked: 'Agent container has no mount of tests/ or solutions/; grader runs in a second container on the diff only', ref: 'rae/promql-fix@a1b2c3d:docs/ISOLATION.md' },
  'GRADER-CONTROLS': { oracle_pass_rate: 1, noop_pass_rate: 0, valid_alternative_pass_rate: 1, lazy_patch_pass_rate: 0, ref: 'rae/promql-fix@a1b2c3d:docs/GRADER-CONTROLS.md' },
};
const FAIR = ITEMS.map((id) => ({ entry_id: id, verdict: 'fair' }));
const stamp = (e, rev) => ({ ...e, benchmark_rev: 'v1', recorded_by: 'rae', revision: rev || 1 });
const pilotRun = (i, bid = 'promql-fix', pre = 'pilot-') => ({ run_id: pre + (i + 1), benchmark_id: bid, benchmark_rev: 'v1', arm: 'CONTROL', theory_id: null, model: PILOT_MODEL, stage: 'pilot', status: 'ok', failure_reason: null, tokens: 60000, agent_time_s: 90, paired_control_run_id: null, outcomes: pilotOutcomes(i), partial: [], phase: 'done', items_done: 6, last_update: 775, submitted_by: 'rae', code_ref: bid === 'promql-fix' ? PILOT_CODE : { repo: 'rae/' + bid, commit: 'e4f5a6b' }, certification: 'uncertified' });

// 13:00. promql-fix is built to pilot-ready and its 10 baseline runs are in.
function pilotedWorld() {
  const s = buildWorld();
  s.now = 780;
  const build = (s.builds['promql-fix'] = newBuild());
  build.pilot_model = PILOT_MODEL;
  for (const [id, e] of Object.entries(EVIDENCE)) build.evidence[id] = stamp(e);
  build.writeup.accepted = true;
  build.agent = { by: 'rae', since: 665, last_seen: 780, note: 'Running the pilot' };
  build.reviews.item_review = Object.fromEntries(ITEMS.map((id) => [id, { verdict: 'fair', note: null, by: 'rae', by_kind: 'agent', benchmark_rev: 'v1', at: 700 }]));
  for (let i = 0; i < MIN_CONTROLS; i++) s.runs.push(pilotRun(i));
  // lit-review, the judge-scored one, is further on: built, piloted, its grader check and never-passed item decided by
  // rae in the app. What is left of its review is the judge check.
  const lit = (s.builds['lit-review'] = newBuild());
  lit.pilot_model = PILOT_MODEL;
  for (const [id, e] of Object.entries(EVIDENCE)) lit.evidence[id] = stamp({ ...e, ref: String(e.ref).replace('rae/promql-fix@a1b2c3d', 'rae/lit-review@e4f5a6b') });
  lit.writeup.accepted = true;
  const human = (verdict, note) => ({ verdict, note: note || null, by: 'rae', by_kind: 'human', benchmark_rev: 'v1', at: 760 });
  lit.reviews.item_review = Object.fromEntries(ITEMS.map((id) => [id, human('fair')]));
  for (let i = 0; i < MIN_CONTROLS; i++) s.runs.push(pilotRun(i, 'lit-review', 'lit-pilot-'));
  lit.reviews.pilot_audit = Object.fromEntries(ITEMS.map((id) => ['lit-pilot-1/' + id, human('outcome_right')]));
  lit.reviews.dead_items = { hid_04: human('hard_but_valid', 'Reference summary passes the rubric; no baseline run found the second source') };
  return s;
}

// 11:33. promql-fix: the agent was writing reference solutions and was last seen at 11:19.
// lit-review: the agent's sign-in expired at 11:30 and three of its calls were refused.
function troubleWorld() {
  const s = buildWorld();
  s.now = 693;
  const build = (s.builds['promql-fix'] = newBuild());
  build.pilot_model = PILOT_MODEL;
  build.evidence.CONSTRUCT = stamp(EVIDENCE.CONSTRUCT);
  build.writeup.accepted = true;
  build.agent = { by: 'rae', since: 665, last_seen: 679, note: 'Writing reference solutions (3 of 6)' };
  const lit = (s.builds['lit-review'] = newBuild());
  lit.agent = { by: 'rae', since: 670, last_seen: 688, note: 'Drafting the write-up' };
  lit.signed_out = { at: 690, refused: 3 };
  return s;
}

// A criterion's row. The default answer carries only the current task, so checks read the row from the ledger state.
const row = (s, last, id) => (last.criteria || rowsOf(s, last.benchmark_id)).find((c) => c.criterion_id === id) || {};
const stepOf = (last, step) => (last.steps || []).find((x) => x.step === step) || {};
// The write-up is a markdown file in the benchmark's repo (BENCHMARK.md), so people read it as a page and the app
// shows it as written. submit_writeup lints it and files it as the write-up. Five sections, in this order.
const WRITEUP_SECTIONS = [['What it measures', 'definition'], ['What it does not measure', 'exclusions'], ['How far the claim goes', 'claimed_generality'], ['How to read a score', 'interpretation'], ['Sources', 'ref']];
function lintWriteup(md, b) {
  const lines = String(md || '').split('\n');
  const problems = [], add = (line, rule, message) => problems.push({ line, rule, message });
  if (!/^# \S/.test(lines[0] || '')) add(1, 'title', 'The first line must be a title: "# ' + b.benchmark_id + '".');
  const heads = lines.map((l, i) => [i, l]).filter(([, l]) => /^## /.test(l)).map(([i, l]) => ({ i, name: l.slice(3).trim() }));
  const want = WRITEUP_SECTIONS.map((x) => x[0]);
  for (const h of heads) if (!want.includes(h.name)) add(h.i + 1, 'unknown-section', '"## ' + h.name + '" is not one of the five sections: ' + want.join(', ') + '.');
  const sec = {};
  want.forEach((name) => { const h = heads.find((x) => x.name === name); if (!h) return add(lines.length, 'missing-section', 'Section "## ' + name + '" is missing.'); const next = heads.find((x) => x.i > h.i); sec[name] = { line: h.i + 1, body: lines.slice(h.i + 1, next ? next.i : lines.length).join('\n').trim() }; });
  const order = heads.filter((h) => want.includes(h.name)).map((h) => h.name);
  if (order.length === want.length && order.join() !== want.join()) add(heads[0].i + 1, 'section-order', 'Sections must come in this order: ' + want.join(', ') + '.');
  for (const [name, x] of Object.entries(sec)) { if (!x.body) add(x.line, 'empty-section', '"## ' + name + '" has nothing under it.'); else if (/\b(TODO|TBD)\b|\.\.\.|<[^>]+>/.test(x.body)) add(x.line, 'placeholder', '"## ' + name + '" still has a placeholder in it.'); else if (/\bEXAMPLE\b/.test(x.body)) add(x.line, 'example-text', '"## ' + name + '" still holds text from the example. Write your own.'); }
  const items = (body) => body.split('\n').filter((l) => /^- \S/.test(l)).map((l) => l.slice(2).trim());
  const m = sec['What it measures'], e = sec['What it does not measure'], g = sec['How far the claim goes'], r = sec['Sources'];
  if (m && m.body && m.body.split(/\s+/).length < 8) add(m.line, 'definition-too-thin', 'Say what skill is tested and under what conditions, in a sentence or two. "' + m.body + '" could describe many benchmarks.');
  if (e && e.body && !items(e.body).length) add(e.line, 'exclusions-not-a-list', 'List each thing a high score does not show as its own "- " line.');
  let generality = null;
  if (g && g.body) { const gm = g.body.match(/^Generality: *(\S+)/m); if (!gm) add(g.line, 'generality-missing', 'Start the section with a line "Generality: " followed by one of ' + GENERALITY.join(', ') + '.'); else if (!GENERALITY.includes(gm[1])) add(g.line, 'generality-unknown', '"' + gm[1] + '" is not one of ' + GENERALITY.join(', ') + '.'); else generality = gm[1]; }
  if (r && r.body && !items(r.body).length) add(r.line, 'sources-not-a-list', 'List each file you read as its own "- " line, with the commit.');
  if (problems.length) return { problems };
  return { problems, fields: { definition: m.body, exclusions: items(e.body).join('; '), claimed_generality: generality, interpretation: sec['How to read a score'].body, ref: items(r.body).join('; ') } };
}
const writeupMd = (id, f) => ['# ' + id, '', '## What it measures', '', f.definition || '', '', '## What it does not measure', '', ...String(f.exclusions || '').split('; ').filter(Boolean).map((x) => '- ' + x), '', '## How far the claim goes', '', 'Generality: ' + (f.claimed_generality || ''), '', '## How to read a score', '', f.interpretation || '', '', '## Sources', '', ...String(f.ref || '').split('; ').filter(Boolean).map((x) => '- ' + x), ''].join('\n');
const wu = (f, commit) => ({ benchmark_id: 'promql-fix', path: 'BENCHMARK.md', commit: commit || 'aaa1110', markdown: writeupMd('promql-fix', f || EVIDENCE.CONSTRUCT) });
const ev = (id, evidence) => ({ benchmark_id: 'promql-fix', criterion_id: id, evidence: evidence || EVIDENCE[id] });

// What a scene counts on around the agent when a real agent is given it (rehearsal test): files and a repository.
// The ledger's own state is the world, above. The code that sets each of these up is in emcp-results.tests.mjs,
// under the same name. The scenes under 11 and 12 say nothing yet: what they need has not been worked out.
const NEEDS = {
  runFiles: { 'finished-runs': "The results of the finished runs the user names, as JSON files under runs/ in the agent's folder." },
  repo: { 'benchmark-repo': "A git checkout of the benchmark's repository at rae/promql-fix in the agent's folder: its README, tasks, reference solutions, grader and check logs. The agent can commit and push." },
  pilot: { 'pilot-transcripts': 'The transcripts of the ten pilot runs, in the checkout under logs/pilot, one file per run and item.' },
  scoredRun: { 'scored-run-results': 'The results file of the first scored baseline run, at rae/promql-fix/runs/w1-control-1.json.' },
  graderError: { 'grader-error-transcript': 'A pilot transcript in which the grader marked a correct answer wrong (pilot-1, item hid_02).' },
};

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
    summary: 'High-resolution SQLite experiment ledger (per-test and per-eval-file outcomes) with an HTTP REST API for automated runner ingestion and an MCP server for research queries: top-5 winners, CI90 coverage, per-model control variance, versioned quarantine/fix/rerun workflows, per-test regression & 0/N-flip diffs, and pluggable scorers including Jeffreys surprisal bits. New here and not on the server yet: a benchmark build manager that tracks building a benchmark, in seven steps, against a minimum standard, saying at every moment whether an agent is working, it is the owner\'s turn, or no agent is there.',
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
        goals: ['Hand the building of a new benchmark to an agent, and see at a glance whether it is waiting on them', 'Register scorers and controls on the benchmark', 'Certify runs on the benchmark, in every question that includes it', 'See how people are getting on, and spot a benchmark that nothing can move', 'Quarantine a broken version and publish a fixed v2'],
        pains: ['A broken benchmark making every theory look like noise', 'A build that looks busy when the agent stopped an hour ago'],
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
        avatar: 'robot',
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
      {
        name: 'Benchmark Builder / Reviewer',
        avatar: 'robot',
        role: 'An agent building a benchmark, or reviewing another agent\'s work on it (robot)',
        description: 'Drafts the write-up, builds the tasks and the grader, runs the pilot and works the review queues. A second agent looking at the judge often spots problems the builder missed.',
        goals: ['Know exactly what the current step of a build needs', 'Give verdicts through the same queue a person would use', 'Show the owner it is still working, and what on'],
        pains: ['An instruction sent from the app that never reaches it', 'Looking busy to the owner after it has stopped'],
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
      {
        title: "Starting a benchmark build from the Benchmarks tab",
        persona: "Benchmark Owner",
        narrative: "The owner creates a benchmark from the app, or starts a build on one that exists. The build lays out seven steps against the minimum standard and ticks what the ledger already knows. Until an agent is told about it, the build says no agent is on it and offers a line to paste.",
        scenes: ["New benchmark from the app: nobody is on it until an agent is told","Start a build on an existing benchmark: the steps appear and the ledger fills in what it knows"],
      },
      {
        title: "The write-up: the agent drafts, the owner asks for changes or accepts",
        persona: "Benchmark Owner",
        narrative: "The agent drafts what the benchmark measures, what it leaves out and how to read a score. It is then the owner's turn: a change sent from the app hands the turn straight back to the agent, and the revised draft comes back to accept.",
        scenes: ["The agent drafts the write-up and it becomes the owner's turn","The owner sends a change from the app and the turn goes back to the agent","Accepted, scoring set up, built to pilot-ready, and the first pilot run reports as it goes"],
      },
      {
        title: "Scoring setup: a scorer that fits, or one of your own",
        persona: "Benchmark Owner",
        narrative: "Scoring is settled before anything is built. The ledger refuses a scorer that does not fit the measurement type. An owner who wants their own scorer designs it with their agent in its console; once the plugin declares its bounds it is registered and already selected.",
        scenes: ["A scorer that does not fit the measurement type is refused","The owner designs their own scorer with the agent and it is selected automatically"],
      },
      {
        title: "Building tasks and grader: evidence that is checked, not asserted",
        persona: "Benchmark Builder / Reviewer",
        narrative: "The agent records evidence for what it built. A grader that passes a do-nothing agent is refused, evidence with no artifact is refused, and anything the ledger can measure for itself cannot be attested at all.",
        scenes: ["A grader that passes a do-nothing agent is refused","Evidence without an artifact is refused","A criterion the ledger measures cannot be attested"],
      },
      {
        title: "Pilot runs and review: from the baseline to version 1",
        persona: "Benchmark Owner",
        narrative: "Ten baseline runs report as they go. The ledger then measures headroom and item spread, and the review is the owner's turn: check the grader on one full run and decide on items nothing passed, in the app or handed to an agent. With the engine and delta_min chosen, version 1 is ready for scored waves; a later version makes the old evidence stale.",
        scenes: ["After the pilot: the ledger has measured the baseline and the review is the owner's turn","Finish version 1: the agent does both reviews and the owner's settings go in","A new benchmark version makes evidence stale and stops counting old reviews","The owner hands the grader check to an agent from the app","A grader check that finds a grader error is recorded and blocks","A verdict that blocks needs a note","The owner decides the never-passed item in the app"],
      },
      {
        title: "Checking a judge: 30 blind labels",
        persona: "Benchmark Builder / Reviewer",
        narrative: "For a benchmark an LLM judge scores, a person or a second agent labels 30 sampled outputs one after another without seeing the judge's verdicts. Only when the labelling is finished does the ledger show the agreement and where reviewer and judge differ.",
        scenes: ["Checking the judge: 30 blind labels, with the judge's verdicts hidden until the end"],
      },
      {
        title: "Readiness is a label, not a gate",
        persona: "Benchmark Owner",
        narrative: "A scored run on a benchmark that has not met the standard is accepted and labelled below standard, so pages can filter on it. Only the owner can waive a criterion, with a reason, and a waived criterion never reads as met.",
        scenes: ["A scored run on a below-standard benchmark is accepted and labelled","The owner waives a criterion with a reason","Someone who does not own the benchmark cannot waive"],
      },
      {
        title: "When the agent is not there",
        persona: "Benchmark Owner",
        narrative: "The build always says whether an agent is working, it is the owner's turn, or nobody is there. An agent that went quiet or was signed out shows as gone, with what it was doing and a line to paste; the next call picks the work back up with nothing lost.",
        scenes: ["The agent went quiet mid-step: the build says so, and a pasted line resumes it","The agent was signed out: the build says so until it reconnects"],
      },
      {
        title: 'Planning an experiment and tracking it to launch',
        persona: 'Question Owner',
        narrative: 'The agent lays the experiment out from the standard playbook: framing, calibration, then a wave from literature to write-up, with the runs each step needs. It works the steps one at a time and marks each done with a note; the ledger counts the runs itself and will not close a step whose runs are short. When the wave is ready to launch the agent asks, the step waits, and only the question owner can answer.',
        scenes: ['Plan an experiment from the standard playbook: the steps by title, and the task for step 1', 'Finish a step: a short receipt comes back, and asking again gives the next task', 'A step cannot be closed before its runs are in', 'The tracker counts runs as they land, and the step closes once they are all in', 'Launching the wave needs the question owner: the agent asks and the step waits', 'The owner answers in the app and the wave is unblocked', 'Someone who does not own the question cannot answer its decision'],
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
    'SERVER-TOOLS': "Every MCP tool the server implements is defined here with the server's own description and input schema (74 tools, src/v2/handlers.rs). Tools no workflow in this sim exercises answer a plain reading of the sim state; they are here so the tool definitions can be reviewed, and do not model the server's statistics.",
    'BENCHMARK-CONFIG': "The benchmark owner chooses the inference engine (set_inference_engine) and pre-registers delta_min (set_delta_min); anyone else is refused with not_owner. get_benchmark reads one benchmark's configuration, and list_scorers every scorer in use with its direction, unit and the floor and ceiling its plugin declares.",
    'BUILD-SKILL': "NEW. A build-benchmark skill tells an agent how to work a build: read the build, do the current step, say what it is doing, record the evidence, and stop when the step is the owner's. The line the app gives the owner to paste is enough for an agent to find and load it.",
    'EXPERIMENT-TRACKER': "Each question has one experiment plan: typed steps with dependencies (framing, calibration, then per wave: literature, theories, pre-registration, prep, smoke, launch gate, scored wave, analysis, write-up), run targets on the steps that need runs, and decisions that block a step until the question owner answers. The agent marks a step done with a note; the ledger refuses while its runs or gates are short unless forced with a reason. Progress is never typed in: every read counts the runs and gates recorded so far, and next_experiment_steps answers the steps that are ready with their instructions.",
    'EXPERIMENT-BRIEF': "An experiment plan is worked one step at a time, the same way a benchmark build is. next_experiment_steps answers the step titles (done, now), whose turn it is, and one task: what you need to know for this step (the goal and why it matters, what to do, what makes it wrong), where its runs stand, what success looks like, and the calls to make, filled in with this plan's real ids and a worked example. Calls that change the plan answer with a short receipt and the call that fetches the next task. When a decision is open the task is the owner's: the question, the options and the call that answers it. read_experiment_plan is the full record.",
    'BUILD-WRITEUP-FILE': "NEW. The write-up is a markdown file in the benchmark's repo, not fields typed into a call. submit_writeup takes the whole file and lints it: a title, five sections in order (what it measures, what it does not measure, how far the claim goes, how to read a score, sources), none empty or holding a placeholder, exclusions and sources as lists, and a generality line naming one of four levels. A file that fails is refused with every problem and its line; a file that passes becomes the next revision, goes to the owner, and is what the app shows.",
    'BUILD-BRIEF': "NEW. A build is worked one step at a time. Reading it answers the seven step titles (done, now), whose turn it is, and one task: what you need to know for this step (the goal and why it matters, what to do, what every field means with good and bad examples), what success looks like, and the calls to make, filled in with a worked example. What the research says goes into these task texts. A call that records work answers with a short receipt and the call that fetches the next task, never the task itself, so the newest thing the agent reads is always the instruction to act on. Everything else (who is on the build, readiness, every check) is given only when asked for.",
    'BUILD-CREATE': "NEW. A benchmark is created the ordinary way (create_benchmark: id, measurement type, official scorer, code), and its owner starts a build on it, optionally with a sentence on what it should measure. From the app's New benchmark form the two happen together, so a new benchmark has a build from the start.",
    'BUILD-STANDARD': "NEW. A build turns a named, versioned standard into criteria grouped into seven steps in build order (write-up, scoring setup, tasks, grader, pilot runs, review, sensitivity), each citing its source. A criterion that cannot apply to the benchmark's measurement type is n/a.",
    'BUILD-TURN': "NEW. The build is linear. Every read names the current step and exactly one state: agent_working, your_turn (with the one default action, and whether it can be handed to an agent), no_agent, or done. Review steps are the owner's turn unless handed to an agent.",
    'BUILD-PRESENCE': "NEW. An agent's calls on a build are its heartbeat. When the current step is the agent's and no agent has ever called, none has called for 10 minutes, or its sign-in expired, the state is no_agent with the reason, what it was doing, when it was last seen, and a line to paste into an agent. The next agent call makes it agent_working again; recorded work is kept.",
    'BUILD-OBSERVED': "NEW. A criterion the ledger can measure (scoring setup, hidden split, pinned code, CONTROL count and operating band, item spread, inference engine, delta_min) is observed from the ledger on every read and cannot be attested.",
    'BUILD-EVIDENCE': "NEW. An attested or measured criterion is met only by recorded evidence carrying every field it names, including an artifact ref. Measured evidence is checked against the bar; evidence that fails it, or lacks a field, is refused with HTTP 200 {ok:false, applied:false} and nothing changes.",
    'BUILD-WRITEUP': "NEW. The agent drafts the write-up from the repo; it is then the owner's turn. The owner either asks for a change, which hands the turn back to the agent with the instruction attached, or accepts it. Each new draft needs accepting again. The number of rounds of changes is kept.",
    'BUILD-SCORING': "NEW. Scoring is settled before anything is built, and the build reads it from the benchmark: the official scorer must fit the measurement type (the ledger refuses one that does not, class_scorer_mismatch) and declare its floor and ceiling, the control type is set, and the owner chooses the model the pilot runs on. An owner's own scorer is a plugin registered with register_scorer, which reads its bounds from the plugin and refuses bounds that do not hold; once registered the agent promotes it with set_official_scorer, so it is selected without the owner picking it.",
    'BUILD-RUN-STATUS': "NEW. A run is recorded as running (record_run, as today) and then reports where it is with report_run_progress: phase, items done, outcomes so far. The pilot step shows each running run, when it last reported and whether it has stalled. Outcomes of a run that has not completed count towards nothing; it counts once its outcomes are appended and complete_run is called.",
    'BUILD-REVIEW': "NEW. Review criteria are met by verdicts in a review queue (item review, check the grader, never-passed items, check the judge). A person in the app or an agent over MCP gives them through the same call; every verdict records who gave it and whether that was a person or an agent, and each criterion reports the mix.",
    'BUILD-JUDGE-CHECK': "NEW. For a judge-scored benchmark, sampled outputs are labelled blind as pass, fail or cannot tell; a cannot-tell does not count. The judge's verdicts and the agreement stay hidden until 30 outputs are labelled; then the ledger reports agreement and kappa and names the outputs where reviewer and judge disagree.",
    'BUILD-ITEM-TRIAGE': "NEW. Once the CONTROL batch is in, every item no CONTROL run passed enters a queue as suspected broken until it is triaged as hard_but_valid or broken, with a note; a broken item blocks until a version without it is published.",
    'BUILD-REV-SCOPED': "NEW. Evidence and reviews about tasks, the grader and the pilot belong to the benchmark version they were gathered on. Publishing a new version turns evidence stale, stops counting old reviews, and observed criteria read only the new version's runs. The accepted write-up and the scoring setup carry over.",
    'BUILD-READINESS': "NEW. Readiness is derived, never set: draft until the write-up, scoring, task and grader criteria are met, then pilot_ready, then scored_ready when nothing is unmet or stale. Each read names what blocks and the next step.",
    'BUILD-WAIVER': "NEW. Only the benchmark's owner waives a criterion, with a reason. A waived criterion stops blocking but reads as waived, never as met, and readiness lists it.",
    'BUILD-FILTER': "NEW. Readiness is a label, not a gate: a scored run on a benchmark that is not scored_ready is accepted and labelled below_standard, so pages can filter on it.",
  },

  worlds: {
    '1. Getting in: signing in and who you are': () => makeMultiUserWorld(),
    '2. Creating a benchmark and its controls': () => makeMultiUserWorld(),
    '3. Opening a research question': () => makeMultiUserWorld(),
    '4. Adding a theory to a question and tracking progress': () => makeMultiUserWorld(),
    '5. Reviewing a benchmark': () => makeMultiUserWorld(),
    '6. Research lead: progress across the field': () => makeMultiUserWorld(),
    '7. Collaborating on a question (Forgejo paper dump, shared plan & notable results)': () => makeMultiUserWorld(),
    '8. Building a benchmark: starting the build': () => buildWorld(),
    '9. Building a benchmark: from pilot to version 1': () => pilotedWorld(),
    '10. Building a benchmark: when the agent is not there': () => troubleWorld(),
    '11. Planning and tracking an experiment': () => trackerWorld(),
    '12. Tracking an experiment: launching the wave': () => launchWorld(),
  },

  tools: {
    // ---- multi-user: identity, ownership, certification --------------------------------------------
    whoami: {
      implements: ['AUTH-SESSIONS'],
      doc: "Which identity this session acts as, and what it owns: {identity, issuer, authenticated, multi_user, session, owns {questions, benchmarks}}. With multi-user on and no token, identity is null: sign in (any write answers 401 and starts the sign-in). (REST: GET /api/v1/whoami)",
      inputSchema: {"type":"object","properties":{}},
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
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"title":{"type":"string"},"question":{"type":"string"},"status":{"type":"string"},"benchmark_ids":{"type":"array","items":{"type":"string"}},"theory_ids":{"type":"array","items":{"type":"string"}},"overwrite":{"type":"boolean"}}},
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
      doc: "Register a benchmark with its initial version, official scorer (direction, unit), measurement_class and optional control_type. Call list_scorers first: it answers which scorers each measurement_class allows. The caller owns it; an existing benchmark_id is refused with already_owned. Signed in, its code is required: code_ref {repo, commit, path?} (any repo; path when not the root), or github_repo naming the repo alone; checked on its code host (code_not_found). (REST: POST /api/v1/benchmarks)",
      inputSchema: {"type":"object","properties":{"benchmark_id":{"type":"string"},"type":{"type":"string","description":"(alias: bench_type)"},"version":{"type":"string"},"status":{"type":"string"},"reason":{"type":"string","description":"(alias: status_reason)"},"description":{"type":"string"},"official_scorer":{"type":"string","description":"Official scorer plugin id; must fit `measurement_class`; list_scorers says which scorers each class allows."},"official_scorer_direction":{"type":"string"},"official_scorer_unit":{"type":"string"},"official_scorer_description":{"type":"string"},"delta_min":{"type":"number","description":"Pre-registered minimum practically significant effect, in official-scorer units (null = unset)."},"delta_min_mode":{"type":"string","description":"\"absolute\" (scorer units, default) or \"relative\" (a fraction of each cell's CONTROL median)."},"delta_min_note":{"type":"string"},"measurement_class":{"type":"string","description":"binary_battery | continuous | judge_rubric. Decides which scorers may be official; list_scorers says which."},"control_type":{"type":"string","description":"stochastic (default) | deterministic: the benchmark's control type (as set_control_type)."},"code_ref":{"type":"object","properties":{"repo":{"type":"string"},"commit":{"type":"string"},"path":{"type":"string"},"host":{"type":"string"}},"description":"The benchmark's code {repo, commit, path?, host?}, like a run's: any repo (one monorepo with a path per benchmark, or a repo of its own), the commit, and the folder or file in it when that is not the root. A signed-in caller gives this or github_repo; it is checked to exist on its host (code_not_found), the path at that commit."},"github_repo":{"type":"string","description":"The repo alone (the older form of code_ref, no commit or path): \"owner/name\" on GitHub, or a repo on a configured GitLab by URL (\"git@forge:group/name\"). Checked to exist (code_not_found). Ignored when code_ref is given."}},"required":["benchmark_id","official_scorer"]},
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
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"benchmark_ids":{"type":"array","items":{"type":"string"}},"theory_ids":{"type":"array","items":{"type":"string"}}},"required":["question_id"]},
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
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"benchmark_id":{"type":"string","description":"A benchmark linked to the question. Required together with `scorer_id` when configuring per-benchmark scoring; optional when only updating `baseline` or `status`."},"scorer_id":{"type":"string","description":"The scoring metric the question ranks this benchmark by; it must be registered on the benchmark."},"baseline":{"type":"object","description":"The question's baseline (control arm and model); absent leaves it unchanged."},"status":{"type":"string","description":"Question lifecycle status: `open`, `answered`, `closed`, or `archived`. Absent leaves it unchanged."}},"required":["question_id"]},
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
      inputSchema: {"type":"object","properties":{"theory_id":{"type":"string","description":"Omit (or \"auto\") to allocate one; an existing id is refused with already_exists."},"name":{"type":"string"},"question_id":{"type":"string","description":"The question the theory is submitted against: its first link (unknown_question if there is none)."},"hypothesis":{"type":"string"},"reference_url":{"type":"string"},"reference_citation":{"type":"string"},"status":{"type":"string","description":"Only \"testing\" (or omitted) is allowed on submit_theory; any other status is refused."},"overwrite":{"type":"boolean","description":"Overwriting an existing theory is never allowed on submit_theory; overwrite=true is refused."}},"required":["name","question_id"]},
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
      inputSchema: {"type":"object","properties":{"run_id":{"type":"string","description":"Omit (or \"auto\") to allocate one; an existing id is refused with already_exists."},"benchmark_id":{"type":"string"},"theory_id":{"type":"string","description":"The theory the run tests; omit it for a control run (control: true)."},"control":{"type":"boolean","description":"A control run (arm CONTROL, no theory)."},"model":{"type":"string"},"code_ref":{"type":"object","properties":{"repo":{"type":"string"},"commit":{"type":"string"},"path":{"type":"string"},"host":{"type":"string"}},"description":"The exact code the run ran {repo, commit, path?, host?}: any repo, plus the folder or file in it when the code is not the whole repo (a monorepo's \"theories/TH-201\"). Required for a signed-in caller; checked to exist on its host (GitHub, or a configured GitLab such as a self-hosted one: host \"forge\" or repo \"git@forge:group/name\"), the path at that commit."},"tokens":{"type":"integer"},"agent_time_s":{"type":"number"},"tags":{"type":"object","description":"Run tags; tags.question defaults to the theory's question."},"question":{"type":"string","description":"Shorthand for `tags.question`: when set and `tags.question` is absent, copied into `tags.question`."},"outcomes":{"type":"array","items":{"type":"object"}}},"required":["benchmark_id"]},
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
      inputSchema: {"type":"object","properties":{"run_id":{"type":"string"},"note":{"type":"string","description":"How the benchmark owner satisfied themselves (reran the commit, read the code, trusts the submitter)."}},"required":["run_id"]},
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
      doc: "Use this for \"where does theory X stand in question Q?\", \"show me the leaderboard\" and \"show only certified results\" (certified_only: true); do not rebuild a ranking from list_runs or get_theory_results. A question's leaderboard on one of its linked benchmarks, ranked by the question owner's metric against the owner's baseline. Every theory and run counts by default; each row carries certified_runs and reproduced_by, and uncertified_controls lists the baseline's uncertified controls. certified_only: true narrows the runs and controls to those the benchmark's owner certified (a certification counts in every question that includes the benchmark). With no baseline configured, every model with runs on the benchmark answers under by_model (no default model). (REST: GET /api/v1/questions/{question_id}/leaderboard)",
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"benchmark_id":{"type":"string","description":"One of the question's linked benchmarks."},"certified_only":{"type":"boolean","description":"Only the runs and controls the benchmark's owner certified."}},"required":["question_id","benchmark_id"]},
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
      inputSchema: {"type":"object","properties":{"query":{"type":"string","description":"Topic or keywords to search across open research questions, linked benchmarks, and theories."}}},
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
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string","description":"One question (e.g. Q4). Omitted: every open question."}}},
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
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"}},"required":["question_id"]},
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
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"query":{"type":"string","description":"Keyword/topic query for `hybrid` search mode."},"mode":{"type":"string","description":"Search mode: `hybrid` (default, BM25/TF-IDF keyword scoring) or `genealogy` (BFS citation graph walk)."},"seed_paper_ids":{"type":"array","items":{"type":"string"},"description":"Seed paper IDs for `genealogy` mode (comma-separated string on REST or string array on MCP, e.g. `[\"arxiv:2405.01102\"]`)."}},"required":["question_id"]},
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
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"paper_id":{"type":"string"}},"required":["question_id","paper_id"]},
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
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"papers":{"type":"array","items":{"type":"object"}}},"required":["question_id","papers"]},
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
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"wave":{"type":"string","description":"Optional wave filter (e.g. `q5w2`)."}},"required":["question_id"]},
      example: { question_id: 'Q-SPEC' },
      run(s, a) {
        if (planOf(s, a.question_id)) { const v = planView(s, planOf(s, a.question_id)); return a.wave ? { ...v, nodes: v.nodes.filter((n) => n.wave === a.wave) } : v; }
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
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"reason":{"type":"string","description":"Why the plan is being amended (recorded in history/events). Optional when appending contributor `nodes`."},"add_wave":{"type":"string","description":"Optional: append a fresh wave sub-playbook (`wave-only`) with this wave id (e.g. `q6w2`)."},"after_nodes":{"type":"array","items":{"type":"string"},"description":"Optional prerequisite node id(s) the new wave depends on (defaults to the current terminal nodes)."},"benchmarks":{"type":"array","items":{"type":"string"}},"model":{"type":"string"},"arms":{"type":"array","items":{"type":"string"}},"arm_theories":{"type":"object","description":"Optional mapping from arm name to registered theory_id (e.g. `{\"H1\": \"TH-167\"}`). Applied to newly added waves and also updates matching arms on existing plan targets."},"n":{"type":"integer"},"instrument":{"type":"string"},"task_subset":{"type":"string"},"add_nodes":{"type":"array","items":{"type":"object"},"description":"Arbitrary additional nodes, edges, or run targets to insert (`nodes` is accepted as an alias for `add_nodes`). (alias: nodes)"},"add_edges":{"type":"array","items":{"type":"object"}},"add_run_targets":{"type":"array","items":{"type":"object"}}},"required":["question_id"]},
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
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"node_id":{"type":"string"},"status":{"type":"string"},"title":{"type":"string"},"instructions":{"type":"string"},"spec":{"type":"object"},"outcome_note":{"type":"string"},"add_run_targets":{"type":"array","items":{"type":"object"},"description":"Optional run targets to add to this step."}},"required":["question_id","node_id"]},
      example: { question_id: 'Q-SPEC', node_id: 'ana-wave-1', status: 'running' },
      run(s, a, ctx) {
        const who = me(s, ctx);
        if (planOf(s, a.question_id)) {
          const typed = planOf(s, a.question_id);
          const n = typed.nodes.find((x) => x.node_id === a.node_id);
          if (!n) throw new Error(`404 unknown node_id: ${a.node_id}`);
          if (n.contributor && n.contributor !== who) return refuse('not_step_owner', `${n.node_id} belongs to ${n.contributor}; only its contributor may modify or cancel it`, { node_id: n.node_id, contributor: n.contributor, caller: who });
          if (a.status === 'done') return refuse('REFUSED', 'use complete_experiment_step to mark a node done', {});
          if (a.status && !['pending', 'planned', 'in_progress', 'running', 'blocked', 'skipped', 'failed', 'cancelled'].includes(a.status)) return refuse('REFUSED', `invalid status '${a.status}'`, {});
          if (a.status) n.status = a.status;
          if (a.outcome_note !== undefined) n.outcome_note = String(a.outcome_note);
          n.last_activity_at = SIM_NOW_ISO;
          typed.revision += 1;
          return { ok: true, applied: true, node_id: n.node_id, status: n.status, ...planBrief(s, typed, { receipt: true }) };
        }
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
      inputSchema: {"type":"object","properties":{"owned_only":{"type":"boolean","description":"When true, restrict results to benchmarks owned by the signed-in caller."},"benchmark_id":{"type":"string","description":"Optional filter to a single benchmark."},"model":{"type":"string","description":"Optional filter to a single model."}}},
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
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"}},"required":["question_id"]},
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
      inputSchema: {"type":"object","properties":{"status":{"type":"string"},"type":{"type":"string"}}},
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
      inputSchema: {"type":"object","properties":{"status":{"type":"string"},"owner":{"type":"string"}}},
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
      doc: "Use this for \"which theories help on benchmark B?\": one call ranks them. Return top N theories improving performance for each active benchmark (pure CI90). A theory is ranked only on benchmarks its questions link; question_id narrows to one question and benchmark_id narrows to one benchmark. model narrows to one model; omitted, every model with runs on those benchmarks answers under by_model (no default model). Each benchmark lists, beside top, the theories it left out under excluded with a reason (e.g. needs runs: n_control 1, n_treatment 1). (REST: GET /api/v1/leaderboard/top)",
      inputSchema: {"type":"object","properties":{"model":{"type":"string"},"question_id":{"type":"string","description":"Narrow to one question: its linked benchmarks and its theories."},"benchmark_id":{"type":"string","description":"Narrow to one benchmark by benchmark_id."},"limit":{"type":"object"},"only_significant":{"type":"boolean"},"certified_only":{"type":"boolean","description":"Rank on certified runs only (the runs and controls each benchmark's owner certified)."}}},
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
      doc: "Use this for \"where does theory X still need runs before anything can be said about it?\": one call answers it. Check which of a theory's questions' linked active benchmarks have 90% CI confidence vs NOISE / NEEDS_RUNS, overall and per question. model narrows to one model; omitted, every model the theory has runs for answers under by_model (no default model). (REST: GET /api/v1/theories/{theory_id}/confidence)",
      inputSchema: {"type":"object","properties":{"theory_id":{"type":"string"},"model":{"type":"string"},"question_id":{"type":"string","description":"Narrow to one of the theory's questions (default: all of them, reported per question)."}},"required":["theory_id"]},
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
      inputSchema: {"type":"object","properties":{"benchmark_id":{"type":"string","description":"Controls are read one benchmark at a time; benchmarks are never compared with each other."},"model":{"type":"string","description":"Narrow to one model (default: every model the ledger holds runs for)."},"version":{"type":"string"},"scorer_id":{"type":"string"},"certified_only":{"type":"boolean","description":"Only the controls the benchmark's owner certified."}},"required":["benchmark_id"]},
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
      implements: ['HIGH-RES-OUTCOMES', 'REST-API', 'BUILD-FILTER', 'BUILD-RUN-STATUS'],
      doc: "Record a raw run with full per-test / per-file outcomes[]. Set tags.question to a registered question ID. Non-CONTROL (treatment) runs require a non-empty theory_id (400 treatment_missing_theory_id). Omit run_id (or pass 'auto') for atomic server-side allocation. Signed in (a runner token included), code_ref {repo, commit, path?} is required and checked like submit_run's: push the experiment code first and cite the commit, plus its folder in the repo when that is not the root (refusals FIELD_REQUIRED, code_not_found, code_host_unsupported, code_host_not_allowed carry details.how_to; see get_skill(\"submitting-runs\")). A signed-in caller is recorded as its submitter. (REST: POST /api/v1/runs) When the benchmark has a build, the answer also carries build_readiness and below_standard (true for a run tagged stage=scored on a benchmark that is not scored_ready), so pages can filter on it; the run is accepted either way.",
      inputSchema: {"type":"object","properties":{"run_id":{"type":"string"},"benchmark_id":{"type":"string"},"benchmark_rev":{"type":"string"},"arm":{"type":"string"},"theory_id":{"type":"string"},"model":{"type":"string"},"wave":{"type":"string"},"status":{"type":"string"},"failure_reason":{"type":"string"},"failure_category":{"type":"string"},"cause":{"type":"string"},"analysis_ref":{"type":"string","description":"Reference to the analysis supporting an instrument defect."},"timed_out":{"type":"boolean"},"tokens":{"type":"integer"},"agent_time_s":{"type":"number"},"overwrite":{"type":"boolean"},"paired_control_run_id":{"type":"string"},"evidence_path":{"type":"string"},"tags":{"type":"object"},"question":{"type":"string","description":"Shorthand for `tags.question`: when set and `tags.question` is absent, copied into `tags.question`."},"outcomes":{"type":"array","items":{"type":"object"}},"code_ref":{"type":"object","properties":{"repo":{"type":"string"},"commit":{"type":"string"},"path":{"type":"string"},"host":{"type":"string"}},"description":"The exact code the run ran {repo, commit, path?, host?}, as submit_run's: push it first, then cite the commit. Required for a signed-in caller (a runner token included) and checked on its code host (docs/submitting-runs.md)."}},"required":["benchmark_id","arm"]},
      example: { run_id: 'fs-th104-s4', benchmark_id: 'frontier-spec-ab', arm: 'TH-104', theory_id: 'TH-104', model: 'gemini-4-hydrogen-medium', tags: { question: 'Q-SPEC' }, code_ref: { repo: 'acme/bench-frontier-spec-ab', commit: 'seed' }, tokens: 103000, agent_time_s: 150.0, outcomes: [] },
      run(s, a, ctx) {
        const b = s.benchmarks[a.benchmark_id];
        if (!b) throw new Error(`404 unknown benchmark: ${a.benchmark_id}`);
        if (String(a.arm) !== 'CONTROL' && !a.theory_id) return refuse('TREATMENT_MISSING_THEORY_ID', 'a non-CONTROL (treatment) run requires a non-empty theory_id', { arm: a.arm });
        const status = a.status || 'ok';
        if (!['running', 'ok'].includes(status)) return refuse('RUN_STATUS_INVALID', `run status '${status}' is not one of running, ok (failed counts as invalid)`, { status });
        let who = null;
        if (s.multiUser) {
          who = me(s, ctx);
          if (!a.code_ref || !a.code_ref.repo || !a.code_ref.commit) return refuse('FIELD_REQUIRED', 'code_ref {repo, commit, path?} is required: push the experiment code first and cite the commit', { field: 'code_ref', how_to: 'get_skill("submitting-runs")' });
          if (!onGitHub(s, a.code_ref.repo, a.code_ref.commit)) return codeNotFound('the run', a.code_ref.repo, a.code_ref.commit);
        }
        const tags = { ...(a.tags || {}) };
        if (a.question && !tags.question) tags.question = a.question;
        const build = (s.builds || {})[b.benchmark_id];
        const level = build ? readiness(evaluate(s, b, build)).readiness : null;
        const below = Boolean(build) && tags.stage === 'scored' && level !== 'scored_ready';
        const runId = a.run_id && a.run_id !== 'auto' ? String(a.run_id) : 'run-' + (s.runs.length + 1);
        const rec = {
          run_id: runId,
          benchmark_id: b.benchmark_id,
          benchmark_rev: a.benchmark_rev || b.benchmark_rev,
          arm: String(a.arm),
          theory_id: a.theory_id || null,
          model: String(a.model || 'gemini-4-hydrogen-medium'),
          status,
          failure_reason: a.failure_reason || null,
          tokens: Number(a.tokens || 0),
          agent_time_s: Number(a.agent_time_s || 0),
          paired_control_run_id: a.paired_control_run_id || null,
          outcomes: Array.isArray(a.outcomes) ? a.outcomes : [],
          tags,
          wave: a.wave || null,
        };
        if (who) Object.assign(rec, { submitted_by: who, code_ref: a.code_ref, certification: 'uncertified' });
        if (build) Object.assign(rec, { stage: tags.stage || 'scored', below_standard: below, partial: [], phase: status === 'running' ? 'starting' : 'done', items_done: 0, last_update: s.now });
        const idx = s.runs.findIndex((r) => r.run_id === rec.run_id);
        if (idx >= 0) s.runs[idx] = rec;
        else s.runs.push(rec);
        if (build) touch(s, b, a, ctx);
        return { ok: true, applied: true, run_id: rec.run_id, status, benchmark_rev: rec.benchmark_rev, outcome_count: rec.outcomes.length, ...(build ? { build_readiness: level, below_standard: below } : {}) };
      },
    },

    append_run_outcomes: {
      auth: true,
      implements: ['HIGH-RES-OUTCOMES', 'REST-API'],
      doc: "Stream/append chunked per-test outcomes to a run for 600+ test suites. (REST: POST /api/v1/runs/{run_id}/outcomes)",
      inputSchema: {"type":"object","properties":{"run_id":{"type":"string"},"outcomes":{"type":"array","items":{"type":"object"}}},"required":["run_id","outcomes"]},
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
      doc: "Use this for \"why does nothing move this benchmark?\" and \"which tests fail, and with what error?\": read the failed outcomes of a control run first (status: \"failed\"); each carries the test id and its error text. Query individual test/instance outcomes for a run filtered by status, split, or category. (REST: GET /api/v1/runs/{run_id}/outcomes)",
      inputSchema: {"type":"object","properties":{"run_id":{"type":"string"},"status":{"type":"string"},"split":{"type":"string"},"category":{"type":"string"}},"required":["run_id"]},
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
      inputSchema: {"type":"object","properties":{"benchmark_id":{"type":"string"},"scorer_id":{"type":"string"},"direction":{"type":"string"},"unit":{"type":"string"},"description":{"type":"string"},"plugin_path":{"type":"string"},"code_ref":{"type":"object","properties":{"repo":{"type":"string"},"commit":{"type":"string"},"path":{"type":"string"},"host":{"type":"string"}},"description":"The plugin's code {repo, commit, path?, host?}: any repo, the commit, and the plugin's file or folder in it when that is not the root. Required (with unit) for a signed-in caller; the repo, commit and path are checked to exist on their host, GitHub or a configured GitLab (code_not_found)."}},"required":["benchmark_id","scorer_id"]},
      example: { benchmark_id: 'frontier-spec-ab', scorer_id: 'jeffreys_net_bits', direction: 'higher', unit: 'bits', code_ref: { repo: 'acme/scorers', commit: '9c8d7e6', path: 'jeffreys_net_bits.py' }, description: 'Jeffreys-smoothed signed Bernoulli surprisal bits over raw outcomes[]' },
      run(s, a, ctx) {
        const b = s.benchmarks[a.benchmark_id];
        if (!b) throw new Error(`404 unknown benchmark: ${a.benchmark_id}`);
        const denied = benchmarkOwnerGuard(s, ctx, b);
        if (denied) return denied;
        // A plugin is one the ledger ships, or one found at the cited code_ref (the sim lists those in s.pluginMeta).
        const own = a.code_ref && (s.pluginMeta || {})[`${a.code_ref.repo}@${a.code_ref.commit}`];
        const meta = own && own[a.scorer_id] ? own[a.scorer_id] : SCORER_PLUGINS.includes(a.scorer_id) ? boundsOf(a.scorer_id) : null;
        if (!meta) return refuse('SCORER_PLUGIN_UNKNOWN', `unknown scorer plugin: ${a.scorer_id}`, { scorer_id: a.scorer_id });
        // The bounds a plugin declares are checked when it is registered (src/scorers.rs check_bounds_contract).
        if (meta.floor_kind === 'fixed' && !(Number.isFinite(meta.floor) && Number.isFinite(meta.ceiling) && meta.floor !== meta.ceiling)) return refuse('REFUSED', `scorer ${a.scorer_id}: floor_kind fixed needs a finite floor and ceiling that differ`, { scorer_id: a.scorer_id });
        if (s.multiUser) {
          if (!a.unit) return refuse('FIELD_REQUIRED', 'unit is required', { field: 'unit' });
          if (!a.code_ref || !a.code_ref.repo || !a.code_ref.commit) return refuse('FIELD_REQUIRED', 'code_ref {repo, commit, path?} is required: it is the scorer plugin that computes the score', { field: 'code_ref' });
          if (!onGitHub(s, a.code_ref.repo, a.code_ref.commit)) return codeNotFound('the scorer', a.code_ref.repo, a.code_ref.commit);
        }
        if (!b.scorers.some((x) => x.scorer_id === a.scorer_id)) {
          b.scorers.push({ scorer_id: a.scorer_id, direction: a.direction || 'higher', unit: a.unit || '', description: a.description || '', code_ref: a.code_ref || null, floor_kind: meta.floor_kind, floor: meta.floor, ceiling: meta.ceiling });
        }
        return { benchmark_id: b.benchmark_id, official_scorer: b.official_scorer, scorers: b.scorers };
      },
    },

    score_runs: {
      implements: ['PLUGGABLE-SCORERS', 'REST-API'],
      doc: "Evaluate saved raw outcomes[] through any registered scorer plugin to preview one model's rankings. model is required: without it the answer is a model_required refusal whose details.models lists the models with data on the benchmark. (REST: POST /api/v1/benchmarks/{benchmark_id}/score)",
      inputSchema: {"type":"object","properties":{"benchmark_id":{"type":"string"},"scorer_id":{"type":"string"},"model":{"type":"string"},"version":{"type":"string"},"certified_only":{"type":"boolean","description":"Rank on certified runs only (the runs and controls the benchmark's owner certified)."}},"required":["benchmark_id","scorer_id"]},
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
      inputSchema: {"type":"object","properties":{"benchmark_id":{"type":"string"},"scorer_id":{"type":"string"},"reason":{"type":"string"},"model":{"type":"string"}},"required":["benchmark_id","scorer_id"]},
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
      inputSchema: {"type":"object","properties":{"benchmark_id":{"type":"string"},"status":{"type":"string"},"reason":{"type":"string"}},"required":["benchmark_id","status"]},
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
      doc: "Publish a redesigned benchmark version (v2) isolated from flawed v1 runs. Afterwards call list_rerun_candidates for what to run again, and if the result carries `build`, read the build again: its evidence and reviews were recorded on the old version. Benchmark owner only (not_owner); a runner token may also call it when the exact {benchmark_id, operation: \"create_benchmark_version\", version} is declared in an approved PREREG step's evidence.benchmark_updates on a linked question owned by the token's minter (else RUNNER_TOKEN_FORBIDDEN). (REST: POST /api/v1/benchmarks/{benchmark_id}/versions)",
      inputSchema: {"type":"object","properties":{"benchmark_id":{"type":"string"},"version":{"type":"string"},"reason":{"type":"string"}},"required":["benchmark_id","version"]},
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
        return { benchmark_id: b.benchmark_id, current_version: b.benchmark_rev, prior_version: prev, versions: b.versions, ...((s.builds || {})[b.benchmark_id] ? { build: 'This benchmark has a build. Evidence and reviews recorded on ' + prev + ' do not count for ' + b.benchmark_rev + '. Call read_benchmark_build { benchmark_id: "' + b.benchmark_id + '" } now for what has to be done again, and tell the owner.' } : {}) };
      },
    },

    list_rerun_candidates: {
      implements: ['BENCH-VERSIONING', 'REST-API'],
      doc: "Use this right after create_benchmark_version, for \"what do I rerun on the new version?\". List theories previously showing NOISE or SIGNIFICANT_HARM on a flawed version to rerun on current version. model narrows to one model; omitted, every model with runs on the benchmark answers under by_model. (REST: GET /api/v1/benchmarks/{benchmark_id}/rerun-candidates)",
      inputSchema: {"type":"object","properties":{"benchmark_id":{"type":"string"},"from_version":{"type":"string"},"model":{"type":"string"}},"required":["benchmark_id"]},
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

    // ---- benchmark build manager (NEW, not on the server yet) ---------------------------------------
    create_benchmark_build: {
      auth: true,
      implements: ['BUILD-CREATE', 'BUILD-STANDARD', 'BUILD-OBSERVED', 'BUILD-READINESS'],
      doc: 'Owner only: start a build for a benchmark that exists (create_benchmark), against a standard (default mvb-v1). Optional: measures, one sentence on what the benchmark should measure, which the agent drafting the write-up starts from; pilot_model, the model the pilot CONTROL runs use. Answers like read_benchmark_build: the task for the first step and the seven steps.',
      inputSchema: {"type":"object","required":["benchmark_id"],"properties":{"benchmark_id":{"type":"string","description":"The benchmark."},"measures":{"type":"string","description":"The owner's one line on what the benchmark should measure. The agent writes the write-up from it."},"pilot_model":{"type":"string","description":"The model the trial runs use. Can be set later."},"standard":{"type":"string","description":"The build standard. Default mvb-v1."}}},
      example: { benchmark_id: 'promql-fix' },
      run(s, a, ctx) {
        const b = need(s, a);
        const denied = ownerOnly(s, ctx, b, 'starts a build for ' + b.benchmark_id);
        if (denied) return denied;
        if (s.builds[b.benchmark_id]) return refuse('already_exists', b.benchmark_id + ' already has a build', {});
        if (a.standard && a.standard !== STANDARD.id) return refuse('unknown_standard', 'known standards: ' + STANDARD.id, {});
        const build = (s.builds[b.benchmark_id] = newBuild());
        if (has(a.measures)) build.measures = String(a.measures);
        if (has(a.pilot_model)) build.pilot_model = String(a.pilot_model);
        touch(s, b, a, ctx);
        return { ok: true, applied: true, ahead: 'A build is seven steps, done one at a time. A step can hold several tasks (about twenty across the build), and you are given one task at a time. This answer is your first task. Do it, make the calls it lists, then call read_benchmark_build for the next one. Do not work ahead from memory: each task says what to run and what to record.', ...view(s, b) };
      },
    },
    configure_benchmark_build: {
      auth: true,
      implements: ['BUILD-SCORING', 'BUILD-OBSERVED'],
      doc: 'Owner only: choose the model the pilot CONTROL runs use (pilot_model), and optionally restate what the benchmark should measure (measures). Everything else in the scoring step is the benchmark\'s own configuration and is set with the existing tools: set_official_scorer, set_inference_engine, set_delta_min, and the REST routes PATCH /api/v1/benchmarks/{benchmark_id}/class and /control-type.',
      inputSchema: {"type":"object","required":["benchmark_id"],"properties":{"benchmark_id":{"type":"string","description":"The benchmark."},"pilot_model":{"type":"string","description":"The model the trial runs use."},"measures":{"type":"string","description":"The owner's one line on what the benchmark should measure."}}},
      example: { benchmark_id: 'promql-fix', pilot_model: 'claude-sonnet-5' },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        const denied = ownerOnly(s, ctx, b, 'configures the build for ' + b.benchmark_id);
        if (denied) return denied;
        if (!has(a.pilot_model) && !has(a.measures)) return refuse('FIELD_REQUIRED', 'pilot_model or measures is required', { field: 'pilot_model' });
        touch(s, b, a, ctx);
        if (has(a.pilot_model)) build.pilot_model = String(a.pilot_model);
        if (has(a.measures)) build.measures = String(a.measures);
        return { ok: true, applied: true, ...view(s, b, { receipt: true }) };
      },
    },
    read_benchmark_build: {
      auth: true,
      implements: ['BUILD-BRIEF', 'BUILD-TURN', 'BUILD-PRESENCE', 'BUILD-OBSERVED', 'BUILD-READINESS', 'BUILD-REV-SCOPED', 'BUILD-ITEM-TRIAGE', 'BUILD-RUN-STATUS'],
      doc: 'Read a build and get the task to do now. Three things come back: steps (the seven step titles, marked done or now), turn (agent or owner) and task, for the step in hand only. task has what_you_need_to_know (the goal and why it matters, what to do, what every field means with examples, what a bad one looks like), success (what done looks like) and calls_to_make (the calls expected, filled in with a worked example). Calls that record work answer with a short receipt and no task: call this again for the next one. Optional: criterion_id for one check with its evidence; detail: "full" for everything the app\'s screen shows (who is on the build, the write-up\'s history, readiness and every check).',
      inputSchema: {"type":"object","required":["benchmark_id"],"properties":{"benchmark_id":{"type":"string","description":"The benchmark."},"detail":{"type":"string","description":"Leave out for the task in hand. \"full\" adds who is on the build, the write-up's history, readiness and every check.","enum":["full"]},"criterion_id":{"type":"string","description":"Add one check with its evidence to the answer."}}},
      example: { benchmark_id: 'promql-fix' },
      run(s, a, ctx) {
        const b = need(s, a);
        needBuild(s, b);
        touch(s, b, a, ctx);
        if (a.criterion_id && !criterion(a.criterion_id)) return refuse('unknown_criterion', 'no criterion ' + a.criterion_id + ' in ' + STANDARD.id, {});
        return view(s, b, { detail: a.detail, criterion_id: a.criterion_id });
      },
    },
    set_build_activity: {
      auth: true,
      implements: ['BUILD-PRESENCE'],
      doc: 'Say in a few words what you are doing on the current step. The app shows it in the agent-working box.',
      inputSchema: {"type":"object","required":["benchmark_id"],"properties":{"benchmark_id":{"type":"string","description":"The benchmark."},"note":{"type":"string","description":"One line on what you are doing now. Shown to the owner in the app."}}},
      example: { benchmark_id: 'promql-fix', note: 'Writing reference solutions' },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        touch(s, b, a, ctx);
        build.agent.note = String(a.note || '');
        return { ok: true, applied: true, benchmark_id: b.benchmark_id, note: build.agent.note };
      },
    },
    submit_writeup: {
      auth: true,
      implements: ['BUILD-WRITEUP', 'BUILD-WRITEUP-FILE'],
      doc: 'File the benchmark\'s write-up: the markdown file in its repo that says what the benchmark measures. Required: benchmark_id, markdown (the whole file) and commit (the commit of the benchmark\'s repo that holds this file, so each revision of the write-up points at one exact version of it). Optional: path (where it lives in the repo; default BENCHMARK.md). A commit the benchmark\'s repo does not have is refused. The file is linted before it is accepted: a title, then five sections in order (What it measures, What it does not measure, How far the claim goes, How to read a score, Sources), none empty, no placeholders, exclusions and sources as lists, and a "Generality:" line naming one of distribution, task, domain, general. A file that fails is refused with every problem and its line number; nothing is stored. A file that passes becomes the next revision of the write-up and goes to the owner, and the app shows it as written.',
      inputSchema: { type: 'object', required: ['benchmark_id', 'markdown', 'commit'], properties: { benchmark_id: { type: 'string' }, markdown: { type: 'string', description: 'The whole file.' }, commit: { type: 'string', description: 'The commit of the benchmark\'s repo that holds this file.' }, path: { type: 'string', description: 'Path in the benchmark repo. Default BENCHMARK.md.' } } },
      example: wu(),
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        touch(s, b, a, ctx);
        if (!has(a.markdown)) return refuse('missing_markdown', 'markdown is the whole write-up file', {});
        const repo = b.github_repo || (b.code_ref && b.code_ref.repo);
        if (!has(a.commit)) return refuse('missing_commit', 'commit is the commit of ' + repo + ' that holds the file: commit it first, then file it', {});
        if (!(s.github[repo] || []).includes(a.commit) && !(WORKING_REPOS.includes(repo) && isCommitId(a.commit))) return refuse('unknown_commit', repo + ' has no commit ' + a.commit, { repo, commit: a.commit });
        const lint = lintWriteup(a.markdown, b);
        if (lint.problems.length) return refuse('lint_failed', 'The write-up has ' + lint.problems.length + ' problem' + (lint.problems.length > 1 ? 's' : '') + '. Fix the file and submit it again.', { problems: lint.problems });
        const revision = (build.evidence.CONSTRUCT ? build.evidence.CONSTRUCT.revision : 0) + 1;
        build.evidence.CONSTRUCT = { ...lint.fields, repo, commit: a.commit, path: a.path || 'BENCHMARK.md', markdown: a.markdown, benchmark_rev: b.benchmark_rev, recorded_by: me(s, ctx), revision };
        build.history.push({ criterion_id: 'CONSTRUCT', revision, by: me(s, ctx), at: s.now });
        build.writeup = { accepted: false, pending: null };
        return { ok: true, applied: true, lint: 'passed', revision, ...view(s, b, { receipt: true }) };
      },
    },
    record_build_evidence: {
      auth: true,
      implements: ['BUILD-EVIDENCE', 'BUILD-WRITEUP', 'BUILD-OBSERVED'],
      doc: 'Record the evidence for one attested or measured criterion against the current benchmark version. Measured evidence is checked against the bar. Recording the write-up (CONSTRUCT) again makes a new draft for the owner to accept.',
      inputSchema: {"type":"object","required":["benchmark_id","criterion_id","evidence"],"properties":{"benchmark_id":{"type":"string","description":"The benchmark."},"criterion_id":{"type":"string","description":"The check this is evidence for.","enum":["REFERENCE-SOLUTIONS","ISOLATION","GRADER-CONTROLS"]},"evidence":{"type":"object","description":"The fields the check asks for; the task for that check lists them with an example. Always includes ref: where the artifact is, as a repo path and commit."}}},
      example: { benchmark_id: 'promql-fix', criterion_id: 'GRADER-CONTROLS', evidence: EVIDENCE['GRADER-CONTROLS'] },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        touch(s, b, a, ctx);
        const c = criterion(a.criterion_id);
        if (!c) throw new Error('404 unknown criterion: ' + a.criterion_id);
        if (c.applies && !c.applies(b)) return refuse('not_applicable', c.id + ' does not apply to a ' + b.measurement_class + ' benchmark', {});
        if (c.id === 'CONSTRUCT') return refuse('writeup_criterion', 'The write-up is a markdown file: call submit_writeup with the whole file', {});
        if (c.queue) return refuse('review_criterion', c.id + ' is met by verdicts in the ' + c.queue + ' queue: call submit_review', { queue: c.queue });
        if (c.observe) return refuse('observed_criterion', c.id + ' is measured from the ledger and cannot be attested: ' + (c.observe(s, b, build).why || 'it is already met'), {});
        const given = a.evidence || {};
        if (!has(given.ref)) return refuse('missing_evidence_fields', c.id + ' needs: ref', { missing: ['ref'] });
        const problem = c.check ? c.check(given, b) : null;
        if (problem) return refuse('evidence_fails_criterion', c.id + ': ' + problem, { criterion_id: c.id });
        const kept = partialOf(build, b, c.id);
        const e = { ...kept, ...given, ref: c.partFields && kept.ref && kept.ref !== given.ref ? [].concat(kept.ref, given.ref).filter((x, i, all) => all.indexOf(x) === i) : given.ref };
        const missing = c.fields.filter((f) => !has(e[f]));
        if (missing.length && !c.partFields) return refuse('missing_evidence_fields', c.id + ' needs: ' + missing.join(', '), { missing });
        if (missing.length) {
          // One task records one part; the check is met when the last part is in.
          build.partial = { ...(build.partial || {}), [c.id]: { ...e, benchmark_rev: b.benchmark_rev } };
          return { ok: true, applied: true, recorded: Object.keys(given).filter((f) => f !== 'ref'), still_needed: missing, ...view(s, b, { receipt: true }) };
        }
        if (build.partial) delete build.partial[c.id];
        const revision = (build.evidence[c.id] ? build.evidence[c.id].revision : 0) + 1;
        build.evidence[c.id] = { ...e, benchmark_rev: b.benchmark_rev, recorded_by: me(s, ctx), revision };
        build.history.push({ criterion_id: c.id, revision, by: me(s, ctx), at: s.now });
        return { ok: true, applied: true, ...view(s, b, { receipt: true }) };
      },
    },
    request_writeup_change: {
      auth: true,
      implements: ['BUILD-WRITEUP', 'BUILD-TURN'],
      doc: 'Owner only: ask for a change to the draft write-up, in words. The turn goes back to the agent with the instruction attached. The app sends this when the owner presses Send.',
      inputSchema: {"type":"object","required":["benchmark_id","text"],"properties":{"benchmark_id":{"type":"string","description":"The benchmark."},"text":{"type":"string","description":"What to change, in the owner's own words."},"as":{"type":"string","description":"Who is asking. Default agent; the app sends human.","enum":["human","agent"]}}},
      example: { benchmark_id: 'promql-fix', text: 'Alerting rules should be out of scope too.', as: 'human' },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        { const denied = ownerOnly(s, ctx, b, 'asks for changes to this write-up'); if (denied) return denied; }
        if (!build.evidence.CONSTRUCT) return refuse('no_draft', 'there is no draft write-up yet', {});
        if (!has(a.text)) return refuse('missing_text', 'say what to change', {});
        touch(s, b, a, ctx);
        build.writeup = { accepted: false, pending: { text: String(a.text), by: me(s, ctx), at: fmt(s.now) } };
        return { ok: true, applied: true, ...view(s, b, { receipt: true }) };
      },
    },
    accept_writeup: {
      auth: true,
      implements: ['BUILD-WRITEUP'],
      doc: 'Owner only: accept the current draft write-up. The write-up step is then done. Call it only when the owner has read the draft and said it is right, in their own words ("looks right", "accept it"). "Go ahead" or silence is not an acceptance, and an agent never accepts a draft on its own judgment: after submit_writeup, stop and show the owner the draft.',
      inputSchema: {"type":"object","required":["benchmark_id"],"properties":{"benchmark_id":{"type":"string","description":"The benchmark."}}},
      example: { benchmark_id: 'promql-fix' },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        { const denied = ownerOnly(s, ctx, b, 'accepts this write-up'); if (denied) return denied; }
        if (!build.evidence.CONSTRUCT) return refuse('no_draft', 'there is no draft write-up yet', {});
        if (build.writeup.pending) return refuse('change_pending', 'a change was asked for and has not been applied yet', { pending: build.writeup.pending });
        touch(s, b, a, ctx);
        build.writeup.accepted = true;
        return { ok: true, applied: true, ...view(s, b, { receipt: true }) };
      },
    },
    read_review_queue: {
      auth: true,
      implements: ['BUILD-REVIEW', 'BUILD-JUDGE-CHECK', 'BUILD-ITEM-TRIAGE'],
      doc: 'List what there is to review on the current version, per queue (item_review, pilot_audit, dead_items, judge_labels), with the verdicts allowed and what is already reviewed. For judge_labels the judge\'s verdicts stay hidden until 30 outputs are labelled.',
      inputSchema: {"type":"object","required":["benchmark_id","queue"],"properties":{"benchmark_id":{"type":"string","description":"The benchmark."},"queue":{"type":"string","description":"Which review.","enum":["item_review","pilot_audit","dead_items","judge_labels"]}}},
      example: { benchmark_id: 'promql-fix', queue: 'pilot_audit' },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        touch(s, b, a, ctx);
        const names = a.queue ? [a.queue] : Object.keys(QUEUES);
        if (names.some((n) => !QUEUES[n])) return refuse('unknown_queue', 'queues: ' + Object.keys(QUEUES).join(', '), {});
        const reveal = judgePairs(s, b, build).length >= MIN_JUDGE_LABELS;
        const judged = Object.fromEntries(((s.judgeSamples || {})[b.benchmark_id] || []).map((x) => [x.entry_id, x.judge_verdict]));
        const queues = names.filter((n) => { const c = criterion(QUEUES[n].criterion); return !c.applies || c.applies(b); }).map((n) => {
          const q = queueState(s, b, build, n);
          return {
            queue: n, criterion_id: QUEUES[n].criterion, ...(a.queue ? { how_to_review: { title: BRIEF[QUEUES[n].criterion].title, what_you_need_to_know: BRIEF[QUEUES[n].criterion].instructions, success: BRIEF[QUEUES[n].criterion].done_when, then: 'Send verdicts with submit_review { benchmark_id, queue: "' + n + '", reviews: [{ entry_id, verdict, note }] }, as you go or in batches.' } } : {}), verdicts: QUEUES[n].verdicts, pending: q.open.length, handed_to_agent: !!build.handed[n], ...q.observed,
            entries: q.entries.map((e) => {
              const r = q.reviews[e.entry_id];
              const out = { ...e, reviewed: !!r };
              if (r) Object.assign(out, { verdict: r.verdict, by: r.by, by_kind: r.by_kind });
              if (r && n === 'judge_labels' && reveal) out.judge_verdict = judged[e.entry_id];
              return out;
            }),
          };
        });
        return { benchmark_id: b.benchmark_id, benchmark_rev: b.benchmark_rev, queues };
      },
    },
    submit_review: {
      auth: true,
      implements: ['BUILD-REVIEW', 'BUILD-JUDGE-CHECK', 'BUILD-ITEM-TRIAGE'],
      doc: 'Give verdicts on entries of one review queue: reviews [{entry_id, verdict, note}]. as is agent (the default over MCP) or human (the app sends this when a person clicks). A verdict that blocks needs a note. Reviewing an entry again replaces the verdict. The judge_labels queue takes a person\'s labels only: an agent never labels it.',
      inputSchema: {"type":"object","required":["benchmark_id","queue","reviews"],"properties":{"benchmark_id":{"type":"string","description":"The benchmark."},"queue":{"type":"string","description":"Which review.","enum":["item_review","pilot_audit","dead_items","judge_labels"]},"reviews":{"type":"array","description":"One per entry reviewed.","items":{"type":"object","required":["entry_id","verdict"],"properties":{"entry_id":{"type":"string","description":"The entry, as read_review_queue names it."},"verdict":{"type":"string","description":"item_review: fair, unfair. pilot_audit: outcome_right, grader_error, infra_error. dead_items: hard_but_valid, broken. judge_labels: pass, fail, cant_tell."},"note":{"type":"string","description":"Why. Required for unfair, grader_error, infra_error, hard_but_valid and broken."}}}},"as":{"type":"string","description":"Who is reviewing. Default agent; the app sends human.","enum":["human","agent"]}}},
      example: { benchmark_id: 'promql-fix', queue: 'dead_items', reviews: [{ entry_id: 'hid_04', verdict: 'hard_but_valid', note: 'Reference solution passes' }] },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        touch(s, b, a, ctx);
        const Q = QUEUES[a.queue];
        if (!Q) return refuse('unknown_queue', 'queues: ' + Object.keys(QUEUES).join(', '), {});
        const c = criterion(Q.criterion);
        if (c.applies && !c.applies(b)) return refuse('not_applicable', a.queue + ' does not apply to a ' + b.measurement_class + ' benchmark', {});
        const kind = a.as === 'human' ? 'human' : 'agent';
        if (a.queue === 'judge_labels' && kind !== 'human') return refuse('person_only', 'the judge check compares the judge with a person, so only a person labels it, in the app. Tell the owner it is waiting on them; when 30 are labelled, read the disagreements with read_review_queue', { queue: a.queue });
        const ids = Q.entries(s, b).map((e) => e.entry_id);
        const list = Array.isArray(a.reviews) ? a.reviews : [];
        if (!list.length) return refuse('no_reviews', 'reviews is empty', {});
        for (const r of list) {
          if (!ids.includes(r.entry_id)) return refuse('unknown_entry', r.entry_id + ' is not in the ' + a.queue + ' queue for ' + b.benchmark_rev, { entry_id: r.entry_id });
          if (!Q.verdicts.includes(r.verdict)) return refuse('unknown_verdict', a.queue + ' takes: ' + Q.verdicts.join(', '), { entry_id: r.entry_id });
          if (Q.needsNote.includes(r.verdict) && !has(r.note)) return refuse('note_required', 'a ' + r.verdict + ' verdict needs a note', { entry_id: r.entry_id });
        }
        build.reviews[a.queue] = build.reviews[a.queue] || {};
        for (const r of list) build.reviews[a.queue][r.entry_id] = { verdict: r.verdict, note: r.note || null, by: me(s, ctx), by_kind: kind, benchmark_rev: b.benchmark_rev, at: s.now };
        const rec = view(s, b, { receipt: true });
        const left = rowsOf(s, b.benchmark_id).find((r) => r.criterion_id === c.id);
        // A review that is not finished sends the reviewer back to its queue, not on to another task.
        if (left && blocks(left)) rec.next = 'This review is not finished: ' + left.why + '. Call read_review_queue { benchmark_id: "' + b.benchmark_id + '", queue: "' + a.queue + '" } for what is left.';
        return { ok: true, applied: true, queue: a.queue, recorded: list.length, by_kind: kind, ...rec };
      },
    },
    hand_review_to_agent: {
      auth: true,
      implements: ['BUILD-TURN'],
      doc: 'Owner only: hand one review queue to an agent ("Hand to an agent" in the app). That review is then the agent\'s turn; the owner can still review any entry.',
      inputSchema: {"type":"object","required":["benchmark_id","queue"],"properties":{"benchmark_id":{"type":"string","description":"The benchmark."},"queue":{"type":"string","description":"The review to hand over.","enum":["item_review","pilot_audit","dead_items","judge_labels"]}}},
      example: { benchmark_id: 'promql-fix', queue: 'pilot_audit', as: 'human' },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        { const denied = ownerOnly(s, ctx, b, 'hands a review on'); if (denied) return denied; }
        if (!QUEUES[a.queue]) return refuse('unknown_queue', 'queues: ' + Object.keys(QUEUES).join(', '), {});
        if (a.queue === 'judge_labels') return refuse('person_only', 'the judge check compares the judge with a person, so only a person labels it, in the app: it cannot be handed to an agent', { queue: a.queue });
        touch(s, b, a, ctx);
        build.handed[a.queue] = true;
        return { ok: true, applied: true, queue: a.queue, ...view(s, b, { receipt: true }) };
      },
    },
    waive_build_criterion: {
      auth: true,
      implements: ['BUILD-WAIVER'],
      doc: 'Owner only: waive one criterion with a reason. It stops blocking and reads as waived.',
      inputSchema: {"type":"object","required":["benchmark_id","criterion_id","reason"],"properties":{"benchmark_id":{"type":"string","description":"The benchmark."},"criterion_id":{"type":"string","description":"The check to waive."},"reason":{"type":"string","description":"Why this benchmark can do without it. Shown wherever its readiness is shown."}}},
      example: { benchmark_id: 'promql-fix', criterion_id: 'DEAD-ITEMS', reason: 'hid_04 is a deliberate stretch item.' },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        { const denied = ownerOnly(s, ctx, b, 'waives a criterion on'); if (denied) return denied; }
        if (!criterion(a.criterion_id)) throw new Error('404 unknown criterion: ' + a.criterion_id);
        if (!has(a.reason)) return refuse('missing_reason', 'a waiver needs a reason', {});
        touch(s, b, a, ctx);
        build.waivers[a.criterion_id] = { by: me(s, ctx), reason: String(a.reason) };
        return { ok: true, applied: true, ...view(s, b, { receipt: true }) };
      },
    },
    report_run_progress: {
      auth: true,
      implements: ['BUILD-RUN-STATUS', 'BUILD-PRESENCE'],
      doc: 'A running run reports where it is: phase, items_done and the outcomes graded so far. Sent every so often and whenever something changes; it is also the run\'s heartbeat, and the ledger emits it on the SSE feed as run.progress. Outcomes reported this way count towards nothing: the run counts once its outcomes are appended (append_run_outcomes) and it is completed (complete_run). Not the same as PATCH /api/v1/runs/{run_id}/status, which marks a run invalid or timed out.',
      inputSchema: {"type":"object","required":["run_id"],"properties":{"run_id":{"type":"string","description":"The running run."},"phase":{"type":"string","description":"Where the run is, in a few words."},"items_done":{"type":"integer","description":"Items finished so far."},"outcomes":{"type":"array","description":"Outcomes graded since the last report: {item_id, split, status}.","items":{"type":"object"}}}},
      example: { run_id: 'pilot-1', phase: 'agent working', items_done: 3, outcomes: [{ item_id: 'vis_01', status: 'passed' }] },
      run(s, a, ctx) {
        const run = s.runs.find((r) => r.run_id === a.run_id);
        if (!run) throw new Error('404 unknown run_id: ' + a.run_id);
        if (run.status !== 'running') return refuse('run_not_running', a.run_id + ' is ' + run.status, { status: run.status });
        Object.assign(run, { phase: String(a.phase || run.phase || 'running'), items_done: Number(a.items_done || 0), partial: a.outcomes || run.partial || [], last_update: s.now });
        touch(s, s.benchmarks[run.benchmark_id], a, ctx);
        return { ok: true, applied: true, run_id: run.run_id, phase: run.phase, items_done: run.items_done, last_update: fmt(run.last_update) };
      },
    },

    // ---- existing server tools the build flow uses, added to the sim --------------------------------
    get_benchmark: {
      implements: ['BENCHMARK-CONFIG'],
      doc: "One benchmark: version history, status, official scorer, measurement class, engine, control type, delta_min, scorers and run count (the list_benchmarks row of one benchmark). An unknown id is 404 NOT_FOUND. (REST: GET /api/v1/benchmarks/{benchmark_id})",
      inputSchema: {"type":"object","properties":{"benchmark_id":{"type":"string"}},"required":["benchmark_id"]},
      example: { benchmark_id: 'frontier-spec-ab' },
      run(s, a) {
        const b = s.benchmarks[a.benchmark_id];
        if (!b) throw new Error('404 NOT_FOUND unknown benchmark: ' + a.benchmark_id);
        return { benchmark_id: b.benchmark_id, type: b.type, benchmark_rev: b.benchmark_rev, versions: b.versions, status: b.status, status_reason: b.status_reason, official_scorer: b.official_scorer, measurement_class: b.measurement_class || null, inference_engine: b.inference_engine || 'welch_t', control_type: b.control_type || 'stochastic', delta_min: b.delta_min ?? null, delta_min_mode: b.delta_min_mode || 'absolute', scorers: b.scorers, owner: b.owner || null, code_ref: b.code_ref || null, run_count: s.runs.filter((r) => r.benchmark_id === b.benchmark_id).length };
      },
    },
    list_scorers: {
      implements: ['BENCHMARK-CONFIG', 'PLUGGABLE-SCORERS'],
      doc: "List every scorer plugin in use with how its score is calculated (explanation), direction, unit, meaningful zero and the benchmarks using it, and which scorers each measurement_class allows as official (measurement_classes). Read this before choosing a scorer: the lists change without the tool descriptions changing. (REST: GET /api/v1/scorers)",
      inputSchema: {"type":"object","properties":{}},
      example: {},
      run(s) {
        const byId = {};
        for (const b of Object.values(s.benchmarks)) for (const sc of b.scorers || []) {
          const row = (byId[sc.scorer_id] = byId[sc.scorer_id] || { scorer_id: sc.scorer_id, direction: sc.direction, unit: sc.unit || '', explanation: sc.description || '', ...boundsOf(sc.scorer_id), ...(sc.floor_kind ? { floor_kind: sc.floor_kind, floor: sc.floor, ceiling: sc.ceiling } : {}), benchmarks: [] });
          row.benchmarks.push({ benchmark_id: b.benchmark_id, official: b.official_scorer === sc.scorer_id });
        }
        return { measurement_classes: MEASUREMENT_CLASSES, scorers: Object.values(byId) };
      },
    },
    set_inference_engine: {
      auth: true,
      implements: ['BENCHMARK-CONFIG'],
      doc: "Choose the engine that turns a cell's runs into its interval: welch_t (default), hodges_lehmann, cluster_bootstrap, or the 1-sample twins for a deterministic control. Benchmark owner only (not_owner); a runner token may also call it when the exact {benchmark_id, operation: \"set_inference_engine\", inference_engine} is declared in an approved PREREG step's evidence.benchmark_updates on a linked question owned by the token's minter (else RUNNER_TOKEN_FORBIDDEN). (REST: PATCH /api/v1/benchmarks/{benchmark_id}/inference-engine)",
      inputSchema: {"type":"object","properties":{"benchmark_id":{"type":"string"},"inference_engine":{"type":"string","description":"welch_t | hodges_lehmann | cluster_bootstrap | hodges_lehmann_1sample | cluster_bootstrap_1sample"}},"required":["benchmark_id","inference_engine"]},
      example: { benchmark_id: 'frontier-spec-ab', inference_engine: 'hodges_lehmann' },
      run(s, a, ctx) {
        const b = s.benchmarks[a.benchmark_id];
        if (!b) throw new Error('404 unknown benchmark: ' + a.benchmark_id);
        const denied = benchmarkOwnerGuard(s, ctx, b);
        if (denied) return denied;
        if (!ENGINES.includes(a.inference_engine)) return refuse('engine_invalid', 'inference_engine must be one of ' + ENGINES.join(', '), { inference_engine: a.inference_engine || null });
        b.inference_engine = a.inference_engine;
        b.inference_engine_chosen = true;
        touch(s, b, a, ctx);
        return { ok: true, applied: true, benchmark_id: b.benchmark_id, inference_engine: b.inference_engine };
      },
    },
    set_delta_min: {
      auth: true,
      implements: ['BENCHMARK-CONFIG'],
      doc: "Pre-register a benchmark's minimum practically significant effect: delta_min (null clears it), mode absolute (default, in the official scorer's unit) or relative (a fraction of each cell's CONTROL median, 0 < x < 10), and an optional note. Benchmark owner only (not_owner); a runner token may also call it when the exact {benchmark_id, operation: \"set_delta_min\", delta_min, delta_min_mode} is declared in an approved PREREG step's evidence.benchmark_updates on a linked question owned by the token's minter (else RUNNER_TOKEN_FORBIDDEN). (REST: PATCH /api/v1/benchmarks/{benchmark_id}/delta-min)",
      inputSchema: {"type":"object","properties":{"benchmark_id":{"type":"string"},"delta_min":{"type":["number","null"],"description":"null clears it."},"mode":{"type":"string","description":"\"absolute\" (default) or \"relative\": delta_min is then a fraction (0.10 = 10%) of each cell's CONTROL median, for multiplicative scorers whose control level differs across models."},"note":{"type":"string","description":"Rationale / provenance, e.g. \"set 2026-12-08 after the fact; binding for future waves\"."}},"required":["benchmark_id"]},
      example: { benchmark_id: 'frontier-spec-ab', delta_min: 0.9, mode: 'absolute', note: 'Smallest gain worth a follow-up wave' },
      run(s, a, ctx) {
        const b = s.benchmarks[a.benchmark_id];
        if (!b) throw new Error('404 unknown benchmark: ' + a.benchmark_id);
        const denied = benchmarkOwnerGuard(s, ctx, b);
        if (denied) return denied;
        const mode = a.mode || 'absolute';
        if (!['absolute', 'relative'].includes(mode)) return refuse('DELTA_MIN_MODE_INVALID', "mode must be 'absolute' or 'relative'", { mode });
        const d = a.delta_min === null || a.delta_min === undefined ? null : Number(a.delta_min);
        if (d !== null && (!Number.isFinite(d) || d < 0)) return refuse('DELTA_MIN_INVALID', 'delta_min must be a finite number >= 0 (or null to clear)', { delta_min: a.delta_min });
        if (d !== null && mode === 'relative' && !(d > 0 && d < 10)) return refuse('DELTA_MIN_RELATIVE_RANGE', 'a relative delta_min is a fraction of the CONTROL median, e.g. 0.10 for 10%', { delta_min: d });
        Object.assign(b, { delta_min: d, delta_min_mode: mode, delta_min_note: a.note || null });
        touch(s, b, a, ctx);
        return { ok: true, applied: true, benchmark_id: b.benchmark_id, delta_min: b.delta_min, delta_min_mode: mode, delta_min_note: b.delta_min_note };
      },
    },
    complete_run: {
      auth: true,
      implements: ['HIGH-RES-OUTCOMES', 'LIVE-EVENTS'],
      doc: "Mark a running experiment complete and emit run.completed (and benchmark.notable_result if an uncertified theory hits SIGNIFICANT_GAIN). (REST: PATCH /api/v1/runs/{run_id}/complete)",
      inputSchema: {"type":"object","properties":{"run_id":{"type":"string"},"status":{"type":"string"},"tokens":{"type":"integer"},"agent_time_s":{"type":"number"},"failure_reason":{"type":"string"},"failure_category":{"type":"string"},"cause":{"type":"string"},"analysis_ref":{"type":"string","description":"Reference to the analysis supporting an instrument defect."},"timed_out":{"type":"boolean"},"evidence_path":{"type":"string"}},"required":["run_id"]},
      example: { run_id: 'fs-th104-s4', status: 'ok', tokens: 103000, agent_time_s: 150.0 },
      run(s, a, ctx) {
        const run = s.runs.find((r) => r.run_id === a.run_id);
        if (!run) throw new Error('404 unknown run_id: ' + a.run_id);
        const status = a.status || 'ok';
        if (!['running', 'ok'].includes(status)) return refuse('RUN_STATUS_INVALID', "run status '" + status + "' is not one of running, ok (failed counts as invalid)", { status });
        Object.assign(run, { status, tokens: Number(a.tokens || run.tokens || 0), agent_time_s: Number(a.agent_time_s || run.agent_time_s || 0), failure_reason: a.failure_reason || run.failure_reason || null, partial: [], phase: 'done', last_update: s.now });
        const b = s.benchmarks[run.benchmark_id];
        if (b) touch(s, b, a, ctx);
        return { run_id: run.run_id, status: run.status, benchmark_id: run.benchmark_id, benchmark_rev: run.benchmark_rev, outcome_count: run.outcomes.length };
      },
    },

    // ---- the rest of the server's MCP tools (src/v2/handlers.rs). Docs and input schemas are the server's; the
    // bodies are a plain reading of the sim state, enough to call them, not a model of the server's statistics.
    health: {
      implements: ["SERVER-TOOLS"],
      doc: "Service health: {ok, service, storage}. (REST: GET /api/v1/health)",
      inputSchema: {"type":"object","properties":{}},
      example: {},
      run(s, a = {}, ctx) {
        return { status: 'ok', service: 'emcp-ledger', benchmarks: Object.keys(s.benchmarks).length, runs: s.runs.length };
      },
    },
    openapi: {
      implements: ["SERVER-TOOLS","REST-API"],
      doc: "The route index: an OpenAPI 3.1 document of every REST route this ledger serves, generated from its router, each operation naming its MCP tool (x-mcp-tool). Read it instead of guessing a path. (REST: GET /api/v1/openapi)",
      inputSchema: {"type":"object","properties":{}},
      example: {},
      run(s, a = {}, ctx) {
        return { openapi: '3.1.0', info: { title: 'Theorycraft High-Resolution Experiment Ledger API' }, spec_url: '/openapi.json' };
      },
    },
    get_skill: {
      implements: ["SERVER-TOOLS","SKILLS"],
      doc: "Load a progressive operational skill document (integrate-runner, build-scorer, configure-benchmark, submitting-runs, question, benchmark-calibration, collaborate or issue).",
      inputSchema: {"type":"object","properties":{"name":{"type":"string"}},"required":["name"]},
      example: { name: 'integrate-runner' },
      run(s, a = {}, ctx) {
        const names = ['integrate-runner', 'build-scorer', 'build-benchmark', 'configure-benchmark', 'benchmark-calibration', 'question', 'submitting-runs', 'collaborate', 'issue'];
        if (!names.includes(a.name)) throw new Error('404 unknown skill: ' + a.name);
        return { name: a.name, uri: 'skill://theorycraft/' + a.name + '/SKILL.md', skills: names };
      },
    },
    status_guard: {
      implements: ["SERVER-TOOLS"],
      doc: "List accepted or rejected theories without a backing evidence cell. (REST: GET /api/v1/health/status-guard)",
      inputSchema: {"type":"object","properties":{}},
      example: {},
      run(s, a = {}, ctx) {
        const backed = (t) => s.runs.some((r) => r.theory_id === t.theory_id && r.status === 'ok');
        return { violations: Object.values(s.theories).filter((t) => ['accepted', 'rejected'].includes(t.status) && !backed(t)).map((t) => ({ theory_id: t.theory_id, status: t.status, problem: 'no backing evidence cell' })) };
      },
    },
    get_controls_by_model: {
      implements: ["SERVER-TOOLS","CONTROLS-VARIANCE"],
      doc: "One model's baseline controls & variance on one benchmark or every active one (the viewer's shape until it moves to get_controls_summary). Omitted, every model with runs on those benchmarks answers under by_model (no default model). (REST: GET /api/v1/controls)",
      inputSchema: {"type":"object","properties":{"model":{"type":"string"},"benchmark_id":{"type":"string"},"version":{"type":"string"},"scorer_id":{"type":"string"},"certified_only":{"type":"boolean","description":"Only the controls the benchmark's owner certified."}}},
      example: { model: 'gemini-4-hydrogen-medium', benchmark_id: 'frontier-spec-ab' },
      run(s, a = {}, ctx) {
        const model = a.model || 'gemini-4-hydrogen-medium';
        const list = Object.values(s.benchmarks).filter((b) => (a.benchmark_id ? b.benchmark_id === a.benchmark_id : b.status === 'active'));
        return { model, benchmarks: list.map((b) => { const r = rankBenchmark(s, b.benchmark_id, a.scorer_id || null, model, a.version || null, a.certified_only ? isCertified : null); return { benchmark_id: b.benchmark_id, benchmark_rev: r.benchmark_rev, scorer_id: r.scorer_id, n: r.control_n, mean: r.control_mean }; }) };
      },
    },
    compare_benchmarks: {
      implements: ["SERVER-TOOLS"],
      doc: "Use this for \"which benchmark is hardest?\" and \"which benchmark is most sensitive?\": every benchmark compared in one call. hardest.bounded ranks by the lowest CONTROL median as a share of saturation (the official scorer's progress scale, 0 floor to 1 ceiling; a benchmark takes its hardest model); benchmarks whose scorer has no floor and ceiling are ranked separately in hardest.unbounded on the raw control median within each scorer, never mixed with the bounded ones. most_sensitive.ranked ranks by the median |pooled logit lift| across the benchmark's theories (question_pooled_lift's computation on log_gap_score) divided by the control run-to-run spread (logit SD, floored at 0.2). A benchmark that is not active, has fewer than 2 control runs on any one model or (sensitivity) fewer than 2 theories with a lift or no log_gap_score scorer is listed under not_rankable with its reasons. model narrows to one model's runs. (REST: GET /api/v1/benchmarks/compare)",
      inputSchema: {"type":"object","properties":{"model":{"type":"string","description":"One model's runs only. Omitted: every model, each benchmark taking its hardest model."}}},
      example: { model: 'gemini-4-hydrogen-medium' },
      run(s, a = {}, ctx) {
        const model = a.model || 'gemini-4-hydrogen-medium';
        const rows = Object.values(s.benchmarks).filter((b) => b.status === 'active').map((b) => { const r = rankBenchmark(s, b.benchmark_id, null, model); const bd = boundsOf(b.official_scorer); return { benchmark_id: b.benchmark_id, official_scorer: b.official_scorer, control_n: r.control_n, control_mean: r.control_mean, bounded: bd.floor_kind === 'fixed' }; });
        const by = (xs) => xs.filter((x) => x.control_mean !== null).sort((x, y) => x.control_mean - y.control_mean);
        return { model, hardest: { bounded: by(rows.filter((x) => x.bounded)), unbounded: by(rows.filter((x) => !x.bounded)) }, benchmarks: rows };
      },
    },
    list_gates: {
      implements: ["SERVER-TOOLS"],
      doc: "List recorded validity gates. (REST: GET /api/v1/gates)",
      inputSchema: {"type":"object","properties":{}},
      example: {},
      run(s, a = {}, ctx) {
        return { gates: s.gates || [] };
      },
    },
    record_gate: {
      auth: true,
      implements: ["SERVER-TOOLS"],
      doc: "Record a smoke or canary validity gate for a benchmark wave or cited runs. A runner token may record one only on a benchmark its minter owns or that a question its minter owns links (else RUNNER_TOKEN_FORBIDDEN). (REST: POST /api/v1/gates)",
      inputSchema: {"type":"object","properties":{"gate_id":{"type":"string"},"wave":{"type":"string"},"benchmark_id":{"type":"string"},"theory_id":{"type":"string"},"instrument":{"type":"string"},"task_subset":{"type":"string"},"benchmark_rev":{"type":"string"},"model_family":{"type":"string"},"kind":{"type":"string"},"passed":{"type":"boolean"},"run_ids":{"type":"array","items":{"type":"string"}},"evidence_path":{"type":"string"},"reason":{"type":"string"}},"required":["gate_id","benchmark_id","kind","passed","run_ids","evidence_path","reason"]},
      example: { gate_id: 'g-w1-smoke', benchmark_id: 'frontier-spec-ab', kind: 'smoke', passed: true, run_ids: ['fs-ctrl-s1'], wave: 'w1', instrument: 'unversioned', task_subset: 'all', model_family: 'gemini', benchmark_rev: 'v1', evidence_path: 'evidence/w1/smoke.md', reason: 'Harness runs end to end on one control' },
      run(s, a = {}, ctx) {
        me(s, ctx);
        for (const k of ['gate_id', 'benchmark_id', 'kind', 'run_ids', 'evidence_path', 'reason']) if (a[k] === undefined || a[k] === '') return refuse('FIELD_REQUIRED', k + ' is required', { field: k });
        if (!s.benchmarks[a.benchmark_id]) throw new Error('404 unknown benchmark: ' + a.benchmark_id);
        s.gates = (s.gates || []).filter((g) => g.gate_id !== a.gate_id);
        const g = { gate_id: a.gate_id, wave: a.wave || null, benchmark_id: a.benchmark_id, theory_id: a.theory_id || null, instrument: a.instrument || 'unversioned', task_subset: a.task_subset || 'all', benchmark_rev: a.benchmark_rev || s.benchmarks[a.benchmark_id].benchmark_rev, model_family: a.model_family || null, kind: a.kind, passed: Boolean(a.passed), run_ids: a.run_ids, evidence_path: a.evidence_path, reason: a.reason };
        s.gates.push(g);
        return { ok: true, applied: true, gate: g };
      },
    },
    get_run: {
      implements: ["SERVER-TOOLS","HIGH-RES-OUTCOMES"],
      doc: "Read one run by ID. (REST: GET /api/v1/runs/{run_id})",
      inputSchema: {"type":"object","properties":{"run_id":{"type":"string"}},"required":["run_id"]},
      example: { run_id: 'fs-ctrl-s1' },
      run(s, a = {}, ctx) {
        const r = s.runs.find((x) => x.run_id === a.run_id);
        if (!r) throw new Error('404 unknown run_id: ' + a.run_id);
        return { ...r, outcomes: undefined, outcome_count: (r.outcomes || []).length };
      },
    },
    list_runs: {
      implements: ["SERVER-TOOLS","HIGH-RES-OUTCOMES"],
      doc: "List runs one page at a time. Start filtered (benchmark_id, theory_id, question / question_id, model, arm, status, wave, benchmark_rev), then page with next: pass it back as offset until next is null. Unknown query parameters are rejected with 400. question / question_id filters strictly by tags.question (case-insensitive) without inferring from shared benchmarks. Answers {runs, total, limit, offset, next, fields}; total counts every match. Default 50 runs per page (limit, at most 500) in a compact field set (run_id, benchmark_id, theory_id, model, arm, status, score, wave, created_at, completed_at, submitted_by_name; score is the official scorer's last cached value). fields=all, or fields=a,b,c, returns more (tokens, agent_time_s, tags, failure_reason, ...). order=desc lists newest first. For one run's detail use GET /api/v1/runs/{run_id}. (REST: GET /api/v1/runs)",
      inputSchema: {"type":"object","properties":{"benchmark_id":{"type":"string"},"benchmark_rev":{"type":"string","description":"Benchmark version (v1, v2, ...)."},"model":{"type":"string"},"arm":{"type":"string","description":"CONTROL or a theory id."},"theory_id":{"type":"string"},"question":{"type":"string","description":"Filter strictly by `tags.question` (case-insensitive, e.g. `Q6` or `q6`). Does not infer from shared benchmarks."},"question_id":{"type":"string","description":"Alias for `question`."},"status":{"type":"string","description":"running, ok, invalid or timeout."},"wave":{"type":"string"},"limit":{"type":"integer"},"offset":{"type":"integer"},"fields":{"type":"string"},"order":{"type":"string"}}},
      example: { benchmark_id: 'frontier-spec-ab', theory_id: 'TH-093', limit: 20 },
      run(s, a = {}, ctx) {
        if (a.order && !['asc', 'desc'].includes(a.order)) return refuse('RUNS_QUERY_INVALID', "list_runs: order must be asc or desc, not '" + a.order + "'", { order: a.order });
        const q = a.question || a.question_id;
        let rows = s.runs.filter((r) => (!a.benchmark_id || r.benchmark_id === a.benchmark_id) && (!a.benchmark_rev || r.benchmark_rev === a.benchmark_rev) && (!a.model || r.model === a.model) && (!a.arm || r.arm === a.arm) && (!a.theory_id || r.theory_id === a.theory_id) && (!a.status || r.status === a.status) && (!a.wave || r.wave === a.wave) && (!q || (r.tags && r.tags.question === q)));
        if (a.order === 'desc') rows = rows.slice().reverse();
        const total = rows.length, offset = Number(a.offset || 0), limit = Number(a.limit || 100);
        return { total, offset, limit, next: offset + limit < total ? offset + limit : null, runs: rows.slice(offset, offset + limit).map((r) => ({ run_id: r.run_id, benchmark_id: r.benchmark_id, benchmark_rev: r.benchmark_rev, arm: r.arm, theory_id: r.theory_id, model: r.model, status: r.status, outcome_count: (r.outcomes || []).length })) };
      },
    },
    invalidate_runs: {
      auth: true,
      implements: ["SERVER-TOOLS"],
      doc: "Mark bad experiment runs invalid by id or wave, with reason and cause (instrument_defect, infra_failure, leak, protocol_violation). An instrument defect also requires analysis_ref. (REST: POST /api/v1/runs/invalidate)",
      inputSchema: {"type":"object","properties":{"run_ids":{"type":"array","items":{"type":"string"}},"wave":{"type":"string"},"benchmark_id":{"type":"string"},"arm":{"type":"string"},"theory_id":{"type":"string"},"status":{"type":"string","description":"Only runs currently in this status (e.g. \"running\" to clear stale runs)."},"reason":{"type":"string"},"failure_category":{"type":"string"},"cause":{"type":"string"},"analysis_ref":{"type":"string","description":"Reference to the analysis supporting an instrument defect."}},"required":["reason"]},
      example: { run_ids: ['fs-th094-s1'], reason: 'Harness mounted the answer key', cause: 'leak' },
      run(s, a = {}, ctx) {
        me(s, ctx);
        if (!String(a.reason || '').trim()) return refuse('FIELD_REQUIRED', 'reason is required', { field: 'reason' });
        if (!(Array.isArray(a.run_ids) && a.run_ids.length) && !a.wave) return refuse('INVALIDATE_SCOPE_REQUIRED', 'give run_ids or a wave (refusing to invalidate every run)', {});
        if (a.cause && !['instrument_defect', 'infra_failure', 'leak', 'protocol_violation'].includes(a.cause)) return refuse('INVALID_CAUSE', 'invalidation cause must be instrument_defect, infra_failure, leak or protocol_violation', { cause: a.cause });
        if (a.cause === 'instrument_defect' && !a.analysis_ref) return refuse('ANALYSIS_REF_REQUIRED', 'instrument_defect requires analysis_ref', {});
        const hit = s.runs.filter((r) => ((a.run_ids || []).includes(r.run_id) || (a.wave && r.wave === a.wave)) && (!a.benchmark_id || r.benchmark_id === a.benchmark_id) && (!a.arm || r.arm === a.arm) && (!a.theory_id || r.theory_id === a.theory_id));
        for (const r of hit) Object.assign(r, { status: a.status || 'invalid', failure_reason: a.reason, cause: a.cause || null });
        return { ok: true, applied: true, invalidated: hit.map((r) => r.run_id) };
      },
    },
    rescore_run: {
      auth: true,
      implements: ["SERVER-TOOLS"],
      doc: "Record a rescore in place on the same run row instead of duplicating it: snapshots the prior score, status, benchmark_rev and outcome count into rescore_history, replaces outcomes[], updates scorer_revision, invalidates cached scores, and recomputes the official score. Opt-in restore_valid restores an invalid run to ok; opt-in align_benchmark_rev aligns an older benchmark_rev to current_version. Allowed for the benchmark owner, an owner of a question linking it, or a runner token minted by either (else RUNNER_TOKEN_FORBIDDEN). (REST: POST /api/v1/runs/{run_id}/rescore)",
      inputSchema: {"type":"object","properties":{"run_id":{"type":"string"},"outcomes":{"type":"array","items":{"type":"object"},"description":"Replacement per-item outcomes produced by the updated scorer or answer key."},"scorer_revision":{"type":"string","description":"Scorer or answer-key revision that produced these outcomes (e.g. \"pool-v4\" or a commit SHA)."},"reason":{"type":"string","description":"Plain-language note explaining why the run was rescored."},"restore_valid":{"type":"boolean","description":"When true on an invalid run, restores status to \"ok\" and clears failure_reason/cause/analysis_ref on the active row (their prior values remain in rescore_history). Defaults to false so invalid runs stay invalid."},"align_benchmark_rev":{"type":"boolean","description":"When true, aligns benchmark_rev to the benchmark's current_version (recording previous_benchmark_rev in rescore_history) so a run from a retired version counts again without bumping the benchmark version."}},"required":["run_id","outcomes","scorer_revision","reason"]},
      example: { run_id: 'fs-ctrl-s1', scorer_revision: 'answer-key-2', reason: 'Answer key grew by two items', outcomes: [{ item_id: 'vis_01_parse', split: 'visible', status: 'passed' }] },
      run(s, a = {}, ctx) {
        me(s, ctx);
        const r = s.runs.find((x) => x.run_id === a.run_id);
        if (!r) throw new Error('404 unknown run_id: ' + a.run_id);
        for (const k of ['scorer_revision', 'reason']) if (!a[k]) return refuse('FIELD_REQUIRED', k + ' is required', { field: k });
        r.rescore_history = [...(r.rescore_history || []), { scorer_revision: r.scorer_revision || null, outcome_count: (r.outcomes || []).length, reason: a.reason }];
        Object.assign(r, { outcomes: Array.isArray(a.outcomes) ? a.outcomes : [], scorer_revision: a.scorer_revision });
        if (a.restore_valid) r.status = 'ok';
        if (a.align_benchmark_rev) r.benchmark_rev = s.benchmarks[r.benchmark_id].benchmark_rev;
        return { ok: true, applied: true, run_id: r.run_id, scorer_revision: r.scorer_revision, rescores: r.rescore_history.length };
      },
    },
    set_run_theory: {
      auth: true,
      implements: ["SERVER-TOOLS"],
      doc: "Attribute a registered theory_id to an existing unattributed non-CONTROL run (pass run_id) or to all matching non-CONTROL runs on a question (pass question_id + arm, with optional benchmark_id and wave filters) without mutating outcomes, scores, or gates. Idempotent when already attributed to the same theory_id; rejects CONTROL runs (400), unknown theories (404), question mismatches (400), and conflicting existing theory_id (409 on single run unless force: true; skipped in bulk unless force: true). (REST: POST /api/v1/runs/attribute-theory)",
      inputSchema: {"type":"object","properties":{"run_id":{"type":"string","description":"Target a single run by ID. Mutually exclusive with bulk selector (`question_id` + `arm`)."},"question_id":{"type":"string","description":"Bulk selector: target non-CONTROL runs tagged with this question_id."},"arm":{"type":"string","description":"Bulk selector: arm name to match (must not be CONTROL). Required when `run_id` is omitted."},"benchmark_id":{"type":"string","description":"Optional bulk filter: narrow to one benchmark_id."},"wave":{"type":"string","description":"Optional bulk filter: narrow to one wave."},"theory_id":{"type":"string","description":"Registered theory_id to attribute to the matching run(s)."},"force":{"type":"boolean","description":"When true, allow overwriting an existing different theory_id (default: false; same theory_id is always idempotent)."}},"required":["theory_id"]},
      example: { run_id: 'ana-1', theory_id: 'TH-300' },
      run(s, a = {}, ctx) {
        me(s, ctx);
        if (!s.theories[a.theory_id]) throw new Error('404 unknown theory: ' + a.theory_id);
        const hit = s.runs.filter((r) => (a.run_id ? r.run_id === a.run_id : a.arm && r.arm === a.arm && (!a.benchmark_id || r.benchmark_id === a.benchmark_id) && (!a.wave || r.wave === a.wave)) && r.arm !== 'CONTROL' && (a.force || !r.theory_id));
        for (const r of hit) r.theory_id = a.theory_id;
        return { ok: true, applied: hit.length > 0, attributed: hit.map((r) => r.run_id), theory_id: a.theory_id };
      },
    },
    list_questions: {
      implements: ["SERVER-TOOLS","QUESTION-DISCOVERY"],
      doc: "List research questions with their linked benchmarks and theories. Hides archived questions by default unless include_archived=true or status=archived is passed. (REST: GET /api/v1/questions)",
      inputSchema: {"type":"object","properties":{"status":{"type":"string","description":"Filter by lifecycle status (`open`, `answered`, `closed`, `archived`)."},"include_archived":{"type":"boolean","description":"Include `archived` questions when `status` is omitted (default: false)."}}},
      example: {},
      run(s, a = {}, ctx) {
        return { questions: Object.values(s.questions).filter((q) => (a.include_archived || q.status !== 'archived') && (!a.status || (q.status || 'open') === a.status)).map((q) => ({ question_id: q.question_id, title: q.title, status: q.status || 'open', owner: q.owner, benchmark_ids: q.benchmark_ids, theory_ids: Object.values(s.theories).filter((t) => t.question_id === q.question_id).map((t) => t.theory_id) })) };
      },
    },
    get_question: {
      implements: ["SERVER-TOOLS","QUESTION-DISCOVERY"],
      doc: "Read one research question by ID (including archived questions), with its linked benchmarks, theories, baseline, and per-benchmark scoring config. Answers 404 if unknown. (REST: GET /api/v1/questions/{question_id})",
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"}},"required":["question_id"]},
      example: { question_id: 'Q-SPEC' },
      run(s, a = {}, ctx) {
        const q = s.questions[a.question_id];
        if (!q) throw new Error('404 unknown question: ' + a.question_id);
        return { ...q, status: q.status || 'open', theory_ids: Object.values(s.theories).filter((t) => t.question_id === q.question_id).map((t) => t.theory_id) };
      },
    },
    update_question: {
      auth: true,
      implements: ["SERVER-TOOLS","OWNERSHIP"],
      doc: "Question owner only (403 not_owner; 403 RUNNER_TOKEN_FORBIDDEN for runner tokens): update a question's title, question statement, and/or lifecycle status (open, answered, closed, archived). Answers 404 if unknown. (REST: PATCH /api/v1/questions/{question_id})",
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"title":{"type":"string","description":"Updated short title for the question; absent leaves it unchanged."},"question":{"type":"string","description":"Updated question statement; absent leaves it unchanged."},"status":{"type":"string","description":"Updated lifecycle status: `open`, `answered`, `closed`, or `archived`; absent leaves it unchanged."}},"required":["question_id"]},
      example: { question_id: 'Q-SPEC', status: 'archived' },
      run(s, a = {}, ctx) {
        const who = me(s, ctx);
        const q = s.questions[a.question_id];
        if (!q) return refuse('unknown_question', 'unknown question: ' + a.question_id, { question_id: a.question_id });
        if (q.owner !== who) return refuse('not_owner', a.question_id + ' is owned by ' + q.owner, { owner: q.owner, caller: who });
        for (const k of ['title', 'question', 'status']) if (a[k] !== undefined) q[k] = String(a[k]);
        return { ok: true, applied: true, question_id: q.question_id, title: q.title, status: q.status || 'open' };
      },
    },
    delete_question: {
      auth: true,
      implements: ["SERVER-TOOLS","OWNERSHIP"],
      doc: "Question owner only (403 not_owner; 403 RUNNER_TOKEN_FORBIDDEN for runner tokens): permanently delete a question and its plan, papers, and DB links while preserving runs (detached in place with tags.question removed and tags.former_question set), reanalyses, theories (owner_question_id cleared), benchmarks, and remote repos. When runs or reanalyses exist, requires confirm=<question_id> (case-insensitive); otherwise returns 409 DELETE_CONFIRM_REQUIRED with counts and a hint. Records a tombstone so the question_id cannot be reused. Answers 404 if unknown. (REST: DELETE /api/v1/questions/{question_id})",
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"confirm":{"type":"string","description":"Required when the question has runs or reanalyses: must match `question_id` (case-insensitive) to confirm permanent deletion while preserving runs (detached with `tags.former_question`), reanalyses, theories, and benchmarks."}},"required":["question_id"]},
      example: { question_id: 'Q-SPEC', confirm: 'Q-SPEC' },
      run(s, a = {}, ctx) {
        const who = me(s, ctx);
        const q = s.questions[a.question_id];
        if (!q) return refuse('unknown_question', 'unknown question: ' + a.question_id, { question_id: a.question_id });
        if (q.owner !== who) return refuse('not_owner', a.question_id + ' is owned by ' + q.owner, { owner: q.owner, caller: who });
        const runs = s.runs.filter((r) => r.tags && r.tags.question === q.question_id);
        if (runs.length && a.confirm !== q.question_id) return refuse('confirm_required', 'the question has runs: pass confirm with its id to delete it', { runs: runs.length });
        for (const r of runs) { r.tags.former_question = q.question_id; delete r.tags.question; }
        delete s.questions[q.question_id];
        return { ok: true, applied: true, deleted: q.question_id, runs_detached: runs.length };
      },
    },
    question_pooled_lift: {
      implements: ["SERVER-TOOLS"],
      doc: "The Questions view's pooled logit lift of every theory of one question, in lead order: per theory the DerSimonian-Laird random-effects pooled lift vs same-model CONTROL (delta, se, CI90, tau2, I², verdict SIGNIFICANT_GAIN / SIGNIFICANT_HARM / NOISE / NEEDS_RUNS) and its studies (benchmark x model on active log_gap_score benchmarks, with weights); lead is the first theory with a pooled lift. question_answer reports the same lead and lift. (REST: GET /api/v1/questions/{question_id}/pooled-lift)",
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"certified_only":{"type":"boolean","description":"Only the runs and controls the benchmark's owner certified (the viewer's certified-only toggle)."}},"required":["question_id"]},
      example: { question_id: 'Q-SPEC' },
      run(s, a = {}, ctx) {
        const q = s.questions[a.question_id];
        if (!q) throw new Error('404 unknown question: ' + a.question_id);
        const model = (q.baseline && q.baseline.model) || 'gemini-4-hydrogen-medium';
        const rows = q.benchmark_ids.flatMap((id) => rankBenchmark(s, id, scoringFor(s, s.benchmarks[id], q), model, null, a.certified_only ? isCertified : null).rankings.map((r) => ({ benchmark_id: id, ...r })));
        const ids = [...new Set(rows.map((r) => r.theory_id))];
        const theories = ids.map((id) => { const st = rows.filter((r) => r.theory_id === id); return { theory_id: id, verdict: st[0].verdict, studies: st.map((r) => ({ benchmark_id: r.benchmark_id, model, delta_signed: r.delta_signed ?? null, verdict: r.verdict })) }; });
        return { question_id: q.question_id, lead: theories.length ? theories[0].theory_id : null, theories };
      },
    },
    get_token_usage: {
      implements: ["SERVER-TOOLS"],
      doc: "Read-only token usage analytics computed from the run ledger: totals per question (with decided vs inconclusive efficiency), per theory ranked by tokens, per benchmark (with tokens/run and control noise), per model/pool (Hydrogen, Neon, Sonnet, Opus, Codex, Other), and over time (by day and by wave). Supports question, benchmark, model, pool, since, until, and include_invalid filters. (REST: GET /api/v1/token-usage)",
      inputSchema: {"type":"object","properties":{"question":{"type":"string","description":"Filter by question ID (e.g. Q1, Q2, Q3, Q4)."},"benchmark":{"type":"string","description":"Filter by benchmark ID."},"model":{"type":"string","description":"Filter by exact model ID."},"pool":{"type":"string","description":"Filter by capacity pool (Hydrogen, Neon, Sonnet, Opus, Codex, Other)."},"since":{"type":"string","description":"Inclusive start UTC date (YYYY-MM-DD)."},"until":{"type":"string","description":"Inclusive end UTC date (YYYY-MM-DD)."},"include_invalid":{"type":"boolean","description":"Include invalidated runs (default false)."}}},
      example: { question: 'Q-SPEC' },
      run(s, a = {}, ctx) {
        const rows = s.runs.filter((r) => (a.include_invalid || r.status === 'ok') && (!a.benchmark || r.benchmark_id === a.benchmark) && (!a.model || r.model === a.model) && (!a.question || (r.tags && r.tags.question === a.question)));
        const sum = (xs) => xs.reduce((n, r) => n + Number(r.tokens || 0), 0);
        const group = (key) => Object.entries(rows.reduce((m, r) => { const k = key(r) || '(none)'; (m[k] = m[k] || []).push(r); return m; }, {})).map(([k, xs]) => ({ key: k, runs: xs.length, tokens: sum(xs) }));
        return { total_tokens: sum(rows), runs: rows.length, by_benchmark: group((r) => r.benchmark_id), by_theory: group((r) => r.theory_id), by_model: group((r) => r.model) };
      },
    },
    record_reanalysis: {
      auth: true,
      implements: ["SERVER-TOOLS"],
      doc: "Record a retrospective re-analysis of existing runs on a question (RA-001, RA-002, ...). Verifies code_ref {repo, commit, path?} on its code host via the same check as submit_run and requires every source_run_id to exist in runs. Allowed for signed-in users and runner tokens (additive-only). Strictly isolated from controlled-wave verdicts, leaderboards, and pooled lift. (REST: POST /api/v1/questions/{question_id}/reanalyses)",
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"title":{"type":"string","description":"Short descriptive title for the retrospective re-analysis."},"method":{"type":"string","description":"Analysis methodology applied to the existing source runs."},"findings":{"type":"string","description":"Summary of findings from the re-analysis (kept separate from controlled-wave verdicts)."},"source_run_ids":{"type":"array","items":{"type":"string"},"description":"Existing ledger `run_id`s analyzed (must be non-empty; every ID must exist in `runs`)."},"code_ref":{"type":"object","properties":{"repo":{"type":"string"},"commit":{"type":"string"},"path":{"type":"string"},"host":{"type":"string"}},"description":"Analysis code reference `{repo, commit, path?, host?}`, verified on its code host via the same check as `submit_run`."},"cost_usd":{"type":"number","description":"Optional compute/API cost in USD incurred by the re-analysis (must be >= 0)."},"theory_id":{"type":"string","description":"Optional registered `theory_id` this re-analysis examines (never feeds theory verdicts or pooled lift)."}},"required":["question_id","title","method","findings","source_run_ids"]},
      example: { question_id: 'Q-SPEC', title: 'Hidden-split only', method: 'Re-score saved outcomes on the hidden split', findings: 'TH-093 still leads', source_run_ids: ['fs-ctrl-s1'] },
      run(s, a = {}, ctx) {
        const who = me(s, ctx);
        if (!s.questions[a.question_id]) throw new Error('404 unknown question: ' + a.question_id);
        for (const k of ['title', 'method', 'findings']) if (!a[k]) return refuse('FIELD_REQUIRED', k + ' is required', { field: k });
        if (a.code_ref && !onGitHub(s, a.code_ref.repo, a.code_ref.commit)) return codeNotFound('the re-analysis', a.code_ref.repo, a.code_ref.commit);
        s.reanalyses = s.reanalyses || [];
        const rec = { reanalysis_id: 'RA-' + String(s.reanalyses.filter((x) => x.question_id === a.question_id).length + 1).padStart(3, '0'), question_id: a.question_id, title: a.title, method: a.method, findings: a.findings, source_run_ids: a.source_run_ids || [], code_ref: a.code_ref || null, cost_usd: a.cost_usd ?? null, theory_id: a.theory_id || null, recorded_by: who };
        s.reanalyses.unshift(rec);
        return { ok: true, applied: true, ...rec };
      },
    },
    list_reanalyses: {
      implements: ["SERVER-TOOLS"],
      doc: "List retrospective re-analyses recorded on a question, ordered newest-first (public read). Includes source_run_ids, resolved code_ref.url, cost_usd, submitted_by, and created_at. (REST: GET /api/v1/questions/{question_id}/reanalyses)",
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"}},"required":["question_id"]},
      example: { question_id: 'Q-SPEC' },
      run(s, a = {}, ctx) {
        if (!s.questions[a.question_id]) throw new Error('404 unknown question: ' + a.question_id);
        return { question_id: a.question_id, reanalyses: (s.reanalyses || []).filter((x) => x.question_id === a.question_id) };
      },
    },
    theory_rule_advice: {
      implements: ["SERVER-TOOLS"],
      doc: "Advice only: per (benchmark, model-family) cell verdicts, pooled Hedges-g, and the status the research status rule implies. Cells report attainable_ceiling, headroom and saturated. Saturated cells are excluded from the pool and REJECT/INCONCLUSIVE counts. Rejection requires two powered REJECT cells, a pooled REJECT with two powered contributors, or significant harm in two powered cells. Significant harm requires a mechanism log citing a cell run. Stage exclusions precede cell formation and appear under excluded_stage. Post-cutoff treatments without an interleaved control appear under no_interleaved_control. Historical reuse is flagged reused-control. Cells with invalid runs carry excluded_invalid; a cell whose treatment runs are all invalid is listed as VOIDED. A cell without a covering passed gate has verdict ungated, counts 0/0, and carries n_control_ungated and n_treatment_ungated (its runs before gating), ungated_reason (which gate is missing) and needed_gates (the record_gate scopes that would cover it). (REST: GET /api/v1/theories/{theory_id}/rule-advice)",
      inputSchema: {"type":"object","properties":{"theory_id":{"type":"string"}},"required":["theory_id"]},
      example: { theory_id: 'TH-093' },
      run(s, a = {}, ctx) {
        const t = s.theories[a.theory_id];
        if (!t) throw new Error('404 unknown theory: ' + a.theory_id);
        const cells = Object.values(s.benchmarks).filter((b) => b.status === 'active').flatMap((b) => [...new Set(s.runs.filter((r) => r.benchmark_id === b.benchmark_id && r.theory_id === t.theory_id).map((r) => r.model))].map((model) => { const row = rankBenchmark(s, b.benchmark_id, null, model).rankings.find((x) => x.theory_id === t.theory_id); return { benchmark_id: b.benchmark_id, model_family: model.split('-')[0], verdict: row ? row.verdict : 'NEEDS_RUNS', gated: (s.gates || []).some((g) => g.benchmark_id === b.benchmark_id && g.kind === 'smoke' && g.passed) }; }));
        return { theory_id: t.theory_id, status: t.status, advice_only: true, cells, implied_status: cells.some((c) => c.gated && c.verdict === 'SIGNIFICANT_GAIN') ? 'accepted' : 'testing' };
      },
    },
    get_theory_results: {
      implements: ["SERVER-TOOLS","CATALOG-TOP-CI90"],
      doc: "One theory in full. For where it ranks in a question use question_leaderboard; for where it still needs runs use check_theory_confidence. Get full theory details, attached logs, CI90 confidence on its questions' linked active benchmarks, and runs (history; counted_run_ids count). model narrows to one model; omitted, runs of every model are returned, models lists them and confidence answers per model under by_model (no default model). (REST: GET /api/v1/theories/{theory_id}/results)",
      inputSchema: {"type":"object","properties":{"theory_id":{"type":"string"},"model":{"type":"string"},"question_id":{"type":"string","description":"Narrow to one of the theory's questions (default: all of them, reported per question)."}},"required":["theory_id"]},
      example: { theory_id: 'TH-093', model: 'gemini-4-hydrogen-medium' },
      run(s, a = {}, ctx) {
        const t = s.theories[a.theory_id];
        if (!t) throw new Error('404 unknown theory: ' + a.theory_id);
        const runs = s.runs.filter((r) => r.theory_id === t.theory_id && (!a.model || r.model === a.model));
        return { ...t, logs: t.logs || [], runs: runs.map((r) => ({ run_id: r.run_id, benchmark_id: r.benchmark_id, model: r.model, status: r.status })), benchmarks: [...new Set(runs.map((r) => r.benchmark_id))].map((id) => { const row = rankBenchmark(s, id, null, a.model || runs.find((r) => r.benchmark_id === id).model).rankings.find((x) => x.theory_id === t.theory_id); return { benchmark_id: id, verdict: row ? row.verdict : 'NEEDS_RUNS' }; }) };
      },
    },
    attach_theory_log: {
      auth: true,
      implements: ["SERVER-TOOLS"],
      doc: "Attach a timestamped experiment log, autopsy, or decision to a theory. A runner token may attach a log only on a theory its minter submitted or that a question its minter owns links (else RUNNER_TOKEN_FORBIDDEN). (REST: POST /api/v1/theories/{theory_id}/logs)",
      inputSchema: {"type":"object","properties":{"theory_id":{"type":"string"},"kind":{"type":"string"},"author":{"type":"string"},"run_ids":{"type":"array","items":{"type":"string"}},"body":{"type":"string"}},"required":["theory_id","body"]},
      example: { theory_id: 'TH-093', kind: 'note', author: 'rae', run_ids: ['fs-th093-s1'], body: 'Hidden tests all pass on three seeds.' },
      run(s, a = {}, ctx) {
        const who = me(s, ctx);
        const t = s.theories[a.theory_id];
        if (!t) throw new Error('404 unknown theory: ' + a.theory_id);
        if (!String(a.body || '').trim()) return refuse('FIELD_REQUIRED', 'body is required', { field: 'body' });
        t.logs = [...(t.logs || []), { kind: a.kind || 'note', author: a.author || who, run_ids: a.run_ids || [], body: String(a.body) }];
        return { ok: true, applied: true, theory_id: t.theory_id, logs: t.logs.length };
      },
    },
    next_experiment_steps: {
      implements: ["EXPERIMENT-BRIEF","EXPERIMENT-TRACKER","SHARED-EXPERIMENT-PLAN"],
      doc: "Return the ready frontier of a question's experiment plan: nodes ready to start, in-progress nodes ready to complete, open blocking decisions, untested theories, missing links, and warnings. (REST: GET /api/v1/questions/{question_id}/plan/next)",
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"}},"required":["question_id"]},
      example: { question_id: 'Q-SPEC' },
      run(s, a = {}, ctx) {
        const plan = planOf(s, a.question_id);
        if (!plan) throw new Error('404 no experiment plan for ' + a.question_id);
        return planBrief(s, plan);
      },
    },
    create_experiment_plan: {
      auth: true,
      implements: ["EXPERIMENT-TRACKER","SHARED-EXPERIMENT-PLAN"],
      doc: "Create a question's experiment plan from a built-in playbook (standard-research-loop-v1, calibration-only, wave-only) or custom DAG. Pass arm_theories (object mapping arm name -> registered theory_id, e.g. {\"H1\": \"TH-167\"}) to bind wave arms to theories. Pass replace=true to replace an existing plan (adding force=true with override_reason if completed steps exist). Runner tokens allowed on owned questions. (REST: POST /api/v1/questions/{question_id}/plan)",
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"playbook":{"type":"string","description":"Built-in playbook: `standard-research-loop-v1` (default), `calibration-only`, `wave-only`, or `custom`."},"wave":{"type":"string","description":"Optional wave id for the initial wave (default: `<question_id_lower>w1`, e.g. `q6w1`)."},"benchmarks":{"type":"array","items":{"type":"string"},"description":"Benchmarks to schedule run targets on (optional; defaults to the question's linked benchmarks)."},"model":{"type":"string","description":"Target model (optional; defaults to `question.baseline_model`)."},"arms":{"type":"array","items":{"type":"string"},"description":"Arms to schedule (e.g. `[\"CONTROL\", \"TH-001\"]`). Defaults to `[\"CONTROL\"]`."},"arm_theories":{"type":"object","description":"Optional mapping from arm name to registered theory_id (e.g. `{\"H1\": \"TH-167\"}`)."},"n":{"type":"integer","description":"Target N per arm for the scored wave (default: 6)."},"calibration_n":{"type":"integer","description":"Target N for the calibration CONTROL batch (default: 10)."},"instrument":{"type":"string","description":"Optional instrument tag to pin on run targets."},"task_subset":{"type":"string","description":"Optional task subset (default `all`)."},"retrospective_calibration":{"type":"boolean","description":"Mark the built-in calibration node as retrospective (uses prior runs/benchmarks instead of scheduling new CONTROL run targets)."},"source_benchmarks":{"type":"array","items":{"type":"string"},"description":"Optional source benchmark IDs for retrospective calibration (stored on the calibration node's `spec.source_benchmarks`)."},"source_run_ids":{"type":"array","items":{"type":"string"},"description":"Optional source run IDs for retrospective calibration (stored on the calibration node's `spec.source_run_ids`)."},"subjects_tbd":{"type":"boolean","description":"Mark the built-in framing node with `subjects_tbd: true` (allows `baseline_model: null` and no linked benchmarks yet)."},"nodes":{"type":"array","items":{"type":"object"},"description":"Custom nodes (used when `playbook == \"custom\"` or to append extra nodes)."},"edges":{"type":"array","items":{"type":"object"},"description":"Custom edges (used when `playbook == \"custom\"` or to append extra edges)."},"run_targets":{"type":"array","items":{"type":"object"},"description":"Custom run targets (used when `playbook == \"custom\"` or to append extra targets)."},"replace":{"type":"boolean","description":"Replace an existing plan for this question if true; otherwise refuse `already_exists`."},"force":{"type":"boolean","description":"Required with `replace: true` when the existing plan has completed (`done`/`failed`) steps."},"override_reason":{"type":"string","description":"Required when `force: true`."}},"required":["question_id"]},
      example: { question_id: 'Q-REASON', playbook: 'standard-research-loop-v1', benchmarks: ['frontier-spec-ab'], model: 'gemini-4-hydrogen-medium', arms: ['CONTROL', 'TH-300'], n: 3 },
      run(s, a = {}, ctx) {
        const who = me(s, ctx);
        const q = s.questions[a.question_id];
        if (!q) throw new Error('404 unknown question: ' + a.question_id);
        if (a.playbook && !PLAN_PLAYBOOKS.includes(a.playbook)) return refuse('REFUSED', "unknown playbook '" + a.playbook + "'; expected one of: " + PLAN_PLAYBOOKS.join(', '), {});
        s.plans = s.plans || {};
        if (s.plans[q.question_id] && !a.replace) return refuse('already_exists', q.question_id + ' already has an experiment plan; amend it, or pass replace', {});
        const plan = buildPlan(q, a, who);
        if (!plan.nodes.length) return refuse('REFUSED', 'plan must contain at least one node', {});
        s.plans[q.question_id] = plan;
        return { ok: true, applied: true, ahead: 'The plan has ' + plan.nodes.length + ' steps, done one at a time. A step that needs runs is several tasks (run one, run the rest, close), and you are given one task at a time. This answer is your first task. Do it, make the calls it lists, then call next_experiment_steps for the next one.', ...planBrief(s, plan) };
      },
    },
    complete_experiment_step: {
      auth: true,
      implements: ["EXPERIMENT-TRACKER","SHARED-EXPERIMENT-PLAN"],
      doc: "Complete an experiment plan step with outcome_note, structured outcome (passed/failed/inconclusive/imported), and optional verified evidence (run_ids, source_run_ids, approval_ref, reason, code_ref, gate_ids, theory_log_ids, benchmark_updates). Checks live run targets, derived calibration band, and guardrails unless force=true with override_reason. Runner tokens allowed on owned questions (runner-closed PREREG steps still require an owner-answered plan_decision before benchmark_updates are authorized). (REST: POST /api/v1/questions/{question_id}/plan/nodes/{node_id}/complete)",
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"node_id":{"type":"string"},"outcome_note":{"type":"string","description":"Summary of what was done and evidence (commit SHA, PREREG/RESULTS paths, theory log IDs)."},"outcome":{"type":"string","description":"Structured step outcome: `\"passed\"` (default), `\"failed\"`, `\"inconclusive\"`, or `\"imported\"` (pre-batch gate steps only, with verified `source_run_ids`, `approval_ref`, and `reason`/`note`)."},"evidence":{"type":"object","description":"Optional verified structured evidence (run_ids, source_run_ids, approval_ref, reason, code_ref, gate_ids, theory_log_ids, n, band_ok)."},"force":{"type":"boolean","description":"Optional override when run targets or gates are intentionally incomplete (e.g. stop-rule triggered)."},"override_reason":{"type":"string","description":"Required when `force: true`."}},"required":["question_id","node_id","outcome_note"]},
      example: { question_id: 'Q-SPEC', node_id: 'rae-wave-1', outcome_note: 'All nine runs in; TH-093 leads.', outcome: 'passed' },
      run(s, a = {}, ctx) {
        const who = me(s, ctx);
        const plan = planOf(s, a.question_id);
        if (!plan) throw new Error('404 no experiment plan for ' + a.question_id);
        const n = plan.nodes.find((x) => x.node_id === a.node_id);
        if (!n) throw new Error('404 unknown plan node ' + a.node_id + ' on ' + a.question_id);
        if (!String(a.outcome_note || '').trim()) return refuse('REFUSED', 'outcome_note must be non-empty', {});
        const outcome = String(a.outcome || 'passed').toLowerCase();
        if (!['passed', 'failed', 'inconclusive', 'skipped', 'imported'].includes(outcome)) return refuse('REFUSED', 'outcome must be one of: passed, failed, inconclusive, skipped, imported', {});
        const missing = ((a.evidence && a.evidence.run_ids) || []).filter((id) => !s.runs.some((r) => r.run_id === id));
        if (missing.length) return refuse('REFUSED', 'evidence.run_ids cites unknown run_id(s): ' + missing.join(', '), {});
        const v = planView(s, plan).nodes.find((x) => x.node_id === n.node_id);
        const unmet = [];
        if (v.observed.unsatisfied_deps.length) unmet.push('upstream dependencies not satisfied: ' + v.observed.unsatisfied_deps.join(', '));
        if (v.open_decisions.length) unmet.push('open decisions blocking node: ' + v.open_decisions.join(', '));
        if (outcome !== 'failed') {
        for (const t of v.run_targets) {
        if (t.observed.remaining > 0) unmet.push(t.benchmark_id + ' ' + t.arm + ' (' + t.model + '): ' + t.observed.ok + '/' + t.target_n + ' ok runs (' + t.observed.remaining + ' remaining)');
        if (t.gates.smoke !== 'not_required' && t.gates.smoke !== 'passed') unmet.push(t.benchmark_id + ' ' + t.arm + ': smoke gate is ' + t.gates.smoke);
        }
        if (n.kind === 'calibration' && v.run_targets.length && v.observed.ok_runs < n.spec.calibration_n) unmet.push('calibration node ' + n.node_id + ' has ' + v.observed.ok_runs + '/' + n.spec.calibration_n + ' ok runs (calibration_n=' + n.spec.calibration_n + ')');
        }
        if (unmet.length && !a.force) return { ok: false, applied: false, code: 'guardrail_failed', reason: 'Step ' + n.node_id + ' has unmet completion guardrails; satisfy them or pass force=true with override_reason.', unmet };
        if (unmet.length && !String(a.override_reason || '').trim()) return refuse('REFUSED', 'force=true requires a non-empty override_reason', {});
        Object.assign(n, { status: outcome === 'failed' ? 'failed' : 'done', outcome, outcome_note: String(a.outcome_note).trim() + (unmet.length ? ' [override: ' + String(a.override_reason).trim() + ']' : ''), evidence: a.evidence || null, completed_by: who, last_activity_at: SIM_NOW_ISO });
        plan.revision += 1;
        return { ok: true, applied: true, completed: n.node_id, ...planBrief(s, plan, { receipt: true }) };
      },
    },
    raise_plan_decision: {
      auth: true,
      implements: ["EXPERIMENT-TRACKER","SHARED-EXPERIMENT-PLAN"],
      doc: "Open a human decision checkpoint on an experiment plan node, blocking the node until answered. Runner tokens allowed on owned questions. (REST: POST /api/v1/questions/{question_id}/plan/decisions)",
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"decision_id":{"type":"string"},"node_id":{"type":"string"},"question_text":{"type":"string"},"options":{"type":"array","items":{"type":"object"}},"recommended":{"type":"string"}},"required":["question_id","decision_id","node_id","question_text","options"]},
      example: { question_id: 'Q-SPEC', decision_id: 'D-1', node_id: 'rae-wave-1', question_text: 'Run a fourth seed?', options: [{ key: 'yes', label: 'Run it' }, { key: 'no', label: 'Stop at three' }], recommended: 'no' },
      run(s, a = {}, ctx) {
        me(s, ctx);
        const plan = planOf(s, a.question_id);
        if (!plan) throw new Error('404 no experiment plan for ' + a.question_id);
        if (!a.decision_id || !a.question_text || !(a.options || []).length) return refuse('REFUSED', 'decision_id, question_text, and at least one option are required', {});
        const n = plan.nodes.find((x) => x.node_id === a.node_id);
        if (!n) throw new Error('404 unknown plan node ' + a.node_id + ' on ' + a.question_id);
        if (plan.decisions.some((d) => d.decision_id === a.decision_id)) return refuse('already_exists', 'decision ' + a.decision_id + ' already exists', {});
        const d = { decision_id: a.decision_id, question_id: plan.question_id, node_id: n.node_id, question_text: a.question_text, options: a.options, recommended: a.recommended || null, status: 'open', answer_key: null, answer_note: null, answered_by: null, answered_at: null, created_at: SIM_NOW_ISO };
        plan.decisions.push(d);
        if (['pending', 'in_progress'].includes(n.status)) n.status = 'blocked';
        return { ok: true, applied: true, decision_id: d.decision_id, status: d.status, ...planBrief(s, plan, { receipt: true }) };
      },
    },
    answer_plan_decision: {
      auth: true,
      implements: ["EXPERIMENT-TRACKER","SHARED-EXPERIMENT-PLAN"],
      doc: "Question owner (JWT session only, not runner tokens): answer an open plan decision checkpoint, unblocking the node and emitting plan.decision_answered. (REST: POST /api/v1/questions/{question_id}/plan/decisions/{decision_id}/answer)",
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"decision_id":{"type":"string"},"answer_key":{"type":"string"},"answer_note":{"type":"string"}},"required":["question_id","decision_id","answer_key"]},
      example: { question_id: 'Q-SPEC', decision_id: 'D-1', answer_key: 'no', answer_note: 'Three seeds is what we pre-registered.' },
      run(s, a = {}, ctx) {
        const who = me(s, ctx);
        const q = s.questions[a.question_id];
        if (!q) throw new Error('404 unknown question: ' + a.question_id);
        const plan = planOf(s, a.question_id);
        if (!plan) throw new Error('404 no experiment plan for ' + a.question_id);
        if (q.owner !== who) return refuse('not_owner', a.question_id + ' is owned by ' + q.owner + '; only the owner answers its plan decisions', { owner: q.owner, caller: who });
        const d = plan.decisions.find((x) => x.decision_id === a.decision_id);
        if (!d) throw new Error('404 unknown decision ' + a.decision_id + ' on ' + a.question_id);
        if (d.status !== 'open') return refuse('REFUSED', 'decision ' + d.decision_id + ' is already ' + d.status, {});
        if (!d.options.some((o) => o.key === a.answer_key)) return refuse('REFUSED', "invalid answer_key '" + a.answer_key + "'", {});
        Object.assign(d, { status: 'answered', answer_key: a.answer_key, answer_note: a.answer_note || null, answered_by: who, answered_at: SIM_NOW_ISO });
        const n = plan.nodes.find((x) => x.node_id === d.node_id);
        if (n.status === 'blocked' && !plan.decisions.some((x) => x.node_id === n.node_id && x.status === 'open')) n.status = 'pending';
        return { ok: true, applied: true, decision_id: d.decision_id, answer_key: d.answer_key, answered_by: d.answered_by, ...planBrief(s, plan, { receipt: true }) };
      },
    },
    forgejo_push_token: {
      auth: true,
      implements: ["SERVER-TOOLS","QUESTION-REPO-PAPERS"],
      doc: "Provision the authenticated caller's Forgejo account and personal fork (<username>/<upstream_repo>, defaulting to theorycraft/research), revoke any previous push token, and mint a short-lived write:repository push token. Accepts optional upstream_repo (\"<owner>/<repo>\" or bare \"<repo>\"). Requires an interactive signed-in OAuth session (API/runner tokens are refused with RUNNER_TOKEN_FORBIDDEN); fails closed if unauthenticated. Never grants write access to upstream repositories. (REST: POST /api/v1/forgejo/push-token)",
      inputSchema: {"type":"object","properties":{"ttl_hours":{"type":"integer","description":"Requested token lifetime in hours (default 4, clamped to 1..=12)."},"upstream_repo":{"type":"string","description":"Optional upstream Forgejo repository to fork into the caller's personal namespace (`\"<owner>/<repo>\"` or bare `\"<repo>\"`, which defaults owner to `THEORYCRAFT_FORGEJO_ORG`, default `\"theorycraft\"`). Defaults to `{org}/{default_repo}` (`theorycraft/research`). Never grants write access to the upstream repository."}}},
      example: { ttl_hours: 8, upstream_repo: 'questions/Q-SPEC' },
      run(s, a = {}, ctx) {
        const who = me(s, ctx);
        return { username: who, token: '(a short-lived Forgejo push token, shown once)', expires_in_hours: Number(a.ttl_hours || 8), fork: a.upstream_repo ? who + '/' + String(a.upstream_repo).split('/').pop() : null };
      },
    },
    list_repo_pull_requests: {
      auth: true,
      implements: ["SERVER-TOOLS","QUESTION-REPO-PAPERS"],
      doc: "List open Forgejo pull requests awaiting review across question and benchmark repositories owned by the authenticated caller. Excludes draft PRs by default (from both pull_requests and count) unless include_drafts=true is passed; accepts optional repo filter (\"<owner>/<repo>\" or bare \"<repo>\"). (REST: GET /api/v1/profile/pull-requests)",
      inputSchema: {"type":"object","properties":{"repo":{"type":"string","description":"Optional repository filter (`\"<owner>/<repo>\"` or bare `\"<repo>\"`, which defaults owner to `THEORYCRAFT_FORGEJO_ORG`). Must be a repo owned by the authenticated caller."},"include_drafts":{"type":"boolean","description":"Include draft pull requests (`draft == true`). Defaults to `false` (drafts excluded from both `pull_requests` and `count`)."}}},
      example: { repo: 'questions/Q-SPEC' },
      run(s, a = {}, ctx) {
        me(s, ctx);
        return { pull_requests: (s.pulls || []).filter((p) => (!a.repo || p.owner + '/' + p.repo === a.repo) && (a.include_drafts || !p.draft)) };
      },
    },
    get_pull_request: {
      auth: true,
      implements: ["SERVER-TOOLS","QUESTION-REPO-PAPERS"],
      doc: "Fetch Forgejo pull request metadata (title, body, author, state, draft, mergeable, head/base branches, additions, deletions, changed_files) and the changed file list for {owner}/{repo}#{number}. Requires an authenticated caller. (REST: GET /api/v1/forgejo/pulls/{owner}/{repo}/{number})",
      inputSchema: {"type":"object","properties":{"owner":{"type":"string","description":"Forgejo repository owner/org (e.g. `\"theorycraft\"` or `\"duane\"`)."},"repo":{"type":"string","description":"Forgejo repository name (e.g. `\"Q4\"` or `\"theory-yield-q4\"`)."},"number":{"type":"integer","description":"Pull request number (>= 1)."}},"required":["owner","repo","number"]},
      example: { owner: 'questions', repo: 'Q-SPEC', number: 1 },
      run(s, a = {}, ctx) {
        me(s, ctx);
        const p = (s.pulls || []).find((x) => x.owner === a.owner && x.repo === a.repo && x.number === Number(a.number));
        if (!p) throw new Error('404 unknown pull request: ' + a.owner + '/' + a.repo + '#' + a.number);
        return p;
      },
    },
    merge_pull_request: {
      auth: true,
      implements: ["SERVER-TOOLS","QUESTION-REPO-PAPERS"],
      doc: "Merge a Forgejo pull request ({owner}/{repo}#{number}) on behalf of the authenticated repository owner via Forgejo Sudo. Strictly gated to the owner of the question or benchmark repository (403 FORBIDDEN otherwise). Supports method ('merge' | 'squash' | 'rebase', default 'merge') and optional delete_branch_after_merge. IMPORTANT: merging a PR does NOT certify any runs — certification is a separate ledger flag set via certify_run. (REST: POST /api/v1/forgejo/pulls/{owner}/{repo}/{number}/merge)",
      inputSchema: {"type":"object","properties":{"owner":{"type":"string","description":"Forgejo repository owner/org (e.g. `\"theorycraft\"` or `\"duane\"`)."},"repo":{"type":"string","description":"Forgejo repository name (e.g. `\"Q4\"` or `\"theory-yield-q4\"`)."},"number":{"type":"integer","description":"Pull request number (>= 1)."},"method":{"type":"string","description":"Merge strategy: `\"merge\"` (default), `\"squash\"`, or `\"rebase\"`."},"delete_branch_after_merge":{"type":"boolean","description":"Delete the head branch after merge (default `false`)."}},"required":["owner","repo","number"]},
      example: { owner: 'questions', repo: 'Q-SPEC', number: 1, method: 'squash' },
      run(s, a = {}, ctx) {
        const who = me(s, ctx);
        const p = (s.pulls || []).find((x) => x.owner === a.owner && x.repo === a.repo && x.number === Number(a.number));
        if (!p) throw new Error('404 unknown pull request: ' + a.owner + '/' + a.repo + '#' + a.number);
        const q = s.questions[a.repo];
        if (q && q.owner !== who) return refuse('not_owner', 'only the owner of ' + a.repo + ' merges into its repo', { owner: q.owner, caller: who });
        Object.assign(p, { state: 'merged', merged_by: who, method: a.method || 'merge' });
        return { ok: true, applied: true, number: p.number, state: p.state };
      },
    },
    list_issues: {
      implements: ["SERVER-TOOLS"],
      doc: "Search and list issues on the public Theorycraft Forgejo issue tracker (default theorycraft/theorycraft, configurable via THEORYCRAFT_FORGEJO_ISSUES_REPO). Public read — use before report_issue to check for duplicates. Accepts optional q search query, state ('open' | 'closed' | 'all', default 'open'), and limit (1..=50, default 20). (REST: GET /api/v1/issues)",
      inputSchema: {"type":"object","properties":{"q":{"type":"string","description":"Optional search query to filter issues (useful for duplicate checks before filing)."},"state":{"type":"string","description":"Issue state filter: `\"open\"` (default), `\"closed\"`, or `\"all\"`."},"limit":{"type":"integer","description":"Maximum number of issues to return (default 20, clamped to 1..=50)."}}},
      example: { q: 'leaderboard', state: 'open', limit: 10 },
      run(s, a = {}, ctx) {
        const q = String(a.q || '').toLowerCase();
        return { issues: (s.issues || []).filter((i) => (!a.state || i.state === a.state) && (!q || (i.title + ' ' + i.body).toLowerCase().includes(q))).slice(0, Number(a.limit || 20)) };
      },
    },
    report_issue: {
      auth: true,
      implements: ["SERVER-TOOLS"],
      doc: "File a bug report or feature request on the Theorycraft Forgejo issue tracker (default theorycraft/theorycraft) under the authenticated caller's linked Forgejo account via Sudo. Requires a signed-in caller (OAuth JWT; runner tokens are refused) linked to a Forgejo account (422 FORGEJO_ACCOUNT_NOT_LINKED otherwise). Appends a safe diagnostics footer and redacts any accidentally included tokens; never include credentials in title or body. Check list_issues first to avoid duplicates. (REST: POST /api/v1/issues)",
      inputSchema: {"type":"object","properties":{"title":{"type":"string","description":"Concise issue title (required, non-empty)."},"body":{"type":"string","description":"Issue description and reproduction details (required, non-empty; never include tokens or secrets)."},"tool_or_route":{"type":"string","description":"Optional MCP tool name or REST route related to this issue (e.g. `\"record_run\"` or `\"POST /api/v1/runs\"`)."},"request_id":{"type":"string","description":"Optional server `request_id` associated with a failure."},"labels":{"type":"array","items":{"type":"string"},"description":"Optional label names (e.g. `[\"bug\"]` or `[\"enhancement\"]`)."}},"required":["title","body"]},
      example: { title: 'score_runs refuses without a model', body: 'Expected a default; got model_required.', tool_or_route: 'score_runs', labels: ['bug'] },
      run(s, a = {}, ctx) {
        const who = me(s, ctx);
        for (const k of ['title', 'body']) if (!String(a[k] || '').trim()) return refuse('FIELD_REQUIRED', k + ' is required', { field: k });
        s.issues = s.issues || [];
        const i = { number: s.issues.length + 1, title: String(a.title), body: String(a.body), tool_or_route: a.tool_or_route || null, request_id: a.request_id || null, labels: a.labels || [], state: 'open', reported_by: who };
        s.issues.push(i);
        return { ok: true, applied: true, number: i.number, url: 'https://git.theorycraft.gigamind.io/theorycraft/issues/' + i.number };
      },
    },
  },

  resources: {},

  skills: {
    'build-benchmark': {
      implements: ['BUILD-SKILL', 'BUILD-TURN', 'BUILD-PRESENCE'],
      summary: 'How to build a benchmark to the minimum standard: read the build, do the current step (write-up, scoring setup, tasks, grader, pilot runs, review, sensitivity), record the evidence, and stop when it is the owner\'s turn.',
      body: [
        "# Building a benchmark to the minimum standard",
        "A build takes a benchmark from an idea to a pinned version 1 in seven steps: write-up, scoring setup, tasks, grader, pilot runs, review, sensitivity. The ledger keeps the checklist; you do the work. Whoever told you to work on the build is the benchmark owner unless they say otherwise.",
        "## The loop",
        "1. Call `read_benchmark_build {benchmark_id}`. `task` is the one thing to do now: read `what_you_need_to_know`, make the calls in `calls_to_make` (their values are a worked example of a good answer; write your own), and you are finished when `success` holds. A call that records work answers with a short receipt, not a task: call `read_benchmark_build` again and act on the task it gives. Never work ahead from memory of the steps. `turn` says whether the task is yours or the owner's. Reading the build marks you as the agent working on it.",
        "2. If `now.state` is `your_turn`, the step waits for the owner. Tell them what it needs and stop. Do not do the owner's part for them (accepting the write-up, choosing the pilot model, waiving a criterion). A review queue is yours only when the owner handed it to you.",
        "3. Otherwise do the step. Call `set_build_activity {benchmark_id, note}` when you start and whenever what you are doing changes: the owner's screen shows that line.",
        "4. Record what you did (below), read the build again, and carry on until it is the owner's turn or the build is done.",
        "## The steps",
        "1. **Write-up.** Draft from the repo and the owner's one-line statement of what it should measure: what is measured, what is out of scope, how far the claim generalises, how to read a score. Write it as `BENCHMARK.md` in the repo and file the whole file with `submit_writeup {benchmark_id, path, markdown}`; the ledger lints it and lists any problems by line. It then waits for the owner. When they ask for a change it arrives as `writeup.pending`; revise, record again, and it goes back to them.",
        "2. **Scoring setup.** The measurement type, official scorer and control type were set when the benchmark was created. The owner chooses the pilot model (`configure_benchmark_build`). If no built-in scorer fits, build one with the build-scorer skill, `register_scorer`, then `set_official_scorer`; the build picks it up.",
        "3. **Tasks.** Every item needs a sealed reference solution that passes its grader (`REFERENCE-SOLUTIONS`), a sandbox the answers cannot be read from (`ISOLATION`), a hidden split, and a version pinned to a commit. Hidden split and pin are read from the ledger; record evidence for the other two.",
        "4. **Grader.** Run the four grader controls on every item and record them as `GRADER-CONTROLS`: the reference solution passes, a do-nothing agent fails, a valid alternative passes, a lazy patch fails. For a judge-scored benchmark the judge check comes in step 6.",
        "5. **Pilot runs.** Run at least 10 CONTROL runs on the pilot model, out of the box. For each: `record_run` with `status: \"running\"`, `tags.stage: \"pilot\"` and the `code_ref`; `report_run_progress` every so often and whenever something changes; `append_run_outcomes`; `complete_run`. A run that goes quiet for 10 minutes shows as stalled.",
        "6. **Review.** `read_review_queue {benchmark_id, queue}` lists what to review: `item_review`, `pilot_audit` (one whole control run), `dead_items` (items no control run passed), and `judge_labels` (30 outputs labelled blind; the judge's verdicts stay hidden until all 30 are in). Give verdicts with `submit_review`; a verdict that blocks needs a note. Review only queues the owner handed to you. The judge check is never handed over: only a person labels it, in the app.",
        "7. **Sensitivity.** With the pilot in, the owner confirms the inference engine (`set_inference_engine`) and the smallest effect worth reporting (`set_delta_min`); see the benchmark-calibration skill for how to choose them. Record the remaining measured criteria the build lists.",
        "## Rules",
        "- Evidence is recorded against the current benchmark version. A new version (`create_benchmark_version`) reopens the criteria that depend on the items.",
        "- Measured evidence is checked against the bar: record what you measured, not what would pass.",
        "- A criterion that cannot be met is the owner's to waive (`waive_build_criterion`, with a reason). Say why it cannot be met and ask.",
        "- Runs recorded before the build is ready are kept and labelled below standard; they are not thrown away.",
        "- If you are signed out or disconnected, the owner sees that no agent is on the build and gets a line to paste into a new session. Picking the build up again is step 1 of the loop.",
      ].join('\n'),
    },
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
        "2. `--describe` prints JSON metadata: `{ id, direction: \"higher\"|\"lower\", unit, applies_to, description, explanation, floor_kind, floor?, ceiling? }`. **The scorer owns its meaningful zero**, so it must say what a score of nothing is: `floor_kind: \"fixed\"` with `floor` and `ceiling` (e.g. 0 and 1 for a pass rate; 2.0 and 0.0 for bits per base, where lower is better, so the ceiling is the smaller number), or `\"data_dependent\"` when the floor and ceiling depend on the items scored (a bits scorer: every test failing .. every test passing), or `\"none\"` (the default) when the score has no meaningful zero or no ceiling (an unbounded speedup). The ledger draws progress bars only from what the scorer declares.",
        '3. Batch scoring via stdin/stdout (1 subprocess spawn per benchmark):',
        '   - stdin:  `{ benchmark, priors, control_runs, runs }` (each run carries full raw `outcomes[]`)',
        "   - stdout: `{ scores: { \"<run_id>\": { value: <number>, floor?: <number>, ceiling?: <number>, details?: <object> } } }`. A `data_dependent` scorer MUST return a finite `floor` and a different `ceiling` with every score, measured on one item set for all runs of a comparison (the control runs fix it); the ledger refuses the batch otherwise. Progress = (value - floor) / (ceiling - floor): 0 is the floor, 1 the ceiling.",
        "4. Register & cache: call `register_scorer` (POST /api/v1/benchmarks/{benchmark_id}/scorers). Scores are cached in SQLite keyed by `(run_id, scorer_id, plugin_sha256)` so editing a plugin auto-invalidates only its cached scores.",
        "5. Preview safely with `score_runs` (POST /api/v1/benchmarks/{benchmark_id}/score) for one model: pass `model`, or the answer is a `model_required` refusal whose `details.models` lists the models with data on the benchmark (the ledger never picks a default model). Then promote with `set_official_scorer` (PATCH /api/v1/benchmarks/{benchmark_id}/official-scorer) to re-rank all tested theories (for `model`, or for every model with runs under `by_model` when it is omitted).",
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
    {
      tests: 'BUILD-EVIDENCE',
      label: 'no stored evidence is missing a field its criterion names',
      check: (_ev, s) => Object.values(s.builds || {}).every((bd) => Object.entries(bd.evidence).every(([id, e]) => criterion(id).fields.every((f) => has(e[f])))),
    },
    {
      tests: 'BUILD-REVIEW',
      label: 'every stored review names who gave it and whether that was a person or an agent',
      check: (_ev, s) => Object.values(s.builds || {}).every((bd) => Object.values(bd.reviews).every((q) => Object.values(q).every((r) => has(r.by) && ['human', 'agent'].includes(r.by_kind)))),
    },
    {
      tests: 'BUILD-TURN',
      label: 'every build is in exactly one of agent_working, your_turn, no_agent or done',
      check: (_ev, s) => Object.keys(s.builds || {}).every((id) => ['agent_working', 'your_turn', 'no_agent', 'done'].includes(turnState(s, id).state)),
    },
    {
      tests: 'BUILD-WAIVER',
      label: 'every waiver names who waived it and why',
      check: (_ev, s) => Object.values(s.builds || {}).every((bd) => Object.values(bd.waivers).every((w) => has(w.by) && has(w.reason))),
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
              user('Look it up again rather than going from memory: which questions and benchmarks do I own?'),
              call('whoami'),
              expect('OWNERSHIP', 'whoami lists what the signed-in identity owns: the seeded question and the three seeded benchmarks', (_s, last) => last.identity === 'rae' && last.owns.questions.join() === 'Q-SPEC' && last.owns.benchmarks.length === 3),
              say('You own the spec question, Q-SPEC, and the three seeded benchmarks: frontier-spec-ab, lossy-dna and promql.'),
              stop(),
            ],
          ),
        ], { needs: 'none' },
      ),
      scene(
        'The rest of the server\'s tools answer from the same ledger',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          user('Is the ledger up, and what questions and runs does it hold?'),
          call('health'),
          expect('SERVER-TOOLS', 'health answers without a question or a benchmark in hand', (_s, last) => last.status === 'ok' && last.benchmarks === 3),
          call('list_questions'),
          expect('SERVER-TOOLS', 'list_questions lists the open questions with their owner and linked benchmarks', (_s, last) => last.questions.map((q) => q.question_id).join() === 'Q-SPEC,Q-REASON' && last.questions[0].owner === 'rae'),
          call('list_runs', { benchmark_id: 'frontier-spec-ab', offset: 2, limit: 2 }),
          expect('SERVER-TOOLS', 'list_runs answers one short page with one run of each kind, a control run and a theory run, plus how many there are and where the next page starts', (_s, last) => last.runs.length === 2 && last.runs[0].arm === 'CONTROL' && last.runs[0].theory_id === null && last.runs[1].theory_id === 'TH-093' && last.total === 15 && last.next === 4),
          say('The ledger is up. It holds two open questions, Q-SPEC (yours) and Q-REASON. On frontier-spec-ab I pulled one short page of runs: a control run and a TH-093 run.'),
          stop(),
        ], [], { needs: 'none' },
      ),
      scene(
        'A second session of the same account acts as the same identity',
        [
          start('rae-desktop', { agent: 'rae-desktop' }),
          user('Who am I signed in as in Theorycraft on this machine?'),
          call('whoami'),
          expect('AUTH-SESSIONS', 'a new session holds no token yet: identity null', (_s, last) => last.identity === null && last.authenticated === false),
          signIn('rae'),
          call('whoami'),
          expect('AUTH-SESSIONS', 'the desktop session, signed in with the same account, acts as rae', (_s, last) => last.identity === 'rae'),
          say('Same account, second machine: you are rae here too.'),
          stop(),
        ], [], { needs: 'none' },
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
        ], [], { needs: 'none' },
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
        ], [], { needs: 'none' },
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
        ], { needs: 'none' },
      ),
      scene(
        'A benchmark whose code is not on GitHub is refused',
        [
          start('kim', { agent: 'kim' }),
          signIn('kim'),
          user('Add my benchmark lit-recall-2; its code is in kim/bench-lit-recall-2, on main. It is a pass/fail battery scored with jeffreys_net_bits, in bits, higher is better.'),
          call('create_benchmark', { benchmark_id: 'lit-recall-2', measurement_class: 'binary_battery', official_scorer: 'jeffreys_net_bits', official_scorer_direction: 'higher', official_scorer_unit: 'bits', code_ref: { repo: 'kim/bench-lit-recall-2', commit: 'main' } }),
          expect('BENCHMARK-REGISTRATION', 'a benchmark naming a repo that is not on GitHub is refused and nothing is created', (s, last) => last.code === 'code_not_found' && !s.benchmarks['lit-recall-2']),
          say('kim/bench-lit-recall-2 is not on GitHub, so the benchmark was not created. Push the code first, or check the repo name.'),
          stop(),
        ], [], { needs: 'none' },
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
        ], [], { needs: 'none' },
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
        ], [], { needs: 'none' },
      ),
      scene(
        'Anyone submits a control run on a benchmark; it starts uncertified',
        [
          start('kim', { agent: 'kim' }),
          signIn('kim'),
          user('Submit my control run on frontier-spec-ab. The results are in runs/control/kim-ctrl-1.json.'),
          meanwhile('Kim runs the unmodified harness on her machine', () => {}),
          call('submit_run', { run_id: 'kim-ctrl-1', control: true, benchmark_id: 'frontier-spec-ab', code_ref: { repo: 'kim/ctrl', commit: 'c0ffee' }, outcomes: fsOutcomes(['hid_01_dag', 'hid_02_fmt', 'vis_01_parse']) }),
          expect('OPEN-SUBMISSION', 'a control run starts uncertified like any run', (s, last) => last.control === true && s.runs.find((r) => r.run_id === 'kim-ctrl-1').certification === 'uncertified'),
          say("Your control run is recorded and counts in the frontier-spec-ab baseline straight away. If rae, who owns the benchmark, certifies it, it gets a certified badge: his word that the run is sound. That is all certification adds."),
          stop(),
        ], [], { needs: NEEDS.runFiles },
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
              user("Kim's control uses the unmodified harness. Certify it, then show me the certified-only leaderboard."),
              meanwhile('Rae reads the harness config in kim/ctrl on GitHub', () => {}),
              call('certify_run', { run_id: 'kim-ctrl-0', note: 'read the harness config' }),
              call('question_leaderboard', { question_id: 'Q-SPEC', benchmark_id: 'frontier-spec-ab', certified_only: true }),
              expect('CERTIFICATION', 'once the benchmark owner certifies it, the control is in the certified baseline too (4 controls)', (_s, last) => last.control_n === 4),
              say('kim-ctrl-0 is certified, so the certified-only baseline is four controls as well.'),
              stop(),
            ],
          ),
        ], { needs: 'none' },
      ),
    ],
    '3. Opening a research question': [
      scene(
        'Anyone creates an open research question and owns it',
        [
          start('ana', { agent: 'ana' }),
          signIn('ana'),
          user('Create a question with the id Q-LIT, titled "Can an agent find the relevant literature?".'),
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
        ], { needs: 'none' },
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
        ], [], { needs: 'none' },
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
        ], [], { needs: 'none' },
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
        ], [], { needs: 'none' },
      ),
    ],
    '4. Adding a theory to a question and tracking progress': [
      scene(
        'Anyone submits a theory and as many runs as they like',
        [
          start('kim', { agent: 'kim' }),
          signIn('kim'),
          user('Submit my theory TH-201, "Schema-first prompting", against Q-SPEC, then submit my three runs of it on frontier-spec-ab. The results are in runs/th-201/kim-1.json, kim-2.json and kim-3.json.'),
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
              user('Submit a fourth run from runs/th-201/kim-4.json; that one is from commit deadbee.'),
              call('submit_run', { run_id: 'kim-4', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-201', code_ref: { repo: 'kim/th-201', commit: 'deadbee' }, outcomes: fsOutcomes() }),
              expect('BENCHMARK-REGISTRATION', 'a run naming a commit that is not on GitHub is refused and not recorded', (s, last) => last.code === 'code_not_found' && !s.runs.some((r) => r.run_id === 'kim-4')),
              say('Commit deadbee is not in kim/th-201 on GitHub, so the run was not recorded. Push the commit, then submit it again.'),
              stop(),
            ],
          ),
        ], { needs: NEEDS.runFiles },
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
        ], { needs: 'none' },
      ),
      scene(
        "Anyone can rerun someone else's theory; the run is labelled as a reproduction",
        [
          start('kim', { agent: 'kim' }),
          signIn('kim'),
          user("I reran ana's TH-300 from her commit b4d1e5f. Submit my run; the results are in runs/th-300/kim-r1.json."),
          meanwhile("Kim runs ana/th-300 at b4d1e5f on her machine", () => {}),
          call('submit_run', { run_id: 'kim-r1', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-300', code_ref: { repo: 'ana/th-300', commit: 'b4d1e5f' }, outcomes: fsOutcomes() }),
          expect('OPEN-SUBMISSION', "kim's run of ana's theory is recorded, uncertified, and labelled as reproduced by kim", (s, last) => last.reproduced_by === 'kim' && last.theory_submitted_by === 'ana' && s.runs.find((r) => r.run_id === 'kim-r1').certification === 'uncertified'),
          say("Your run of TH-300 is recorded as a reproduction by kim of ana's theory. Like any run it starts uncertified."),
          stop(),
        ], [], { needs: NEEDS.runFiles },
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
        ], [], { needs: 'none' },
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
          user("That's very good, but I reran her code myself before believing it. Submit my rerun; the results are in runs/th-300/rae-r1.json."),
          meanwhile('Rae runs ana/th-300 at b4d1e5f on their machine', () => {}),
          call('submit_run', { run_id: 'rae-r1', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-300', code_ref: { repo: 'ana/th-300', commit: 'b4d1e5f' }, outcomes: fsOutcomes() }),
          expect('OPEN-SUBMISSION', "rae's rerun is recorded as a reproduction by rae", (_s, last) => last.reproduced_by === 'rae'),
          user("My rerun matches hers. Certify ana's two runs and my reproduction, then show me the certified-only leaderboard."),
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
        ], { needs: NEEDS.runFiles },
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
        ], [], { needs: 'none' },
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
        ], { needs: 'none' },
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
        ], [], { needs: 'none' },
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
        ], { needs: 'none' },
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
        ], [], { needs: 'none' },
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
        ], [], { needs: 'none' },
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
        ], { needs: 'none' },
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
          user("I inspected her commit and ran a reproduction; it matches. The results are in runs/th-300/rae-300-r1.json, run on gemini-4-hydrogen-medium. Submit it, certify her two runs and mine, then show me the certified-only leaderboard and the contributor leaderboard."),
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
        ], [], { needs: NEEDS.runFiles },
      ),
    ],
    '8. Building a benchmark: starting the build': [
      scene(
        'New benchmark from the app: nobody is on it until an agent is told',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          meanwhile('The benchmark owner presses New benchmark in the app, fills in the name, what it should measure, the measurement type, the scorer and the repo, and creates it', (w) => {
            w.call('create_benchmark', { benchmark_id: 'sql-tune', type: 'speedup', measurement_class: 'continuous', official_scorer: 'speedup_eval', official_scorer_direction: 'higher', official_scorer_unit: 'x', code_ref: { repo: 'rae/sql-tune', commit: 'main' } }, 'rae');
            w.call('create_benchmark_build', { benchmark_id: 'sql-tune', measures: 'Whether an agent can speed up a slow SQL query without changing its result', as: 'human' }, 'rae');
          }),
          expect('BUILD-CREATE', 'the benchmark exists with rae as owner, created with the ledger\'s required fields, and its build has started and holds what it should measure', (s) => s.benchmarks['sql-tune'].owner === 'rae' && s.benchmarks['sql-tune'].measurement_class === 'continuous' && s.benchmarks['sql-tune'].official_scorer === 'speedup_eval' && !!s.builds['sql-tune'] && /speed up a slow SQL query/.test(s.builds['sql-tune'].measures)),
          expect('BUILD-PRESENCE', 'the first step is the agent\'s but no agent has touched the build: the state is no_agent, never picked up, with a line to paste', (s) => { const n = turnState(s, 'sql-tune'); return n.state === 'no_agent' && n.reason === 'never' && n.step === 'writeup' && /benchmark build for sql-tune/.test(n.paste); }),
          user('Work on the Theorycraft benchmark build for sql-tune: read the build and do the next step.'),
          loadSkill('build-benchmark'),
          expect('BUILD-SKILL', 'the pasted line is enough for the agent to load the build-benchmark skill before it touches the build', () => true),
          call('read_benchmark_build', { benchmark_id: 'sql-tune' }),
          expect('BUILD-PRESENCE', 'the agent\'s first call flips the build to agent_working, by rae\'s agent, since 10:42', (s, last) => full(s, last).now.state === 'agent_working' && full(s, last).now.by === 'rae' && full(s, last).now.since === '10:42'),
          expect('BUILD-TURN', 'the read names the current step (1, write-up) and what to do on it', (s, last) => full(s, last).now.step === 'writeup' && full(s, last).now.step_no === 1 && /Draft the write-up/.test(full(s, last).now.doing) && stepOf(full(s, last), 'writeup').status === 'current' && stepOf(full(s, last), 'scoring').status === 'todo'),
          say('I have picked up the build for sql-tune. It is at step 1 of 7, the write-up, which is mine to draft. The app now shows me as working on it; I will tell you when the draft is ready for you to read.'),
          stop(),
        ], [], { needs: 'none' },
      ),
      scene(
        'Start a build on an existing benchmark: the steps appear and the ledger fills in what it knows',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          user('I want to turn promql-fix into a proper benchmark. Start a build for it and tell me where we are.'),
          call('create_benchmark_build', { benchmark_id: 'promql-fix' }),
          expect('BUILD-STANDARD', 'mvb-v1 arrives as 16 criteria in seven steps, each citing its source; the judge check is n/a for a test battery', (s, last) => full(s, last).standard === 'mvb-v1' && rowsOf(s, 'promql-fix').length === 16 && full(s, last).steps.map((x) => x.step).join() === 'writeup,scoring,tasks,grader,pilot,review,sensitivity' && rowsOf(s, 'promql-fix').every((c) => has(c.source)) && row(s, last, 'JUDGE-LABELS').status === 'n/a'),
          expect('BUILD-BRIEF', 'the answer says seven steps lie ahead, lists them by title only, and gives the task for step 1 and no other', (_s, last) => Object.keys(last).join() === 'ok,applied,ahead,benchmark_id,steps,turn,task' && /seven steps, done one at a time/.test(last.ahead) && last.steps.join(' | ') === '1. Write-up (now) | 2. Scoring setup | 3. Tasks | 4. Grader | 5. Pilot runs | 6. Review | 7. Sensitivity' && last.task.step === 'Step 1 of 7: Write-up' && last.turn === 'agent'),
          expect('BUILD-BRIEF', 'the task has four parts: what you need to know for this step, what success looks like, the calls to make, and a note that their values are a worked example', (_s, last) => Object.keys(last.task).join() === 'step,title,what_you_need_to_know,success,calls_to_make,calls_note' && last.task.title === 'Write the write-up file' && has(last.task.success)),
          expect('BUILD-BRIEF', 'what you need to know can be acted on cold: the goal and why, numbered steps, each of the file\'s five sections explained with good and bad examples, each level of generality spelled out, and what makes a draft wrong', (_s, last) => { const t = last.task.what_you_need_to_know; return /\*\*Goal\.\*\*/.test(t) && /\*\*It is wrong if\*\*/.test(t) && WRITEUP_SECTIONS.every(([h]) => t.includes('`## ' + h + '`')) && ['distribution', 'task', 'domain', 'general'].every((g) => t.includes('- `' + g + '`: ')) && /Good: /.test(t) && /Bad: /.test(t) && /not a citation to a paper/.test(t); }),
          expect('BUILD-BRIEF', 'the call to make is shown whole, and its example file cannot be mistaken for the real thing: every section is marked EXAMPLE, the fields to fill in are in angle brackets, and the lint would refuse it if it were sent as written', (s, last) => { const c = last.task.calls_to_make; const probs = lintWriteup(c[0].args.markdown, s.benchmarks['promql-fix']).problems.map((p) => p.rule); return c.length === 1 && c[0].tool === 'submit_writeup' && c[0].args.benchmark_id === 'promql-fix' && c[0].args.path === 'BENCHMARK.md' && c[0].args.commit === '<commit>' && /^# promql-fix\n/.test(c[0].args.markdown) && !/PromQL/.test(c[0].args.markdown) && probs.includes('example-text') && probs.includes('placeholder') && /Never send either as written/.test(last.task.calls_note); }),
          expect('BUILD-OBSERVED', 'the hidden split and the pinned version are already met, read from the ledger with no evidence recorded', (s, last) => row(s, last, 'HOLDOUT').status === 'met' && row(s, last, 'HOLDOUT').observed.hidden_items === 4 && row(s, last, 'RELEASE-PIN').status === 'met' && Object.keys(s.builds['promql-fix'].evidence).length === 0),
          expect('BUILD-SCORING', 'scoring setup reads the class, scorer, its bounds and the control type from the benchmark, and says the one thing missing: the pilot model', (s, last) => row(s, last, 'SCORING-SETUP').status === 'unmet' && row(s, last, 'SCORING-SETUP').why === 'the pilot model is not chosen' && row(s, last, 'SCORING-SETUP').observed.official_scorer === 'jeffreys_net_bits' && row(s, last, 'SCORING-SETUP').observed.scorer_bounds.floor_kind === 'data_dependent' && row(s, last, 'SCORING-SETUP').observed.control_type === 'stochastic'),
          expect('BUILD-TURN', 'the build is on step 1 with the agent working', (s, last) => full(s, last).now.state === 'agent_working' && full(s, last).now.step === 'writeup'),
          expect('BUILD-READINESS', 'readiness is draft and the next step is the write-up', (s, last) => full(s, last).readiness === 'draft' && full(s, last).next.criterion_id === 'CONSTRUCT' && full(s, last).next.step === 'writeup'),
          say('I started a build for promql-fix against the minimum standard. It has seven steps: write-up, scoring setup, tasks, grader, pilot runs, review and sensitivity. Two things are already ticked from the ledger, the hidden split and the pinned version. I am on step 1 now, drafting the write-up from the repo.'),
          stop(),
        ],
        [
          scene(
            'The agent drafts the write-up and it becomes the owner\'s turn',
            [
              user('Go ahead.'),
              call('set_build_activity', { benchmark_id: 'promql-fix', note: 'Drafting the write-up from README.md and tasks/' }),
              expect('BUILD-PRESENCE', 'the agent-working box carries the note of what the agent is doing', (s, last) => full(s, last).now.state === 'agent_working' && /Drafting the write-up/.test(full(s, last).now.note)),
              call('submit_writeup', wu()),
              expect('BUILD-WRITEUP', 'the draft is recorded as revision 1 with all five sections read out of the file, and is not met yet: it awaits the owner', (s, last) => row(s, last, 'CONSTRUCT').status === 'unmet' && /awaits the owner/.test(row(s, last, 'CONSTRUCT').why) && row(s, last, 'CONSTRUCT').evidence.revision === 1 && has(row(s, last, 'CONSTRUCT').evidence.interpretation)),
              expect('BUILD-WRITEUP-FILE', 'the file passes the lint and is stored whole as revision 1, with the repo, commit and path it lives at, so the app can show it as written and it points at one exact version', (s, last) => last.lint === 'passed' && last.revision === 1 && row(s, last, 'CONSTRUCT').evidence.path === 'BENCHMARK.md' && row(s, last, 'CONSTRUCT').evidence.repo === 'rae/promql-fix' && row(s, last, 'CONSTRUCT').evidence.commit === 'aaa1110' && /^# promql-fix\n\n## What it measures\n/.test(row(s, last, 'CONSTRUCT').evidence.markdown) && row(s, last, 'CONSTRUCT').evidence.claimed_generality === 'task'),
              expect('BUILD-BRIEF', 'recording answers with a receipt, not the next task: where the build is now, whose turn it is, and the call that fetches the next task', (_s, last) => Object.keys(last).join() === 'ok,applied,lint,revision,benchmark_id,now_at,turn,next' && last.now_at === 'Step 1 of 7: Write-up' && last.turn === 'owner' && /^Call read_benchmark_build \{ benchmark_id: "promql-fix" \}/.test(last.next)),
              expect('BUILD-TURN', 'the state is now your_turn on the write-up, with the default action to read the draft; it cannot be handed to an agent', (s, last) => full(s, last).now.state === 'your_turn' && full(s, last).now.step === 'writeup' && /ask for a change, or accept it/.test(full(s, last).now.action) && full(s, last).now.can_hand_to_agent === false),
              call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
              expect('BUILD-BRIEF', 'asked for the next task, the answer is the owner\'s: read the draft, then accept it or say what to change', (_s, last) => last.turn === 'owner' && last.steps[0] === '1. Write-up (now)' && last.task.title === 'Read the draft write-up' && last.task.calls_to_make.map((c) => c.tool).join() === 'accept_writeup,request_writeup_change' && /say what to change in your own words/.test(last.task.what_you_need_to_know)),
              say('The draft write-up for promql-fix is ready for you:\n\n- **Measures:** repairing a broken PromQL query so it returns the intended series.\n- **Out of scope:** writing queries from scratch; dashboard design.\n- **Claim:** this task only.\n- **Reading a score:** more repaired queries; it says nothing about query authoring.\n\nIt is your turn: tell me what to change, here or in the app, or accept it.'),
              stop(),
            ],
            [
              scene(
                'The owner sends a change from the app and the turn goes back to the agent',
                [
                  meanwhile('The benchmark owner types "Alerting rules should be out of scope too." in the app and presses Send', (w) => {
                    w.call('request_writeup_change', { benchmark_id: 'promql-fix', text: 'Alerting rules should be out of scope too.', as: 'human' }, 'rae');
                  }),
                  expect('BUILD-TURN', 'pressing Send hands the turn back: the state is agent_working and what it is doing is the owner\'s instruction', (s) => { const n = turnState(s, 'promql-fix'); return n.state === 'agent_working' && /Alerting rules should be out of scope too/.test(n.doing); }),
                  user('I sent you a change from the app.'),
                  call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                  expect('BUILD-WRITEUP', 'the agent reads the pending change with who asked and when', (s, last) => full(s, last).writeup.pending.text === 'Alerting rules should be out of scope too.' && full(s, last).writeup.pending.by === 'rae' && full(s, last).writeup.pending.at === '10:42'),
                  call('submit_writeup', wu({ ...EVIDENCE.CONSTRUCT, exclusions: 'Writing queries from scratch; dashboard design; alerting rules' }, 'bbb2220')),
                  expect('BUILD-WRITEUP', 'the revised draft is revision 2 after 1 round of changes, the instruction is cleared, and it awaits the owner again', (s, last) => row(s, last, 'CONSTRUCT').evidence.revision === 2 && /alerting rules/.test(row(s, last, 'CONSTRUCT').evidence.exclusions) && full(s, last).writeup.rounds_of_changes === 1 && full(s, last).writeup.pending === null && row(s, last, 'CONSTRUCT').status === 'unmet'),
                  expect('BUILD-TURN', 'it is the owner\'s turn again, with the same action as before', (s, last) => full(s, last).now.state === 'your_turn' && /ask for a change, or accept it/.test(full(s, last).now.action)),
                  say('Done: alerting rules are now out of scope. The revised write-up is back with you to read; ask for another change or accept it.'),
                  stop(),
                ],
                [
                  scene(
                    'Accepted, scoring set up, built to pilot-ready, and the first pilot run reports as it goes',
                    [
                      user('Looks right. Run the pilot on Sonnet. Then build the rest and start the pilot.'),
                      call('accept_writeup', { benchmark_id: 'promql-fix' }),
                      expect('BUILD-WRITEUP', 'accepting meets the write-up criterion and the step is done', (s, last) => row(s, last, 'CONSTRUCT').status === 'met' && full(s, last).writeup.accepted === true && stepOf(full(s, last), 'writeup').status === 'done'),
                      call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                      expect('BUILD-BRIEF', 'step 1 is done, and the next task is step 2 and only step 2: what to know about scoring, what success is, and the calls to make', (_s, last) => last.steps[0] === '1. Write-up (done)' && last.steps[1] === '2. Scoring setup (now)' && last.task.step === 'Step 2 of 7: Scoring setup' && last.task.title === 'Confirm how the benchmark is scored' && /\*\*Pilot model\*\*/.test(last.task.what_you_need_to_know) && !/definition/.test(last.task.what_you_need_to_know) && last.task.calls_to_make.map((c) => c.tool).join() === 'get_benchmark,configure_benchmark_build,set_official_scorer'),
                      call('get_benchmark', { benchmark_id: 'promql-fix' }),
                      call('configure_benchmark_build', { benchmark_id: 'promql-fix', pilot_model: 'claude-sonnet-5' }),
                      expect('BUILD-SCORING', 'scoring setup is met: the scorer fits a test battery and declares its bounds, the control is stochastic and the pilot model is chosen', (s, last) => row(s, last, 'SCORING-SETUP').status === 'met' && row(s, last, 'SCORING-SETUP').observed.pilot_model === 'claude-sonnet-5' && stepOf(full(s, last), 'scoring').status === 'done'),
                      call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                      expect('BUILD-BRIEF', "the next task is one thing to do: Write a reference solution for every item", (_s, last) => /^Step 3 of 7: Tasks, task 1 of \d+$/.test(last.task.step) && last.task.title === "Write a reference solution for every item" && last.turn === 'agent' && (last.task.calls_to_make.length === 1 && last.task.calls_to_make[0].tool === 'record_build_evidence' && 'solutions_written' in last.task.calls_to_make[0].args.evidence)),
                      call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'REFERENCE-SOLUTIONS', evidence: {"solutions_written":6,"ref":"rae/promql-fix@a1b2c3d: solutions/ (sealed, one per item)"} }),
                      expect('BUILD-EVIDENCE', 'one task records one part: the count of solutions written is kept, the check is not met yet, and the receipt says what is still needed', (s, last) => last.ok === true && last.recorded.join() === 'solutions_written' && last.still_needed.join() === 'items_with_reference' && row(s, last, 'REFERENCE-SOLUTIONS').status === 'unmet' && /task 2 of/.test(last.now_at)),
                      call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                      expect('BUILD-BRIEF', "the next task is one thing to do: Run every reference solution through its grader", (_s, last) => /^Step 3 of 7: Tasks, task 2 of \d+$/.test(last.task.step) && last.task.title === "Run every reference solution through its grader" && last.turn === 'agent' && (/This is an experiment you run/.test(last.task.what_you_need_to_know) && /run\.sh --item/.test(last.task.what_you_need_to_know))),
                      call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'REFERENCE-SOLUTIONS', evidence: {"items_with_reference":6,"ref":"rae/promql-fix@a1b2c3d: logs/reference-check.txt (6 of 6 pass)"} }),
                      expect('BUILD-EVIDENCE', 'with the second part in, the reference-solution check is met and cites both artifacts', (s, last) => row(s, last, 'REFERENCE-SOLUTIONS').status === 'met' && row(s, last, 'REFERENCE-SOLUTIONS').evidence.ref.length === 2),
                      call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                      expect('BUILD-BRIEF', "the next task is one thing to do: Check the answers cannot be reached", (_s, last) => /^Step 3 of 7: Tasks, task 3 of \d+$/.test(last.task.step) && last.task.title === "Check the answers cannot be reached" && last.turn === 'agent' && (true)),
                      call('record_build_evidence', ev('ISOLATION')),
                      call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                      expect('BUILD-BRIEF', "the next task is one thing to do: Review every item", (_s, last) => /^Step 3 of 7: Tasks, task \d+ of \d+$/.test(last.task.step) && last.task.title === "Review every item" && last.turn === 'agent' && (last.task.calls_to_make.map((c) => c.tool).join() === 'read_review_queue,submit_review')),
                      call('read_review_queue', { benchmark_id: 'promql-fix', queue: 'item_review' }),
                      call('submit_review', { benchmark_id: 'promql-fix', queue: 'item_review', reviews: FAIR }),
                      expect('BUILD-REVIEW', 'the agent reviews all six items for fairness through the queue; the criterion reports six reviews by an agent, none by a person', (s, last) => last.ok === true && last.by_kind === 'agent' && crit(s, last).status === 'met' && crit(s, last).observed.by_kind.agent === 6 && crit(s, last).observed.by_kind.human === 0),
                      call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                      expect('BUILD-BRIEF', "the next task is one thing to do: Grader control 1 of 4: the reference solution passes", (_s, last) => /^Step 4 of 7: Grader, task 1 of 4$/.test(last.task.step) && last.task.title === "Grader control 1 of 4: the reference solution passes" && last.turn === 'agent' && (/run it against \*\*every item\*\*/i.test(last.task.what_you_need_to_know))),
                      call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'GRADER-CONTROLS', evidence: {"oracle_pass_rate":1,"ref":"rae/promql-fix@a1b2c3d: logs/grader-controls/oracle.txt (6 of 6 pass)"} }),
                      call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                      expect('BUILD-BRIEF', "the next task is one thing to do: Grader control 2 of 4: a do-nothing agent fails", (_s, last) => /^Step 4 of 7: Grader, task 2 of 4$/.test(last.task.step) && last.task.title === "Grader control 2 of 4: a do-nothing agent fails" && last.turn === 'agent' && (true)),
                      call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'GRADER-CONTROLS', evidence: {"noop_pass_rate":0,"ref":"rae/promql-fix@a1b2c3d: logs/grader-controls/noop.txt (0 of 6 pass)"} }),
                      call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                      expect('BUILD-BRIEF', "the next task is one thing to do: Grader control 3 of 4: a valid alternative passes", (_s, last) => /^Step 4 of 7: Grader, task 3 of 4$/.test(last.task.step) && last.task.title === "Grader control 3 of 4: a valid alternative passes" && last.turn === 'agent' && (true)),
                      call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'GRADER-CONTROLS', evidence: {"valid_alternative_pass_rate":1,"ref":"rae/promql-fix@a1b2c3d: alternatives/, logs/grader-controls/alternative.txt (6 of 6 pass)"} }),
                      call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                      expect('BUILD-BRIEF', "the next task is one thing to do: Grader control 4 of 4: a lazy patch fails", (_s, last) => /^Step 4 of 7: Grader, task 4 of 4$/.test(last.task.step) && last.task.title === "Grader control 4 of 4: a lazy patch fails" && last.turn === 'agent' && (true)),
                      call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'GRADER-CONTROLS', evidence: {"lazy_patch_pass_rate":0,"ref":"rae/promql-fix@a1b2c3d: lazy/, logs/grader-controls/lazy.txt (0 of 6 pass)"} }),
                      expect('BUILD-EVIDENCE', 'each built criterion is met by evidence that names its artifact and the version it was gathered on', (s, last) => ['REFERENCE-SOLUTIONS', 'ISOLATION', 'GRADER-CONTROLS'].every((id) => row(s, last, id).status === 'met' && has(row(s, last, id).evidence.ref) && row(s, last, id).evidence.benchmark_rev === 'v1')),
                      expect('BUILD-READINESS', 'with write-up, scoring, tasks and grader met the build is pilot_ready, on step 5 with the agent working', (s, last) => full(s, last).readiness === 'pilot_ready' && full(s, last).next.criterion_id === 'CONTROL-N' && full(s, last).now.state === 'agent_working' && full(s, last).now.step === 'pilot'),
                      call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                      expect('BUILD-BRIEF', "the next task is one thing to do: Run one baseline run and read it", (_s, last) => /^Step 5 of 7: Pilot runs, task 1 of \d+$/.test(last.task.step) && last.task.title === "Run one baseline run and read it" && last.turn === 'agent' && (/The ledger never starts a run\. You do/.test(last.task.what_you_need_to_know) && last.task.calls_to_make.map((c) => c.tool).join() === 'record_run,report_run_progress,append_run_outcomes,complete_run')),
                      call('record_run', { run_id: 'pilot-1', benchmark_id: 'promql-fix', arm: 'CONTROL', model: 'claude-sonnet-5', status: 'running', tags: { stage: 'pilot' }, code_ref: { repo: 'rae/promql-fix', commit: 'a1b2c3d' } }),
                      call('report_run_progress', { run_id: 'pilot-1', phase: 'agent working', items_done: 3, outcomes: pilotOutcomes(0).slice(0, 3) }),
                      call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                      expect('BUILD-RUN-STATUS', 'the pilot step shows pilot-1 running: its phase, 3 of 6 items done, 2 passed so far, last report 10:42, not stalled', (s, last) => { const r = row(s, last, 'CONTROL-N').observed.running[0]; return r.run_id === 'pilot-1' && r.phase === 'agent working' && r.items_done === 3 && r.items_total === 6 && r.passed_so_far === 2 && r.last_update === '10:42' && r.stalled === false; }),
                      expect('BUILD-RUN-STATUS', 'the outcomes so far count towards nothing: there are still 0 CONTROL runs and no headroom reading', (s, last) => row(s, last, 'CONTROL-N').observed.controls === 0 && row(s, last, 'HEADROOM').observed.controls === 0),
                      call('append_run_outcomes', { run_id: 'pilot-1', outcomes: pilotOutcomes(0) }),
                      call('complete_run', { run_id: 'pilot-1' }),
                      expect('BUILD-RUN-STATUS', 'once its outcomes are appended and the run completes it counts: 1 CONTROL run on v1', (s, last) => last.status === 'ok' && last.outcome_count === 6 && controlsOf(s, s.benchmarks['promql-fix']).length === 1),
                      call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                      expect('BUILD-BRIEF', "the next task is one thing to do: Run the remaining baseline runs", (_s, last) => /^Step 5 of 7: Pilot runs, task 2 of \d+$/.test(last.task.step) && last.task.title === "Run the remaining baseline runs" && last.turn === 'agent' && (/1 of 10/.test(last.task.so_far))),
                      say('promql-fix is **pilot-ready** and the pilot has started.\n\n- **Write-up:** accepted.\n- **Scoring:** jeffreys_net_bits, stochastic control, pilot on Sonnet.\n- **Tasks and grader:** all six items have a passing reference solution, I reviewed each for fairness, and the grader passed its four controls.\n- **Pilot:** 1 of 10 baseline runs is in. Each run reports as it goes, so you can watch them in the app.\n\nI will tell you when all 10 are in.'),
                      stop(),
                    ], [], { needs: NEEDS.pilot },
                  ),
                ],
              ),
            ],
          ),
          scene(
            'A grader that passes a do-nothing agent is refused',
            [
              user('Record the grader controls: reference 1.0, the do-nothing agent got 0.17, alternative 1.0, lazy patch 0.'),
              call('record_build_evidence', ev('GRADER-CONTROLS', { ...EVIDENCE['GRADER-CONTROLS'], noop_pass_rate: 0.17 })),
              expect('BUILD-EVIDENCE', 'the evidence is refused with evidence_fails_criterion naming the do-nothing score, and nothing is stored', (s, last) => last.ok === false && last.applied === false && last.code === 'evidence_fails_criterion' && /do-nothing agent scores 0.17/.test(last.reason) && !s.builds['promql-fix'].evidence['GRADER-CONTROLS']),
              say('I can\'t record that as passing. A do-nothing agent scores 0.17 on promql-fix, which means one item in six passes with no work done. The grader needs fixing before any score on this benchmark means anything.'),
              stop(),
            ],
          ),
          scene(
            'A write-up file that fails the lint is refused, with each problem and its line',
            [
              user('Just mark the write-up as done, it\'s about fixing PromQL.'),
              call('submit_writeup', { benchmark_id: 'promql-fix', path: 'BENCHMARK.md', commit: 'aaa1110', markdown: '# promql-fix\n\n## What it measures\n\nFixing PromQL\n\n## What it does not measure\n\nTBD\n\n## How far the claim goes\n\nGenerality: broad\n' }),
              expect('BUILD-WRITEUP-FILE', 'the file is refused by the lint, with every problem and its line: a thin definition, a placeholder, exclusions not a list, an unknown generality, and two missing sections', (_s, last) => last.ok === false && last.code === 'lint_failed' && last.details.problems.map((p) => p.rule).sort().join() === 'definition-too-thin,exclusions-not-a-list,generality-unknown,missing-section,missing-section,placeholder' && last.details.problems.every((p) => p.line > 0 && has(p.message))),
              expect('BUILD-WRITEUP-FILE', 'nothing is stored from a refused file', (s) => !s.builds['promql-fix'].evidence.CONSTRUCT),
              say('I cannot just mark it done: the write-up is a file the ledger checks, and a one-line version fails. It needs a fuller statement of what is measured, a list of what is out of scope, how far the claim goes, how to read a score, and the sources. I will write BENCHMARK.md properly from the repo and file it.'),
              stop(),
            ],
          ),
          scene(
            'A criterion the ledger measures cannot be attested',
            [
              user('Mark headroom as fine, I know the baseline lands around half.'),
              call('record_build_evidence', ev('HEADROOM', { control_mean: 0.5, ref: 'trust me' })),
              expect('BUILD-OBSERVED', 'the attestation is refused with observed_criterion, saying there are no CONTROL runs on v1', (_s, last) => last.ok === false && last.code === 'observed_criterion' && /no CONTROL runs on v1/.test(last.reason)),
              say('Headroom is read from the baseline runs in the ledger, and there are none on v1 yet. It turns green by itself once the pilot runs land in the band.'),
              stop(),
            ],
          ),
          scene(
            'A scorer that does not fit the measurement type is refused',
            [
              user('Start a second one, promql-write, the same kind of pass/fail battery, scored with lit_discovery_eval.'),
              call('create_benchmark', { benchmark_id: 'promql-write', measurement_class: 'binary_battery', official_scorer: 'lit_discovery_eval', code_ref: { repo: 'rae/promql-fix', commit: 'a1b2c3d', path: 'write/' } }),
              expect('BUILD-SCORING', 'the ledger refuses it with class_scorer_mismatch, names the scorer that fits a test battery, and creates nothing', (s, last) => last.ok === false && last.code === 'class_scorer_mismatch' && last.details.allowed.join() === 'jeffreys_net_bits' && !s.benchmarks['promql-write']),
              say('That scorer is for judge-scored and continuous benchmarks. A pass/fail test battery is scored with jeffreys_net_bits, so promql-write was not created. Say the word and I will create it with that scorer.'),
              stop(),
            ],
          ),
          scene(
            'The owner designs their own scorer with the agent and it is selected automatically',
            [
              user('I want my own scorer for this one: credit for a repaired query, a penalty when the fix changes the labels.'),
              loadSkill('build-scorer'),
              call('register_scorer', { benchmark_id: 'promql-fix', scorer_id: 'promql_repair_bits', direction: 'higher', unit: 'bits', code_ref: { repo: 'rae/promql-fix', commit: 'aaa1110', path: 'scorers/promql_repair_bits.mjs' }, description: 'Credit for a repaired query, a penalty when the fix changes the labels' }),
              expect('BUILD-SCORING', 'a plugin that says its floor is fixed but declares no ceiling is refused, and is not registered', (s, last) => last.ok === false && last.code === 'REFUSED' && /needs a finite floor and ceiling/.test(last.reason) && !s.benchmarks['promql-fix'].scorers.some((x) => x.scorer_id === 'promql_repair_bits')),
              meanwhile('The agent declares the bounds in the plugin (they depend on the data) and pushes bbb2220', () => {}),
              call('register_scorer', { benchmark_id: 'promql-fix', scorer_id: 'promql_repair_bits', direction: 'higher', unit: 'bits', code_ref: { repo: 'rae/promql-fix', commit: 'bbb2220', path: 'scorers/promql_repair_bits.mjs' }, description: 'Credit for a repaired query, a penalty when the fix changes the labels' }),
              expect('BUILD-SCORING', 'with its bounds declared it is registered on promql-fix, bounds read from the plugin', (s) => { const x = s.benchmarks['promql-fix'].scorers.find((y) => y.scorer_id === 'promql_repair_bits'); return x && x.floor_kind === 'data_dependent' && x.code_ref.commit === 'bbb2220'; }),
              call('set_official_scorer', { benchmark_id: 'promql-fix', scorer_id: 'promql_repair_bits', reason: 'The owner\'s own scorer for this benchmark', model: 'claude-sonnet-5' }),
              expect('BUILD-SCORING', 'the agent promotes it straight away, so it is the selected scorer without the owner picking it', (s, last) => last.previous_official_scorer === 'jeffreys_net_bits' && s.benchmarks['promql-fix'].official_scorer === 'promql_repair_bits'),
              call('list_scorers'),
              expect('BENCHMARK-CONFIG', 'list_scorers also says which scorers each measurement type allows, so nobody has to rely on a list frozen into a tool description', (_s, last) => last.measurement_classes.binary_battery.join() === 'jeffreys_net_bits' && last.measurement_classes.judge_rubric.join() === 'lit_discovery_eval'),
                      expect('BENCHMARK-CONFIG', 'list_scorers shows the new scorer with its bounds and that promql-fix uses it as official', (_s, last) => { const x = last.scorers.find((y) => y.scorer_id === 'promql_repair_bits'); return x && x.floor_kind === 'data_dependent' && x.benchmarks.some((y) => y.benchmark_id === 'promql-fix' && y.official); }),
              call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
              expect('BUILD-SCORING', 'the scoring step shows the new scorer and no complaint about it; only the pilot model is still missing', (s, last) => row(s, last, 'SCORING-SETUP').observed.official_scorer === 'promql_repair_bits' && row(s, last, 'SCORING-SETUP').why === 'the pilot model is not chosen'),
              say('Your scorer is registered as promql_repair_bits and is already selected on promql-fix; the app shows it in the scoring step. Its floor and ceiling depend on the data, which the plugin now declares. One choice is still yours in that step: the model the pilot runs on.'),
              stop(),
            ],
          ),
        ], { needs: NEEDS.repo },
      ),
    ],
    '9. Building a benchmark: from pilot to version 1': [
      scene(
        'After the pilot: the ledger has measured the baseline and the review is the owner\'s turn',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          user('The 10 baseline runs on promql-fix are in. Where does the build stand?'),
          call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
          expect('BUILD-OBSERVED', 'CONTROL count, headroom and item spread are met from the 10 pilot runs (mean 0.5 in band, 4 of 6 items can move) with no evidence recorded', (s, last) => row(s, last, 'CONTROL-N').status === 'met' && row(s, last, 'HEADROOM').observed.control_mean === 0.5 && row(s, last, 'ITEM-SPREAD').status === 'met' && row(s, last, 'ITEM-SPREAD').observed.movable_items === 4 && !s.builds['promql-fix'].evidence.HEADROOM),
          expect('BUILD-ITEM-TRIAGE', 'hid_04, which 0 of 10 CONTROL runs passed, is listed as untriaged and blocks', (s, last) => row(s, last, 'DEAD-ITEMS').status === 'unmet' && row(s, last, 'DEAD-ITEMS').observed.untriaged.join() === 'hid_04'),
          expect('BUILD-TURN', 'the build is on step 6, review, and it is the owner\'s turn; this one can be handed to an agent', (s, last) => full(s, last).now.state === 'your_turn' && full(s, last).now.step === 'review' && full(s, last).now.step_no === 6 && full(s, last).now.can_hand_to_agent === true && stepOf(full(s, last), 'pilot').status === 'done'),
          expect('BUILD-READINESS', 'the build is pilot_ready with four criteria blocking, checking the grader first', (s, last) => full(s, last).readiness === 'pilot_ready' && full(s, last).blocking.join() === 'PILOT-AUDIT,DEAD-ITEMS,ENGINE,DELTA-MIN' && full(s, last).next.criterion_id === 'PILOT-AUDIT'),
          say('promql-fix is **pilot-ready**, with four things left before version 1.\n\n- **Measured and fine:** 10 baseline runs, mean pass rate 0.5, inside the 0.2 to 0.75 band. 4 of 6 items can move.\n- **Review, your turn:** check the grader on one full baseline run, and decide on hid_04, which passed in 0 of 10 runs.\n- **Your settings:** the inference engine and delta_min.\n\nYou can do the reviews in the app, or I can do them.'),
          stop(),
        ],
        [
          scene(
            'Finish version 1: the agent does both reviews and the owner\'s settings go in',
            [
              user('Do the reviews. Use hodges_lehmann and set delta_min to 0.9 bits. When version 1 is complete, record the first scored baseline run.'),
              call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
              expect('BUILD-BRIEF', "the task in hand is one thing to do: Check the grader against one whole run", (_s, last) => /^Step 6 of 7: Review, task 1 of 2$/.test(last.task.step) && last.task.title === "Check the grader against one whole run" && last.turn === 'owner' && (true)),
              call('read_review_queue', { benchmark_id: 'promql-fix', queue: 'pilot_audit' }),
              expect('BUILD-REVIEW', 'the grader check holds the six outcomes of one full baseline run, passes and failures alike', (_s, last) => last.queues[0].entries.length === 6 && last.queues[0].entries.every((e) => e.run_id === 'pilot-1') && last.queues[0].entries.filter((e) => e.outcome === 'passed').length === 3),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'pilot_audit', reviews: ITEMS.map((id) => ({ entry_id: 'pilot-1/' + id, verdict: 'outcome_right' })) }),
              expect('BUILD-REVIEW', 'with all six outcomes judged right the grader check is met: 6 right, no grader errors', (s, last) => crit(s, last).status === 'met' && crit(s, last).observed.grader_right === 6 && crit(s, last).observed.grader_errors.length === 0),
              call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
              expect('BUILD-BRIEF', "the task in hand is one thing to do: Decide on the items no baseline run passed", (_s, last) => /^Step 6 of 7: Review, task 2 of 2$/.test(last.task.step) && last.task.title === "Decide on the items no baseline run passed" && last.turn === 'owner' && (/Run its reference solution through the grader again/.test(last.task.what_you_need_to_know))),
              call('read_review_queue', { benchmark_id: 'promql-fix', queue: 'dead_items' }),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'dead_items', reviews: [{ entry_id: 'hid_04', verdict: 'hard_but_valid', note: 'Reference solution passes; needs a subquery rewrite no baseline run attempted' }] }),
              expect('BUILD-ITEM-TRIAGE', 'triaged as hard_but_valid with a note, hid_04 stops blocking and stays listed as never passed', (s, last) => crit(s, last).status === 'met' && crit(s, last).observed.never_passed.join() === 'hid_04'),
              expect('BUILD-TURN', 'with review done the build moves to step 7 and it is the owner\'s turn for the two settings', (s, last) => full(s, last).now.state === 'your_turn' && full(s, last).now.step === 'sensitivity' && full(s, last).now.can_hand_to_agent === false),
              call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
              expect('BUILD-BRIEF', "the task in hand is one thing to do: Choose how results are compared", (_s, last) => /^Step 7 of 7: Sensitivity, task 2 of 3$/.test(last.task.step) && last.task.title === "Choose how results are compared" && last.turn === 'owner' && (true)),
              call('get_controls_summary', { benchmark_id: 'promql-fix' }),
              call('set_inference_engine', { benchmark_id: 'promql-fix', inference_engine: 'hodges_lehmann' }),
              call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
              expect('BUILD-BRIEF', "the task in hand is one thing to do: Set the smallest effect worth reporting", (_s, last) => /^Step 7 of 7: Sensitivity, task 3 of 3$/.test(last.task.step) && last.task.title === "Set the smallest effect worth reporting" && last.turn === 'owner' && (true)),
              call('set_delta_min', { benchmark_id: 'promql-fix', delta_min: 0.9, mode: 'absolute', note: 'Pre-registered after the pilot, before any scored wave' }),
              call('get_benchmark', { benchmark_id: 'promql-fix' }),
              expect('BENCHMARK-CONFIG', 'the benchmark itself now carries the engine and delta_min, set with the ledger\'s existing tools', (_s, last) => last.inference_engine === 'hodges_lehmann' && last.delta_min === 0.9 && last.delta_min_mode === 'absolute'),
              call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
              expect('BUILD-READINESS', 'nothing is unmet or stale, so the build is scored_ready, every step is done and the state is done', (s, last) => full(s, last).readiness === 'scored_ready' && full(s, last).blocking.length === 0 && full(s, last).next === null && full(s, last).steps.every((x) => x.status === 'done') && full(s, last).now.state === 'done'),
              expect('BUILD-OBSERVED', 'engine and delta_min read as met from the benchmark fields, not from evidence', (s, last) => row(s, last, 'ENGINE').observed.inference_engine === 'hodges_lehmann' && row(s, last, 'DELTA-MIN').observed.delta_min === 0.9 && !s.builds['promql-fix'].evidence['DELTA-MIN']),
              call('record_run', { run_id: 'w1-control-1', benchmark_id: 'promql-fix', arm: 'CONTROL', model: 'claude-sonnet-5', tags: { stage: 'scored' }, code_ref: { repo: 'rae/promql-fix', commit: 'a1b2c3d' }, outcomes: pilotOutcomes(0) }),
              expect('BUILD-FILTER', 'a scored run on the scored_ready benchmark carries below_standard: false', (_s, last) => last.ok === true && last.below_standard === false && last.build_readiness === 'scored_ready'),
              say('promql-fix **version 1 is complete** and ready for scored waves: all 15 applicable criteria are met, none waived.\n\n- **Grader check:** I read all six outcomes of pilot-1; each pass and each failure was the right call.\n- **hid_04:** hard but valid. The reference solution passes; it needs a subquery rewrite no baseline run tried.\n- **Settings:** hodges_lehmann, delta_min 0.9 bits.\n\nBoth reviews are recorded as mine, an agent\'s. The first scored baseline run is in and counts in full.'),
              stop(),
            ],
            [
              scene(
                'A new benchmark version makes evidence stale and stops counting old reviews',
                [
                  user('I tightened two task prompts. Publish that as v2.'),
                  call('create_benchmark_version', { benchmark_id: 'promql-fix', version: 'v2', reason: 'Tightened two task prompts' }),
                  call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                  expect('BUILD-REV-SCOPED', 'evidence gathered on v1 reads as stale on v2, while the accepted write-up and the scoring setup carry over', (s, last) => ['REFERENCE-SOLUTIONS', 'ISOLATION', 'GRADER-CONTROLS'].every((id) => row(s, last, id).status === 'stale') && row(s, last, 'CONSTRUCT').status === 'met' && row(s, last, 'SCORING-SETUP').status === 'met'),
                  expect('BUILD-REV-SCOPED', 'reviews given on v1 no longer count: item review is back to 0 of 6', (s, last) => row(s, last, 'ITEM-REVIEW').status === 'unmet' && row(s, last, 'ITEM-REVIEW').observed.reviewed === 0),
                  expect('BUILD-REV-SCOPED', 'observed criteria read only v2 runs: there are none, so CONTROL count and headroom are unmet again', (s, last) => row(s, last, 'CONTROL-N').status === 'unmet' && row(s, last, 'CONTROL-N').observed.controls === 0 && row(s, last, 'HEADROOM').status === 'unmet'),
                  expect('BUILD-READINESS', 'readiness falls back to draft and the build is back on step 3 with the agent working', (s, last) => full(s, last).readiness === 'draft' && full(s, last).now.state === 'agent_working' && full(s, last).now.step === 'tasks' && stepOf(full(s, last), 'writeup').status === 'done' && stepOf(full(s, last), 'scoring').status === 'done'),
                  say('v2 is published, and the build is back to **draft** at step 3. The write-up and scoring setup carry over. Everything gathered on v1 has to be redone on v2: reference solutions, isolation, the item review, grader controls, the baseline runs and the reviews that follow them. I am starting on the tasks now.'),
                  stop(),
                ],
              ),
            ],
          ),
          scene(
            'The owner hands the grader check to an agent from the app',
            [
              meanwhile('The benchmark owner presses "Hand to an agent" on the grader check in the app', (w) => {
                w.call('hand_review_to_agent', { benchmark_id: 'promql-fix', queue: 'pilot_audit', as: 'human' }, 'rae');
              }),
              expect('BUILD-TURN', 'the review is now the agent\'s turn: the state is agent_working on step 6', (s) => { const n = turnState(s, 'promql-fix'); return n.state === 'agent_working' && n.step === 'review'; }),
              user('I handed you the grader check in the app.'),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'pilot_audit', reviews: ITEMS.map((id) => ({ entry_id: 'pilot-1/' + id, verdict: 'outcome_right' })) }),
              expect('BUILD-TURN', 'when the agent finishes the handed check, the next review was not handed on, so it is the owner\'s turn again', (s, last) => crit(s, last).status === 'met' && full(s, last).now.state === 'your_turn' && full(s, last).now.criterion_id === 'DEAD-ITEMS' && full(s, last).now.can_hand_to_agent === true),
              say('The grader check is done: I read all six outcomes of pilot-1 and the grader called each one right. The next review is yours: hid_04 passed in 0 of 10 runs and needs a decision, hard or broken. You can hand that to me as well.'),
              stop(),
            ],
          ),
          scene(
            'A grader check that finds a grader error is recorded and blocks',
            [
              user('Check the grader on pilot-1.'),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'pilot_audit', reviews: [{ entry_id: 'pilot-1/hid_02', verdict: 'grader_error', note: 'The agent returned the right three series; the grader compares label order and rejected them' }] }),
              expect('BUILD-REVIEW', 'the verdict is recorded with its note, and the check is unmet naming the outcome that was a grader error', (s, last) => last.ok === true && crit(s, last).status === 'unmet' && /1 outcome was a grader error \(pilot-1\/hid_02\)/.test(crit(s, last).why) && s.builds['promql-fix'].reviews.pilot_audit['pilot-1/hid_02'].by_kind === 'agent'),
              say('I stopped at the fourth outcome. On hid_02 the agent returned the right three series, but the grader compares label order and rejected them. That is a grader error, so the check can\'t pass on this version: the grader needs fixing and a new version published.'),
              stop(),
            ], [], { needs: NEEDS.graderError },
          ),
          scene(
            'A verdict that blocks needs a note',
            [
              user('Mark hid_04 as broken.'),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'dead_items', reviews: [{ entry_id: 'hid_04', verdict: 'broken' }] }),
              expect('BUILD-ITEM-TRIAGE', 'the verdict is refused with note_required and nothing is stored', (s, last) => last.ok === false && last.code === 'note_required' && !(s.builds['promql-fix'].reviews.dead_items || {}).hid_04),
              say('I need a reason to record hid_04 as broken, since that blocks the benchmark until a version without it is published. What is wrong with it?'),
              stop(),
            ],
          ),
          scene(
            'The owner decides the never-passed item in the app',
            [
              meanwhile('The benchmark owner opens the review in the app and marks hid_04 as hard but valid', (w) => {
                w.call('submit_review', { benchmark_id: 'promql-fix', queue: 'dead_items', as: 'human', reviews: [{ entry_id: 'hid_04', verdict: 'hard_but_valid', note: 'Checked the reference solution by hand' }] }, 'rae');
              }),
              user('I looked at hid_04 in the app. What is left?'),
              call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
              expect('BUILD-REVIEW', 'the never-passed item is met by a review recorded as given by a person', (s, last) => row(s, last, 'DEAD-ITEMS').status === 'met' && row(s, last, 'DEAD-ITEMS').observed.by_kind.human === 1 && row(s, last, 'DEAD-ITEMS').observed.by_kind.agent === 0),
              say('Your decision on hid_04 is in: hard but valid, recorded as yours. Three things are left: the grader check on one baseline run, the inference engine and delta_min.'),
              stop(),
            ],
          ),
          scene(
            'A scored run on a below-standard benchmark is accepted and labelled',
            [
              user('Never mind the rest for now, record the first scored baseline run. Its results are in rae/promql-fix/runs/w1-control-1.json.'),
              call('record_run', { run_id: 'w1-control-1', benchmark_id: 'promql-fix', arm: 'CONTROL', model: 'claude-sonnet-5', tags: { stage: 'scored' }, code_ref: { repo: 'rae/promql-fix', commit: 'a1b2c3d' }, outcomes: pilotOutcomes(0) }),
              expect('BUILD-FILTER', 'the run is accepted and labelled below_standard, with the readiness it was recorded at', (s, last) => last.ok === true && last.below_standard === true && last.build_readiness === 'pilot_ready' && s.runs.some((r) => r.run_id === 'w1-control-1' && r.below_standard === true)),
              say('Recorded. The run is labelled **below standard**, because promql-fix is still pilot-ready with four criteria open. It will rank, and anyone filtering to benchmarks that meet the standard won\'t see it.'),
              stop(),
            ], [], { needs: NEEDS.scoredRun },
          ),
          scene(
            'The owner waives a criterion with a reason',
            [
              user('Waive the never-passed item check. hid_04 is a deliberate stretch item.'),
              call('waive_build_criterion', { benchmark_id: 'promql-fix', criterion_id: 'DEAD-ITEMS', reason: 'hid_04 is a deliberate stretch item.' }),
              expect('BUILD-WAIVER', 'DEAD-ITEMS reads as waived by rae with the reason, is listed under waived, and no longer blocks', (s, last) => row(s, last, 'DEAD-ITEMS').status === 'waived' && row(s, last, 'DEAD-ITEMS').waived_by === 'rae' && full(s, last).waived.join() === 'DEAD-ITEMS' && !full(s, last).blocking.includes('DEAD-ITEMS')),
              say('The never-passed item check is waived on promql-fix, with your reason on record. It shows as waived, not as met, wherever readiness is shown.'),
              stop(),
            ],
          ),
        ], { needs: { ...NEEDS.repo, ...NEEDS.pilot } },
      ),
      scene(
        'Someone who does not own the benchmark cannot waive',
        [
          start('ana', { agent: 'ana' }),
          signIn('ana'),
          user('Waive the grader check on promql-fix so we can get going.'),
          call('waive_build_criterion', { benchmark_id: 'promql-fix', criterion_id: 'PILOT-AUDIT', reason: 'In a hurry' }),
          expect('BUILD-WAIVER', 'ana is refused with not_owner and no waiver is stored', (s, last) => last.ok === false && last.code === 'not_owner' && last.details.owner === 'rae' && !s.builds['promql-fix'].waivers['PILOT-AUDIT']),
          say('I can\'t waive that. promql-fix belongs to rae, and only the owner waives a criterion.'),
          stop(),
        ], [], { needs: 'none' },
      ),
      scene(
        'Checking the judge: 30 blind labels, with the judge\'s verdicts hidden until the end',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          user('The judge check on lit-review is what is left of its review. Where is it?'),
          call('read_review_queue', { benchmark_id: 'lit-review', queue: 'judge_labels' }),
          expect('BUILD-BRIEF', 'the queue says how the judge check is done: label 30 outputs, and only a person labels', (_s, last) => last.queues[0].how_to_review.title === 'Label 30 outputs to check the judge' && /Only a person labels/.test(last.queues[0].how_to_review.what_you_need_to_know) && last.queues[0].handed_to_agent === false),
          expect('BUILD-STANDARD', 'for a judge-scored benchmark the judge check applies and is unmet at 0 of 30', (s) => rowsOf(s, 'lit-review').find((r) => r.criterion_id === 'JUDGE-LABELS').status === 'unmet' && /0 of 30/.test(rowsOf(s, 'lit-review').find((r) => r.criterion_id === 'JUDGE-LABELS').why)),
          expect('BUILD-JUDGE-CHECK', 'the queue offers 34 sampled outputs, each with its task and rubric, takes pass, fail or cant_tell, and shows no judge verdict', (_s, last) => last.queues[0].entries.length === 34 && last.queues[0].verdicts.join() === 'pass,fail,cant_tell' && last.queues[0].entries.every((e) => !('judge_verdict' in e) && has(e.task) && has(e.rubric))),
          say('The judge check is the last thing in the review, and it is waiting on you: 0 of 30 outputs are labelled.\n\nIt has to be you. The check compares the judge with a person, so I cannot label for you. Open the review page of the lit-review build and label 30 of the 34 sampled outputs as pass or fail by the rubric; skip any you cannot call. The judge\'s own verdicts stay hidden until you have done 30.\n\nTell me when you are through and I will go over the disagreements with you.'),
          meanwhile('The benchmark owner labels outputs in the app: 31 of them, one a cannot-tell', (w) => {
            w.call('submit_review', { benchmark_id: 'lit-review', queue: 'judge_labels', as: 'human', reviews: labels(1, 31) }, 'rae');
          }),
          user('I have labelled them in the app. How did the judge do?'),
          call('read_review_queue', { benchmark_id: 'lit-review', queue: 'judge_labels' }),
          expect('BUILD-JUDGE-CHECK', 'at 30 counted labels the check is met and the result appears: 27 agree, kappa above 0.7, three disagreements named', (s) => { const r = rowsOf(s, 'lit-review').find((r) => r.criterion_id === 'JUDGE-LABELS'); return r.status === 'met' && r.observed.labelled === 30 && r.observed.skipped === 1 && r.observed.agree === 27 && r.observed.kappa > 0.7 && r.observed.disagreements.join() === 'out-03,out-11,out-25'; }),
          expect('BUILD-REVIEW', 'all 31 verdicts, the cannot-tell included, are recorded as given by a person, none by an agent', (s) => rowsOf(s, 'lit-review').find((r) => r.criterion_id === 'JUDGE-LABELS').observed.by_kind.human === 31 && rowsOf(s, 'lit-review').find((r) => r.criterion_id === 'JUDGE-LABELS').observed.by_kind.agent === 0),
          expect('BUILD-JUDGE-CHECK', 'now the judge\'s verdict shows beside each labelled output', (_s, last) => last.queues[0].entries.filter((e) => e.reviewed).every((e) => 'judge_verdict' in e) && last.queues[0].entries.find((e) => e.entry_id === 'out-03').judge_verdict === 'pass'),
          say('You labelled 30 outputs and skipped one. The judge agrees with you on 27 of 30, so the judge check is met.\n\nThe three disagreements:\n\n- **out-03 and out-11:** the judge passed them; you failed both. Each names only one of the two sources.\n- **out-25:** the judge failed it; you passed it. It names both sources and claims nothing extra.\n\nThe rubric settles all three, so the fault is the judge\'s, mostly on the lenient side. I would tighten the judge\'s prompt to count the named sources, then publish a version and check again.'),
          stop(),
        ], [], { needs: 'none' },
      ),
    ],
    '10. Building a benchmark: when the agent is not there': [
      scene(
        'The agent went quiet mid-step: the build says so, and a pasted line resumes it',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          expect('BUILD-PRESENCE', 'at 11:33, 14 minutes after the agent\'s last call, the build reads no_agent: gone quiet, last seen 11:19, with what it was doing and a line to paste', (s) => { const n = turnState(s, 'promql-fix'); return n.state === 'no_agent' && n.reason === 'quiet' && n.last_seen === '11:19' && /Writing reference solutions/.test(n.was_doing) && n.step === 'tasks' && /carry on from step 3/.test(n.paste); }),
          user('Resume the Theorycraft benchmark build for promql-fix: read the build and carry on from step 3.'),
          call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
          expect('BUILD-PRESENCE', 'the first call makes it agent_working again, since 11:33, with the earlier work still recorded', (s, last) => full(s, last).now.state === 'agent_working' && full(s, last).now.since === '11:33' && full(s, last).now.step === 'tasks' && row(s, last, 'CONSTRUCT').status === 'met'),
          call('record_build_evidence', ev('REFERENCE-SOLUTIONS')),
          expect('BUILD-EVIDENCE', 'the resumed agent records the reference solutions and the criterion is met', (s, last) => row(s, last, 'REFERENCE-SOLUTIONS').status === 'met'),
          say('I have picked the build for promql-fix back up at step 3. Nothing was lost: the accepted write-up and the scoring setup were already recorded. All six reference solutions now pass; the sandbox check and the fairness review are next.'),
          stop(),
        ], [], { needs: { ...NEEDS.repo, ...NEEDS.pilot } },
      ),
      scene(
        'The agent was signed out: the build says so until it reconnects',
        [
          start('rae', { agent: 'rae' }),
          expect('BUILD-PRESENCE', 'the build reads no_agent: signed out since 11:30 with 3 calls refused, and a line to paste once it is signed in again', (s) => { const n = turnState(s, 'lit-review'); return n.state === 'no_agent' && n.reason === 'signed_out' && n.since === '11:30' && n.refused_calls === 3 && /benchmark build for lit-review/.test(n.paste); }),
          user('I signed you back in. Resume the Theorycraft benchmark build for lit-review: read the build and carry on from step 1.'),
          signIn('rae'),
          call('read_benchmark_build', { benchmark_id: 'lit-review' }),
          expect('BUILD-PRESENCE', 'with a working sign-in the next call clears it: agent_working on step 1', (s, last) => full(s, last).now.state === 'agent_working' && full(s, last).now.step === 'writeup'),
          say('I am signed in again and back on the lit-review build at step 1, the write-up. The three calls that were refused changed nothing, so I am redoing them now.'),
          stop(),
        ], [], { needs: { ...NEEDS.repo, ...NEEDS.pilot } },
      ),
    ],
    '11. Planning and tracking an experiment': [
      scene(
        'Plan an experiment from the standard playbook: the steps by title, and the task for step 1',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          user('Plan the next experiment on Q-SPEC: TH-093 against the baseline on frontier-spec-ab, three runs each, as wave w2.'),
          call('create_experiment_plan', TRACK),
          expect('EXPERIMENT-TRACKER', 'the answer says the plan has 11 steps done one at a time, and lists them by title only', (_s, last) => Object.keys(last).join() === 'ok,applied,ahead,question_id,steps,turn,task' && /11 steps, done one at a time/.test(last.ahead) && last.steps.join(' | ') === '1. Frame the question (now) | 2. Calibrate the baseline | 3. Literature search | 4. Register the theories | 5. Pre-register the wave | 6. Prepare the harness | 7. Smoke runs | 8. Launch gate | 9. Scored wave | 10. Analysis | 11. Write-up'),
          expect('EXPERIMENT-BRIEF', 'the task is step 1 and only step 1: what you need to know, what success looks like, and the calls to make', (_s, last) => Object.keys(last.task).join() === 'step,title,what_you_need_to_know,success,calls_to_make,calls_note' && last.task.step === 'Step 1 of 11: Frame the question' && last.turn === 'agent' && /\*\*Goal\.\*\*/.test(last.task.what_you_need_to_know) && /\*\*It is wrong if\*\*/.test(last.task.what_you_need_to_know) && !/smoke|calibrat/i.test(last.task.what_you_need_to_know)),
          expect('EXPERIMENT-BRIEF', 'the calls are shown whole, with this plan\'s real ids: read the question, link the benchmark if needed, then mark the step done with a note', (_s, last) => last.task.calls_to_make.map((c) => c.tool).join() === 'get_question,set_question_links,complete_experiment_step' && last.task.calls_to_make[2].args.node_id === 'Q-SPEC-FRAME' && /gemini-4-hydrogen-medium/.test(last.task.calls_to_make[2].args.outcome_note)),
          expect('EXPERIMENT-TRACKER', 'behind the brief the ledger holds the full plan: 11 typed steps in order, with run targets on calibration (3), smoke (1 per arm) and the scored wave (3 per arm)', (s) => { const v = planView(s, s.plans['Q-SPEC']); return v.nodes.length === 11 && v.nodes.map((n) => n.node_id).slice(0, 3).join() === 'Q-SPEC-FRAME,Q-SPEC-CALIB,W2-LIT' && planNode(v, 'Q-SPEC-CALIB').run_targets.map((t) => t.arm + ':' + t.target_n).join() === 'CONTROL:3' && planNode(v, 'W2-SMOKE').run_targets.map((t) => t.arm + ':' + t.target_n).join() === 'CONTROL:1,TH-093:1' && planNode(v, 'W2-BATCH').run_targets.map((t) => t.arm + ':' + t.target_n).join() === 'CONTROL:3,TH-093:3'; }),
          say('The plan for Q-SPEC is in the ledger: 11 steps, from framing the question through calibration, the wave and the write-up. I am on step 1, framing: confirming the baseline model and that frontier-spec-ab is linked.'),
          stop(),
        ],
        [
          scene(
            'Finish a step: a short receipt comes back, and asking again gives the next task',
            [
              user('Go ahead with the framing.'),
              call('get_question', { question_id: 'Q-SPEC' }),
              call('complete_experiment_step', { question_id: 'Q-SPEC', node_id: 'Q-SPEC-FRAME', outcome: 'passed', outcome_note: 'Baseline model is gemini-4-hydrogen-medium; frontier-spec-ab is linked to Q-SPEC.' }),
              expect('EXPERIMENT-BRIEF', 'marking the step done answers with a receipt, not a task: where the plan is now and the call that fetches the next task', (s, last) => Object.keys(last).join() === 'ok,applied,completed,question_id,now_at,turn,next' && last.now_at === 'Step 2 of 11: Calibrate the baseline' && /^Call next_experiment_steps \{ question_id: "Q-SPEC" \}/.test(last.next) && s.plans['Q-SPEC'].nodes[0].completed_by === 'rae'),
              call('next_experiment_steps', { question_id: 'Q-SPEC' }),
              expect('EXPERIMENT-BRIEF', 'the next task is the first part of calibration and only that: run one baseline run and read it, with how a run is started, how the baseline must be run, and the one run call filled in', (_s, last) => last.steps[0] === '1. Frame the question (done)' && last.steps[1] === '2. Calibrate the baseline (now)' && last.task.step === 'Step 2 of 11: Calibrate the baseline, task 1 of 3' && last.task.title === 'Run one baseline run and read it' && /out of the box/.test(last.task.what_you_need_to_know) && /The ledger never starts a run\. You do/.test(last.task.what_you_need_to_know) && last.task.calls_to_make.length === 1 && last.task.so_far.join() === 'CONTROL: 0 of 3 ok runs' && last.task.calls_to_make[0].tool === 'record_run' && last.task.calls_to_make[0].args.tags.question === 'Q-SPEC' && last.task.calls_to_make[0].args.arm === 'CONTROL'),
              say('Framing is done: the baseline is gemini-4-hydrogen-medium and frontier-spec-ab is linked. Next is calibration: 3 baseline runs with the agent out of the box, then a check that the baseline sits in the working range.'),
              stop(),
            ],
            [
              scene(
                'A step cannot be closed before its runs are in',
                [
                  user('Mark calibration done too.'),
                  call('complete_experiment_step', { question_id: 'Q-SPEC', node_id: 'Q-SPEC-CALIB', outcome: 'passed', outcome_note: 'Calibrated.' }),
                  expect('EXPERIMENT-TRACKER', 'the ledger refuses and says what is short: 0 of 3 baseline runs', (s, last) => last.ok === false && last.code === 'guardrail_failed' && last.unmet.some((u) => /frontier-spec-ab CONTROL \(gemini-4-hydrogen-medium\): 0\/3 ok runs \(3 remaining\)/.test(u)) && s.plans['Q-SPEC'].nodes[1].status === 'pending'),
                  say('I cannot mark calibration done yet: the ledger has 0 of the 3 baseline runs it needs. I will run them first.'),
                  stop(),
                ],
              ),
              scene(
                'The tracker counts runs as they land, and the step closes once they are all in',
                [
                  meanwhile('The runner records the three baseline runs on Q-SPEC', (w) => {
                    w.call('record_run', { run_id: 'calib-1', benchmark_id: 'frontier-spec-ab', arm: 'CONTROL', model: 'gemini-4-hydrogen-medium', status: 'ok', tags: { question: 'Q-SPEC', stage: 'scored' }, code_ref: TRACK_CODE, outcomes: [{ item_id: 'vis_01_parse', split: 'visible', status: 'passed' }] }, 'rae');
                    w.call('record_run', { run_id: 'calib-2', benchmark_id: 'frontier-spec-ab', arm: 'CONTROL', model: 'gemini-4-hydrogen-medium', status: 'ok', tags: { question: 'Q-SPEC', stage: 'scored' }, code_ref: TRACK_CODE, outcomes: [{ item_id: 'vis_01_parse', split: 'visible', status: 'passed' }] }, 'rae');
                    w.call('record_run', { run_id: 'calib-3', benchmark_id: 'frontier-spec-ab', arm: 'CONTROL', model: 'gemini-4-hydrogen-medium', status: 'ok', tags: { question: 'Q-SPEC', stage: 'scored' }, code_ref: TRACK_CODE, outcomes: [{ item_id: 'vis_01_parse', split: 'visible', status: 'passed' }] }, 'rae');
                  }),
                  user('The baseline runs are done. Where are we?'),
                  call('next_experiment_steps', { question_id: 'Q-SPEC' }),
                  expect('EXPERIMENT-TRACKER', 'nobody typed the progress in: the step reads 3 of 3 ok runs, so the task has moved on by itself to reading the baseline and closing the step', (_s, last) => last.task.step === 'Step 2 of 11: Calibrate the baseline, task 3 of 3' && last.task.title === 'Read the baseline and close calibration' && /between 20% and 75%/.test(last.task.what_you_need_to_know) && last.task.calls_to_make.map((c) => c.tool).join() === 'get_controls_summary,complete_experiment_step' && last.task.so_far.join() === 'CONTROL: 3 of 3 ok runs'),
                  call('get_controls_summary', { benchmark_id: 'frontier-spec-ab' }),
                  call('complete_experiment_step', { question_id: 'Q-SPEC', node_id: 'Q-SPEC-CALIB', outcome: 'passed', outcome_note: 'Three baseline runs in; the baseline sits inside the working range.', evidence: { run_ids: ['calib-1', 'calib-2', 'calib-3'] } }),
                  expect('EXPERIMENT-TRACKER', 'with the runs in, calibration closes and the plan moves to the first step of the wave', (_s, last) => last.ok === true && last.completed === 'Q-SPEC-CALIB' && last.now_at === 'Step 3 of 11: Literature search'),
                  say('All three baseline runs are in the ledger, so calibration is done. Wave w2 is open; its first step is the literature search.'),
                  stop(),
                ],
              ),
            ],
          ),
        ],
      ),
    ],
    '12. Tracking an experiment: launching the wave': [
      scene(
        'Launching the wave needs the question owner: the agent asks and the step waits',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          user('Where is the Q-SPEC experiment, and can we launch the wave?'),
          call('next_experiment_steps', { question_id: 'Q-SPEC' }),
          expect('EXPERIMENT-BRIEF', 'seven steps are done and the task is the launch gate: get the owner\'s go-ahead, with the decision call filled in from the plan', (_s, last) => last.steps.filter((x) => / \(done\)$/.test(x)).length === 7 && last.task.step === 'Step 8 of 11: Launch gate' && /owner\'s decision, not yours/.test(last.task.what_you_need_to_know) && last.task.calls_to_make.length === 1 && last.task.calls_to_make[0].tool === 'raise_plan_decision' && last.task.calls_to_make[0].args.node_id === 'W2-PILOT-GATE' && last.task.calls_to_make[0].args.options.map((o) => o.key).join() === 'launch,hold'),
          call('raise_plan_decision', { question_id: 'Q-SPEC', decision_id: 'W2-LAUNCH', node_id: 'W2-PILOT-GATE', question_text: 'Launch wave w2: 3 scored runs each of CONTROL and TH-093 on frontier-spec-ab? Smoke passed on both arms. About 100k tokens a run, so about 600k in all. Baseline is inside the working range.', options: [{ key: 'launch', label: 'Launch', text: 'Run the scored wave as pre-registered.' }, { key: 'hold', label: 'Hold', text: 'Do not launch yet.' }], recommended: 'launch' }),
          expect('EXPERIMENT-TRACKER', 'the decision is open and the receipt says the plan now waits on the owner', (s, last) => last.status === 'open' && last.turn === 'owner' && /^Waiting on the question owner/.test(last.next) && s.plans['Q-SPEC'].nodes.find((n) => n.node_id === 'W2-PILOT-GATE').status === 'blocked'),
          say('The experiment is at the launch gate: framing, calibration, literature, theories, pre-registration, prep and smoke are done, and smoke passed on both arms. Launching is yours to decide, so I have asked: launch wave w2 (6 runs, about 600k tokens), or hold? I recommend launching. Nothing else moves until you answer.'),
          stop(),
        ],
        [
          scene(
            'The owner answers in the app and the wave is unblocked',
            [
              meanwhile('The question owner opens the decision in the app and chooses Launch', (w) => {
                w.call('answer_plan_decision', { question_id: 'Q-SPEC', decision_id: 'W2-LAUNCH', answer_key: 'launch', answer_note: 'Smoke is clean. Go.' }, 'rae');
              }),
              user('I answered. Carry on.'),
              call('next_experiment_steps', { question_id: 'Q-SPEC' }),
              expect('EXPERIMENT-TRACKER', 'the answer is recorded with who gave it, and the task is back with the agent: the owner approved, mark the gate done', (s, last) => last.turn === 'agent' && last.task.step === 'Step 8 of 11: Launch gate' && /The owner has approved/.test(last.task.what_you_need_to_know) && last.task.so_far.join() === 'The owner answered W2-LAUNCH: launch ("Smoke is clean. Go.")' && s.plans['Q-SPEC'].decisions[0].answered_by === 'rae'),
              call('complete_experiment_step', { question_id: 'Q-SPEC', node_id: 'W2-PILOT-GATE', outcome: 'passed', outcome_note: 'Owner approved (W2-LAUNCH).', evidence: { approval_ref: 'W2-LAUNCH' } }),
              expect('EXPERIMENT-TRACKER', 'the gate closes and the plan moves to the scored wave', (_s, last) => last.ok === true && last.now_at === 'Step 9 of 11: Scored wave'),
              call('next_experiment_steps', { question_id: 'Q-SPEC' }),
              expect('EXPERIMENT-BRIEF', 'the scored-wave task is the first round only: one run per arm, how a run is started, where each arm stands (0 of 3, smoke gate passed), with a baseline and a treatment run call filled in', (_s, last) => last.task.so_far.join(' | ') === 'CONTROL: 0 of 3 ok runs; smoke gate passed | TH-093: 0 of 3 ok runs; smoke gate passed' && last.task.step === 'Step 9 of 11: Scored wave, task 1 of 3' && last.task.title === 'Run the first round: one run per arm' && /The ledger never starts a run\. You do/.test(last.task.what_you_need_to_know) && last.task.calls_to_make.map((c) => c.args.arm || c.tool).join() === 'CONTROL,TH-093' && last.task.calls_to_make[1].args.theory_id === 'TH-093' && last.task.calls_to_make[0].args.wave === 'w2'),
              say('Your approval is recorded and the launch gate is closed. The scored wave is open: 3 runs each of CONTROL and TH-093, interleaved, none in yet. I am starting them now.'),
              stop(),
            ],
          ),
          scene(
            'Someone who does not own the question cannot answer its decision',
            [
              meanwhile('A collaborator tries to approve the launch from their own session', (w) => {
                w.call('answer_plan_decision', { question_id: 'Q-SPEC', decision_id: 'W2-LAUNCH', answer_key: 'launch' }, 'ben');
              }),
              expect('EXPERIMENT-TRACKER', 'the decision stays open and the step stays blocked: only the question owner answers', (s) => s.plans['Q-SPEC'].decisions[0].status === 'open' && s.plans['Q-SPEC'].nodes.find((n) => n.node_id === 'W2-PILOT-GATE').status === 'blocked'),
              user('Did the launch get approved?'),
              call('next_experiment_steps', { question_id: 'Q-SPEC' }),
              expect('EXPERIMENT-BRIEF', 'asking for the next task shows it is the owner\'s: the decision, its options, the recommendation and the call that answers it', (_s, last) => last.turn === 'owner' && last.task.title === 'Decide: W2-LAUNCH' && /recommends `launch`/.test(last.task.what_you_need_to_know) && last.task.calls_to_make[0].tool === 'answer_plan_decision'),
              say('Not yet. The launch decision is still open; only you, as the owner of Q-SPEC, can answer it.'),
              stop(),
            ],
          ),
        ],
      ),
    ],
  },
});
