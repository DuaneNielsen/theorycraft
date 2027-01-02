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
  dropWaiter,
  startWorker,
  workerCall,
  workerReport,
  messageWorker,
  loseWorker,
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

// How settled a verdict is, for sorting: a clear gain first, then a clear harm, then noise, then too few runs.
const VERDICT_ORDER = ['SIGNIFICANT_GAIN', 'SIGNIFICANT_HARM', 'NOISE', 'NEEDS_RUNS'];
const PAGE = 10;
// A scorer as a benchmark has it, or as the ledger knows it from another benchmark or ships it.
function knownScorer(s, scorerId) {
  for (const b of Object.values(s.benchmarks)) { const sc = (b.scorers || []).find((x) => x.scorer_id === scorerId); if (sc) return sc; }
  return SCORER_PLUGINS.includes(scorerId) ? { scorer_id: scorerId, direction: 'higher', unit: scorerId === 'jeffreys_net_bits' ? 'bits' : '', description: scorerId === 'jeffreys_net_bits' ? 'Jeffreys surprisal: each flip against the baseline counts by how surprising it is, in bits. A pass on an item the baseline rarely passes counts for more; a regression counts against.' : '', code_ref: null, ...boundsOf(scorerId) } : null;
}
// The items of a benchmark's version, as create_benchmark, update_benchmark and create_benchmark_version take them:
// { items } to keep, or a refusal.
const SPLITS = ['hidden', 'visible'];
function readItems(list) {
  const bad = (reason, item_id) => refuse('items_invalid', reason, item_id ? { field: 'items', item_id } : { field: 'items' });
  if (!Array.isArray(list) || !list.length) return bad('items is empty: list every item of this version as {item_id, split}');
  const items = [];
  for (const x of list) {
    const id = String((x && x.item_id) || '').trim();
    if (!id) return bad('every item needs an item_id');
    if (items.some((i) => i.item_id === id)) return bad('item ' + id + ' is listed twice', id);
    if (!SPLITS.includes(x.split)) return bad('item ' + id + ' needs a split: hidden or visible', id);
    items.push({ item_id: id, split: x.split, ...(has(x.task) ? { task: String(x.task) } : {}), ...(has(x.rubric) ? { rubric: String(x.rubric) } : {}) });
  }
  return { items };
}
const itemCount = (items) => ({ total: items.length, hidden: items.filter((i) => i.split === 'hidden').length });
// Whether anything on this version was measured on the items it has: a run, evidence about the tasks or the grader, or a check that an item is fair.
function itemsInUse(s, b) {
  const build = (s.builds || {})[b.benchmark_id];
  const here = (x) => x && x.benchmark_rev === b.benchmark_rev;
  return s.runs.some((r) => r.benchmark_id === b.benchmark_id && here(r))
    || (!!build && (STANDARD.criteria.some((c) => c.revScoped && (here(build.evidence[c.id]) || here((build.partial || {})[c.id]))) || Object.values(build.reviews.item_review || {}).some(here)));
}
// The changes an owner can make to a benchmark: one per field of update_benchmark.
const BENCHMARK_CHANGES = {
  // Null when the benchmark says this already: nothing is stored.
  description(s, a, ctx) {
        const b = s.benchmarks[a.benchmark_id];
        const text = String(a.description).trim(), reason = String(a.reason || '').trim();
        if (!text) return refuse('FIELD_REQUIRED', 'description must not be empty', { field: 'description' });
        if (!reason) return refuse('FIELD_REQUIRED', 'reason is required with description', { field: 'reason' });
        const previous = b.description || '';
        if (text === previous) return null;
        b.description = text;
        b.description_history = [...(b.description_history || []), { previous_description: previous, reason, changed_by: ctx.principal ? ctx.principal.subject : 'local', changed_at: SIM_NOW_ISO }];
        return { description: text, previous_description: previous };
      },
  items(s, a, ctx) {
        const b = s.benchmarks[a.benchmark_id];
        const read = readItems(a.items);
        if (!read.items) return read;
        // The same items with a task or rubric added are still the same items.
        const list = (items) => items.map((i) => i.item_id + ' ' + i.split).sort().join('\n');
        if (bItems(b).length && list(read.items) !== list(b.items) && itemsInUse(s, b)) return refuse('items_in_use', 'runs, evidence or reviews on ' + b.benchmark_rev + ' were made with the items it has: publish a version with the new ones (create_benchmark_version with items)', { benchmark_id: b.benchmark_id, benchmark_rev: b.benchmark_rev });
        b.items = read.items;
        touch(s, b, a, ctx);
        return { items: itemCount(b.items) };
      },
  code_ref(s, a, ctx) {
        const b = s.benchmarks[a.benchmark_id];
        if (!b) throw new Error(`404 unknown benchmark: ${a.benchmark_id}`);
        const denied = benchmarkOwnerGuard(s, ctx, b);
        if (denied) return denied;
        if (!a.code_ref || !a.code_ref.repo) return refuse('FIELD_REQUIRED', 'code_ref {repo, commit, path?} is required', { field: 'code_ref' });
        if (!onGitHub(s, a.code_ref.repo, a.code_ref.commit)) return codeNotFound('the benchmark', a.code_ref.repo, a.code_ref.commit);
        b.code_ref = { repo: String(a.code_ref.repo), commit: a.code_ref.commit || null, path: a.code_ref.path || null };
        b.github_repo = b.code_ref.repo;
        return { ok: true, applied: true, benchmark_id: b.benchmark_id, github_repo: b.github_repo, code_ref: b.code_ref };
      },
  status(s, a, ctx) {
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
  official_scorer(s, a, ctx) {
        const b = s.benchmarks[a.benchmark_id];
        if (!b) throw new Error(`404 unknown benchmark: ${a.benchmark_id}`);
        const denied = benchmarkOwnerGuard(s, ctx, b);
        if (denied) return denied;
        if (!b.scorers.some((x) => x.scorer_id === a.scorer_id)) throw new Error(`404 scorer ${a.scorer_id} not registered`);
        const prev = b.official_scorer;
        b.official_scorer = a.scorer_id;
        return { previous_official_scorer: prev, ...rankBenchmark(s, b.benchmark_id, b.official_scorer) };
      },
  inference_engine(s, a, ctx) {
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
  delta_min(s, a, ctx) {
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
};
// The baseline of one benchmark: its control runs and how much they vary, model by model.
function controlsSummary(s, a = {}) {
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
      }
// After a new version: the theories that showed no effect or harm on the old one, to run again.
function rerunCandidates(s, a) {
        const b = s.benchmarks[a.benchmark_id];
        const fromRev = a.from_version || b.prior_flawed_rev;
        const oldRank = rankBenchmark(s, b.benchmark_id, b.official_scorer, a.model || 'gemini-4-hydrogen-medium', fromRev);
        return {
          benchmark_id: b.benchmark_id,
          from_version: fromRev,
          target_version: b.benchmark_rev,
          rerun_candidates: oldRank.rankings.filter((r) => r.verdict === 'NOISE' || r.verdict === 'SIGNIFICANT_HARM').map((r) => ({ theory_id: r.theory_id, old_verdict: r.verdict })),
        };
      }
// ---- Search: a sentence in, the questions and theories that use its words out ------------------------
// By keyword only. Words that say nothing about the topic (grammar, small talk, and the words every record here shares, such
// as agent, theory and benchmark) are left out. Endings are dropped, so invoices finds invoice.
const SEARCH_SKIP = new Set(('a about across after again agent agents all already also always am an and another answer answered answers any anybody anyone anything are aren around as ask asked asking at away be because been before being big bigger benchmark benchmarks better best between both but by came can cannot check checked checking claim come could couldn day did didn different do does doesn doing don done down each effect effects effective either else even ever every everyone everything far figure few find finding for found from get gets getting give given go goes going good got great had has hasn have haven having he heard help helped helps her here him his hold holds how i idea ideas if improve improved improves improving in instead into is isn it its just keep keeps kind know known last let like little ll look looked looking looks lot lots made make makes making many matter may maybe me mean measured might mine more most much must my need needs never new no nobody not nothing now of off on once one ones only or other others our ours out over people person please put question questions quite rather re really research researched researching right run running runs said same say says see seem seems seen she should show since so some somebody someone something somewhere start started still studied study studying such sure swear take tell tested testing than that the their them then there these they thing things think this those though thought through to today together told too tried tries try trying up us use used uses using ve very want wants was wasn way ways we well went were weren what when where whether which while who whole why will with without won wonder wondering work worked working works worth would wouldn yes yet you your theorycraft theories theory').split(' '));
const stemOf = (w) => { const x = w.replace(/ies$/, 'y').replace(/(?:ing|ed|es|(?<!s)s)$/, (e, at) => (at >= 3 ? '' : e)); return x.length > 3 ? x.replace(/([^aeiouls])\1$/, '$1').replace(/e$/, '') : x; };
const searchWords = (text) => [...new Set((String(text || '').toLowerCase().match(/[a-z0-9]+/g) || []).filter((w) => (w.length >= 3 || /\d/.test(w)) && !SEARCH_SKIP.has(w)))];
// Everything a record can be found by: { in: where the words are, text, weight }. Its own name counts most, its description
// next. A question is also found through its theories and its benchmarks, which count least, so the theory itself ranks above
// the question it belongs to. Archived questions are left out.
function searchRecords(s) {
  const theoryText = (t) => [t.theory_id, t.name, t.hypothesis].filter(Boolean).join(' ');
  const questions = Object.values(s.questions || {}).filter((q) => q.status !== 'archived').map((q) => ({ kind: 'question', id: q.question_id, places: [
    { in: 'title', text: q.question_id + ' ' + (q.title || ''), weight: 3 },
    { in: 'description', text: [q.question, q.summary, ...(q.keywords || [])].filter(Boolean).join(' '), weight: 2 },
    ...theoriesOn(s, q).map((id) => ({ in: 'theory ' + id + ' (' + s.theories[id].name + ')', text: theoryText(s.theories[id]), weight: 1 })),
    ...(q.benchmark_ids || []).map((id) => { const b = s.benchmarks[id] || {}; return { in: 'benchmark ' + id + (b.description ? ' (' + (b.description.length > 120 ? b.description.slice(0, 117) + '...' : b.description) + ')' : ''), text: [id, b.type, b.description].filter(Boolean).join(' '), weight: 1 }; }),
  ] }));
  const theories = Object.values(s.theories).map((t) => ({ kind: 'theory', id: t.theory_id, places: [
    { in: 'name', text: t.theory_id + ' ' + (t.name || ''), weight: 3 },
    { in: 'hypothesis', text: t.hypothesis || '', weight: 2 },
  ] }));
  return [...questions, ...theories].map((r) => ({ ...r, places: r.places.map((p) => ({ ...p, stems: new Set(searchWords(p.text).map(stemOf)) })) }));
}
// Each word counts once per record, at the best place it was found: that place's weight, times how rare the word is in the
// ledger (ln(1 + records / records that have it)). A word that only begins the same (spec, specification) counts half.
function searchLedger(s, query) {
  const words = [...new Map(searchWords(query).map((w) => [stemOf(w), w]))].map(([stem, word]) => ({ stem, word }));
  const records = searchRecords(s);
  const part = (a, b) => { const [x, y] = a.length < b.length ? [a, b] : [b, a]; return x.length >= 4 && y.startsWith(x); };
  const strength = (p, stem) => (p.stems.has(stem) ? 1 : [...p.stems].some((x) => part(x, stem)) ? 0.5 : 0);
  const found = records.map((r) => words.map(({ stem }) => r.places.reduce((best, p) => { const v = p.weight * strength(p, stem); return v > best.v ? { v, in: p.in } : best; }, { v: 0, in: null })));
  const rarity = words.map((_w, i) => { const n = found.filter((f) => f[i].v > 0).length; return n ? Math.log(1 + records.length / n) : 0; });
  const hits = records.map((r, k) => {
    const at = new Map();
    words.forEach(({ word }, i) => { if (found[k][i].v) at.set(found[k][i].in, [...(at.get(found[k][i].in) || []), word]); });
    return { ...r, score: found[k].reduce((n, f, i) => n + f.v * rarity[i], 0), found_in: [...at].map(([where, ws]) => where + ': ' + ws.join(', ')) };
  }).filter((h) => h.score > 0);
  return { words: words.map((w) => w.word), missing: words.filter((_w, i) => !rarity[i]).map((w) => w.word), hits: hits.map((h, i) => [h, i]).sort(([x, i], [y, j]) => y.score - x.score || i - j).map(([h]) => h) };
}
// The theories of a question: those linked to it, those proposed for it, and those with an ok run recorded for it. Another
// question's theory on a shared benchmark is not one of them. A theory's runs on the question's benchmarks all count,
// whichever question they were recorded for.
function theoriesOn(s, q) {
  const runFor = new Set(s.runs.filter((r) => r.theory_id && r.status === 'ok' && r.tags && r.tags.question === q.question_id).map((r) => r.theory_id));
  return Object.values(s.theories).filter((t) => t.question_id === q.question_id || (q.theory_ids || []).includes(t.theory_id) || runFor.has(t.theory_id)).map((t) => t.theory_id);
}
// Who has contributed to a question and how: certified wins first. Runs are those of its theories and the controls.
function contributorRows(s, q, names) {
  const own = theoriesOn(s, q);
  const model = (q.baseline && q.baseline.model) || 'gemini-4-hydrogen-medium';
  const stats = {};
  const ensure = (who) => (stats[who] = stats[who] || { contributor: who, certified_wins: 0, winning_theories_owned: 0, reproductions_contributed: 0, runs_submitted: 0 });
  for (const n of names) if (n) ensure(n);
  const won = new Set(); const certWon = new Set();
  for (const bid of q.benchmark_ids || []) {
    const b = s.benchmarks[bid];
    if (!b) continue;
    for (const row of rankBenchmark(s, bid, scoringFor(s, b, q), model).rankings) {
      if (row.verdict !== 'SIGNIFICANT_GAIN' || !row.theory_owner || !own.includes(row.theory_id)) continue;
      const key = row.theory_owner + ':' + row.theory_id;
      if (!won.has(key)) { won.add(key); ensure(row.theory_owner).winning_theories_owned += 1; }
      if (row.certified_runs > 0 && !certWon.has(key)) { certWon.add(key); ensure(row.theory_owner).certified_wins += 1; }
    }
    for (const r of s.runs) {
      if (r.benchmark_id !== bid || r.benchmark_rev !== b.benchmark_rev || r.status !== 'ok' || (r.theory_id && !own.includes(r.theory_id))) continue;
      if (r.submitted_by) ensure(r.submitted_by).runs_submitted += 1;
      if (r.reproduced_by) ensure(r.reproduced_by).reproductions_contributed += 1;
    }
  }
  return Object.values(stats).sort((x, y) => (y.certified_wins - x.certified_wins) || (y.winning_theories_owned - x.winning_theories_owned) || (y.reproductions_contributed - x.reproductions_contributed) || (y.runs_submitted - x.runs_submitted) || (x.contributor < y.contributor ? -1 : 1));
}
// One page of a sorted list, in list_runs' terms: offset and limit in, total and next (the next offset, or null) out.
function pageOf(rows, a) {
  const offset = Math.max(0, Number(a.offset) || 0);
  const limit = Math.max(1, Number(a.limit) || PAGE);
  const next = offset + limit < rows.length ? offset + limit : null;
  return { rows: rows.slice(offset, offset + limit), total: rows.length, offset, next };
}
// A question's theories in lead order: each theory's results on every linked benchmark, combined into one lift.
function questionStanding(s, q, certifiedOnly) {
  const model = (q.baseline && q.baseline.model) || 'gemini-4-hydrogen-medium';
  const own = theoriesOn(s, q);
  const baselines = [];
  const byTheory = new Map();
  for (const id of q.benchmark_ids || []) {
    const b = s.benchmarks[id];
    if (!b) continue;
    const ranked = rankBenchmark(s, id, scoringFor(s, b, q), model, null, certifiedOnly ? isCertified : null);
    const uncertified = s.runs.filter((r) => r.benchmark_id === id && r.benchmark_rev === b.benchmark_rev && r.model === model && r.status === 'ok' && r.arm === 'CONTROL' && !isCertified(r)).map((r) => r.run_id);
    baselines.push({ benchmark_id: id, benchmark_owner: b.owner, scorer_id: ranked.scorer_id, model, control_n: ranked.control_n, uncertified_controls: certifiedOnly ? [] : uncertified, open_challenges: openChallenges(s, id) });
    for (const row of ranked.rankings.filter((x) => own.includes(x.theory_id))) { const { rank, ...rest } = row; (byTheory.get(row.theory_id) || byTheory.set(row.theory_id, []).get(row.theory_id)).push({ benchmark_id: id, ...rest }); }
  }
  const theories = [...byTheory.entries()].map(([theory_id, on]) => {
    const deltas = on.map((x) => x.delta_signed).filter((x) => x != null);
    const verdict = VERDICT_ORDER.find((v) => on.some((x) => x.verdict === v)) || on[0].verdict;
    return { theory_id, name: on[0].name, theory_owner: on[0].theory_owner, verdict, lift: deltas.length ? r4(deltas.reduce((n, x) => n + x, 0) / deltas.length) : null, ci90: on.length === 1 ? on[0].ci90 ?? null : null, certified_runs: on.reduce((n, x) => n + (x.certified_runs || 0), 0), benchmarks: on };
  });
  const order = (v) => { const i = VERDICT_ORDER.indexOf(v); return i < 0 ? VERDICT_ORDER.length : i; };
  // Rank is the biggest effect where it has been tested. A theory that only does harm comes last, so it never leads.
  const place = (x) => (x.verdict === 'SIGNIFICANT_HARM' ? VERDICT_ORDER.length + 1 : order(x.verdict));
  theories.sort((x, y) => place(x) - place(y) || (y.lift ?? -999) - (x.lift ?? -999));
  return { baselines, theories: theories.map((t, i) => ({ rank: i + 1, ...t, ...standingOf(q, model, baselines, t) })) };
}

// What a theory's results add up to across the question's benchmarks, most settled first.
const STANDINGS = ['Established', 'Promising lead', 'Mixed', 'No effect', 'Harmful', 'Needs runs'];
const RUNS_TO_SAY = 3; // runs of an arm on a benchmark before its result is worth reading (the SOP's floor)
// A theory's standing in a question, how much of the question it has been tested on, and what to run next.
// A benchmark counts as tested once the theory has a verdict there; too few runs (of it or of the baseline) is not tested.
function standingOf(q, model, baselines, t) {
  const ids = baselines.map((b) => b.benchmark_id);
  const on = (id) => t.benchmarks.find((x) => x.benchmark_id === id) || null;
  const tested = ids.filter((id) => on(id) && on(id).verdict !== 'NEEDS_RUNS');
  const withVerdict = (v) => tested.filter((id) => on(id).verdict === v);
  const gain = withVerdict('SIGNIFICANT_GAIN');
  const harm = withVerdict('SIGNIFICANT_HARM');
  const flat = withVerdict('NOISE');
  const untested = ids.filter((id) => !tested.includes(id));
  const everywhere = untested.length === 0;
  const standing = !tested.length ? 'Needs runs'
    : gain.length && (harm.length || flat.length) ? 'Mixed'
    : gain.length ? (everywhere ? 'Established' : 'Promising lead')
    : harm.length ? 'Harmful'
    : everywhere ? 'No effect' : 'Needs runs';
  const part = (label, list) => (list.length ? [label + ' ' + list.join(', ')] : []);
  const reason = [...part('clear gain on', gain), ...part('clear harm on', harm), ...part('no clear effect on', flat), ...part('too few runs to say on', untested.filter((id) => on(id))), ...part('not yet run on', untested.filter((id) => !on(id)))].join('; ');
  let next_step = null;
  if (untested.length && (standing === 'Promising lead' || standing === 'Needs runs')) {
    const id = untested[0];
    const row = on(id);
    const controls = row ? row.n_control : baselines.find((b) => b.benchmark_id === id).control_n;
    const more = Math.max(0, RUNS_TO_SAY - (row ? row.n_treatment : 0));
    const moreControls = Math.max(0, RUNS_TO_SAY - controls);
    const rest = untested.slice(1);
    next_step = 'For ' + q.owner + ', who owns ' + q.question_id + ': '
      + (more ? 'run ' + t.theory_id + ' on ' + id + ', ' + more + ' more run' + (more === 1 ? '' : 's') + ' on ' + model + ', and record each with record_run { benchmark_id: "' + id + '", arm: "' + t.theory_id + '", theory_id: "' + t.theory_id + '", model: "' + model + '", question: "' + q.question_id + '", status: "ok", outcomes: [...], code_ref: { repo, commit } }.' : t.theory_id + ' has its runs on ' + id + '.')
      + (moreControls ? ' The baseline on ' + id + ' has ' + controls + ' control run' + (controls === 1 ? '' : 's') + ' and needs ' + RUNS_TO_SAY + ': record ' + moreControls + ' more the same way with arm: "CONTROL" and no theory_id.' : '')
      + (standing === 'Promising lead'
        ? (rest.length ? ' That says whether the gain holds on ' + id + '; ' + rest.join(', ') + ' still to run before it can be Established.' : ' A clear gain there too makes ' + t.theory_id + ' Established on ' + q.question_id + ': an answer, not a lead. Anything else makes it Mixed.')
        : ' That gives ' + t.theory_id + ' a result on ' + id + (rest.length ? '; ' + rest.join(', ') + ' still to run after it.' : '.'));
  }
  return { standing, standing_reason: reason.charAt(0).toUpperCase() + reason.slice(1) + '.', coverage: { tested: tested.length, of: ids.length, untested_on: untested }, next_step };
}
// Whether a question has an answer: only when the theory at the top of its ranking is Established.
function answerOf(q, theories) {
  const lead = theories[0];
  if (!lead) return { answered: false, theory_id: null, standing: null, text: 'No answer yet: no theory of ' + q.question_id + ' has a run on its benchmarks.' };
  const who = lead.theory_id + ' (' + lead.name + ')';
  const cover = 'tested on ' + lead.coverage.tested + ' of ' + lead.coverage.of + ' benchmark' + (lead.coverage.of === 1 ? '' : 's');
  const also = theories.filter((t) => t !== lead && t.standing === 'Established').map((t) => t.theory_id);
  const text = lead.standing === 'Established' ? 'Answered: ' + who + ' is Established, a clear gain on every benchmark of the question (' + cover + ').'
    : lead.standing === 'Promising lead' ? 'No answer yet. ' + who + ' is leading, not confirmed: a promising lead, ' + cover + '. ' + lead.standing_reason + ' ' + lead.next_step
    : 'No answer yet. ' + who + ' ranks first, and its standing is ' + lead.standing + ' (' + cover + '). ' + lead.standing_reason + (lead.next_step ? ' ' + lead.next_step : '');
  return { answered: lead.standing === 'Established', theory_id: lead.theory_id, standing: lead.standing, text: text + (also.length && lead.standing !== 'Established' ? ' Established lower in the ranking: ' + also.join(', ') + '.' : '') };
}

function rankBenchmark(s, benchmarkId, scorerIdOverride, model = 'gemini-4-hydrogen-medium', revOverride = null, runFilter = null) {
  const b = s.benchmarks[benchmarkId];
  if (!b) throw new Error(`404 unknown benchmark: ${benchmarkId}`);
  const scorerId = scorerIdOverride || b.official_scorer;
  const scorer = b.scorers.find((x) => x.scorer_id === scorerId) || knownScorer(s, scorerId);
  if (!scorer) throw new Error(`404 unknown scorer ${scorerId}: list_scorers lists the scorers the ledger has`);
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

// ---- Challenges: anyone says what is wrong with a benchmark, and its owner answers -----------------------
// They are only read beside a benchmark and what rests on it: nothing here is used in a score, a ranking or a status.
const openChallenges = (s, id) => s.challenges.filter((c) => c.benchmark_id === id && c.status === 'open').length;
function challengeView(c) {
  const { answered_by, ...rest } = c;
  return { ...rest, raised_by_name: c.raised_by, answered_by_name: answered_by };
}
const challengesOn = (s, id) => s.challenges.filter((c) => c.benchmark_id === id).reverse().map(challengeView);
const unknownChallenge = (id) => refuse('unknown_challenge', 'unknown challenge: ' + id, { challenge_id: id });
const challengeClosed = (c) => refuse('challenge_closed', c.challenge_id + ' is ' + c.status + ': only an open challenge can be answered or withdrawn', { challenge_id: c.challenge_id, status: c.status });
const missingField = (a, fields) => { const field = fields.find((f) => !has(a[f])); return field ? refuse('FIELD_REQUIRED', field + ' is required', { field }) : null; };
// The items a version is known to have: the list of the benchmark, and what the runs of that version answered.
const knownItems = (s, b, rev) => new Set([...bItems(b).map((i) => i.item_id), ...s.runs.filter((r) => r.benchmark_id === b.benchmark_id && r.benchmark_rev === rev).flatMap((r) => (r.outcomes || []).map((o) => o.item_id))]);
// The challenges a new version says it fixes, or the refusal of a list that cannot be right.
function readFixes(s, b, ids) {
  const fixed = [];
  for (const id of new Set(ids || [])) {
    const c = s.challenges.find((x) => x.challenge_id === id);
    if (!c || c.benchmark_id !== b.benchmark_id) return refuse('unknown_challenge', id + ' is not a challenge to ' + b.benchmark_id, { challenge_id: id, benchmark_id: b.benchmark_id });
    if (c.fixed_in_rev) return refuse('challenge_closed', id + ' is already fixed in ' + c.fixed_in_rev, { challenge_id: id, fixed_in_rev: c.fixed_in_rev });
    fixed.push(c);
  }
  return fixed;
}

// ---- Stars: one per person on a benchmark or a question ---------------------------------------------------
// They are only counted beside it: nothing here is used in a score, a ranking, a standing or a default order.
const starsOn = (s, kind, id) => s.stars.filter((x) => x.kind === kind && x.id === id);
function starView(s, kind, id, ctx) {
  const on = starsOn(s, kind, id);
  return { stars: on.length, ...(ctx && ctx.principal ? { starred_by_me: on.some((x) => x.starred_by === ctx.principal.subject) } : {}) };
}
// The most starred first; rows with as many stars keep the order they had.
const mostStarred = (s, kind, rows, idOf) => rows.map((x, i) => [x, i, starsOn(s, kind, idOf(x)).length]).sort(([, i, m], [, j, n]) => n - m || i - j).map(([x]) => x);

// Phase 1 GitHub / Forgejo check: the repo (and commit, when given) a benchmark, a scorer or a run names must exist.
// The sim models GitHub as s.github = { 'owner/repo': [commit, ...] } and Forgejo question repos in s.questionRepos.
// The sim cannot look inside a real repo. It lists the commits its stories name. For the repos of the benchmarks being
// built, where an agent works in a checkout, it also takes any well-formed commit id as pushed, so the agent can cite
// the commit it just made.
const WORKING_REPOS = ['rae/promql-fix', 'rae/lit-review', 'rae/shell-guard', 'rae/q-spec-runs', 'ana/q-spec-runs'];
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

// A question's public repo: empty but for its README. One that is there stays as it is.
const questionRepoUrl = (id) => 'https://git.theorycraft.gigamind.io/questions/' + id;
function makeQuestionRepo(s, id) {
  s.questionRepos = s.questionRepos || {};
  if (!s.questionRepos[id]) s.questionRepos[id] = { question_id: id, repo_url: questionRepoUrl(id), sso_provider: SIM_ISS, indexed_at: SIM_NOW_ISO, branches: ['main'], commits: [], papers: [] };
  return s.questionRepos[id];
}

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
          { scorer_id: 'overall_pass_rate', direction: 'higher', unit: 'ratio', description: 'Unweighted pass rate across all outcomes[]', code_ref: { repo: 'acme/scorers', commit: '9c8d7e6', path: 'overall_pass_rate.mjs' } },
          { scorer_id: 'hidden_s_test', direction: 'higher', unit: 'ratio', description: 'Hidden split pass rate (s_test)', code_ref: { repo: 'acme/scorers', commit: '9c8d7e6', path: 'hidden_s_test.mjs' } },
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
          { scorer_id: 'bpb_weighted_eval', direction: 'lower', unit: 'bits/base', description: 'Base-weighted held-out bits per base across eval files', code_ref: { repo: 'acme/scorers', commit: '9c8d7e6', path: 'bpb_weighted_eval.py' } },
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
          { scorer_id: 'oracle_pass_rate', direction: 'higher', unit: 'ratio', description: 'Prometheus v3.13.5 conformance pass rate', code_ref: { repo: 'acme/scorers', commit: '9c8d7e6', path: 'oracle_pass_rate.mjs' } },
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
  s.pluginMeta = {};
  s.now = 642;
  // The identity provider's directory: the subjects it can sign in.
  s.identities = { rae: { identity: 'rae' }, ana: { identity: 'ana' }, kim: { identity: 'kim' }, ben: { identity: 'ben' } };
  s.certifications = [];
  s.challenges = [];
  s.stars = [];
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
      // The spec theories, and ana's TH-300, which rae linked as a rival way to a correct parser.
      theory_ids: ['TH-093', 'TH-094', 'TH-104', 'TH-300'],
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
  // One experiment plan per question. Every step carries who is doing it, so several people can work one question
  // (freshness: active under 12h, stale 12 to 48h, abandoned after 48h).
  const theirs = (node_id, title, contributor, last_activity_at, wave) => ({ node_id, wave, kind: 'custom', title, instructions: null, status: 'running', spec: {}, outcome: null, outcome_note: null, evidence: null, completed_by: null, contributor, last_activity_at });
  s.plans = { 'Q-SPEC': { question_id: 'Q-SPEC', playbook: 'custom', status: 'active', revision: 2, created_by: 'rae', created_at: '2026-12-10T09:00:00Z', updated_at: '2026-12-16T17:00:00Z', runner_repo: 'rae/q-spec-runs', nodes: [theirs('rae-wave-1', 'Baseline + TH-093/TH-104 hidden-test verification', 'rae', '2026-12-16T17:00:00Z', 'rae-w1'), theirs('ben-wave-1', 'Few-shot worked examples sweep', 'ben', '2026-12-14T15:00:00Z', 'ben-w1')], edges: [], targets: [], decisions: [] } };
  // What exists on GitHub (phase 1 checks that a named repo and commit exist; nothing is cloned or run).
  s.github = {
    'rae/q-spec-runs': ['c0ffee1'],
    'ana/q-spec-runs': ['c0ffee1'],
    'kim/bench-lit-recall': ['main'],
    'kim/th-201': ['a1b2c3d'],
    'kim/ctrl': ['7d3a91e', 'b4d1e5f'],
    'ana/th-300': ['b4d1e5f'],
    'acme/scorers': ['9c8d7e6'],
    'kim/scorers': ['e5f6a7b'],
  };
  for (const b of Object.values(s.benchmarks)) s.github[`acme/bench-${b.benchmark_id}`] = ['main', 'seed'];
  s.github['acme/bench-promql'].push('5d2e8f1'); // rae's fix of spec.md L180
  return s;
}

const FS_ITEMS = ['vis_01_parse', 'vis_02_lint', 'hid_01_dag', 'hid_02_fmt', 'hid_03_r_before_h', 'hid_18_fr202_cycle'];
// What each item's grader says when it fails, so a results file reads like a real run.
const FS_ERRORS = { vis_01_parse: 'ParseError: unexpected token "->" at line 4, column 9', hid_01_dag: 'AssertionError: expected 5 edges, got 4 (missing b -> d)', hid_02_fmt: 'AssertionError: output differs from the canonical form at line 12' };
const fsOutcomes = (failing = []) => testOutcomes(FS_ITEMS.map((id) => [id, id.startsWith('vis') ? 'visible' : 'hidden', 'spec', failing.includes(id) ? 'failed' : 'passed', failing.includes(id) ? (FS_ERRORS[id] || 'AssertionError: ' + id + ': output does not match the reference') : null]));


// ---- Benchmark build manager ---------------------------------------------------------------------
// NEW, not on the server yet. A build per benchmark tracks its construction, in seven linear steps, against a
// named minimum standard (mvb-v1). It reads everything it can from the ledger as it is today (the benchmark's
// class, scorers, control type, engine, delta_min, code_ref and its CONTROL runs) through the existing tools;
// only the build_* tools, the review queues and report_run_progress are additions.

const MIN_CONTROLS = 10; // stochastic CONTROL batch, as in the benchmark-calibration skill
const BAND = [0.2, 0.75]; // CONTROL operating band, as in the benchmark-calibration skill
const MIN_JUDGE_LABELS = 30; // OPEN: no published floor; reported sets run 39 to 200. No minimum agreement yet.
const MIN_MOVABLE = 0.5; // OPEN: share of items the baseline passes sometimes but not always
const MAX_AUDITED = 60; // all right: the grader is very likely wrong on fewer than 1 outcome in 20
const MAX_ITEMS_CHECKED = 100; // all fair: fewer than about 1 item in 30 is unfair
const SPOT_CHECK = 5; // entries of the grader check the owner may look over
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
// What an item is judged on, and how bad a problem can be. Severe and major make it unfair; minor and nit are left alone.
const FAIR_ITEM = {
  criteria: [
    { id: 'task_says_enough', name: 'The task says enough', passes: 'Someone capable, given only the task text, knows what a right answer is.', fails: 'The tests check something the task never mentions.' },
    { id: 'accepts_right_answers', name: 'The grader accepts every right answer', passes: 'A correct answer that differs from the reference solution is accepted too.', fails: 'A different correct answer, actually run, is rejected.' },
    { id: 'rejects_wrong_answers', name: 'The grader rejects wrong answers', passes: 'Doing nothing fails, and so does hard-coding the example.', fails: 'Doing nothing, or hard-coding the example, passes.' },
    { id: 'measures_what_it_says', name: 'It measures what the write-up says', passes: 'What decides the result is the skill the write-up defines.', fails: 'It mostly tests something else.' },
  ],
  severities: [
    { id: 'severe', means: 'The item gives the wrong result for an ordinary answer, or measures something else. Its score means nothing.', must_fix: true },
    { id: 'major', means: 'A realistic agent will sometimes get the wrong result because of it.', must_fix: true },
    { id: 'minor', means: 'Only an unusual answer that a realistic agent would hardly give gets the wrong result. An answer written on purpose to slip past the tests is such an answer.', must_fix: false },
    { id: 'nit', means: 'Wording or style. No result changes.', must_fix: false },
  ],
};
const mustFix = (findings) => (findings || []).filter((f) => FAIR_ITEM.severities.some((x) => x.must_fix && x.id === f.severity));
const criteriaList = () => FAIR_ITEM.criteria.map((c) => c.id + ' (' + c.name + ')').join(', ');
const severityList = () => FAIR_ITEM.severities.map((x) => x.id).join(', ');
// Why the findings on an item cannot be taken; null when they can. Without one an item cannot be unfair.
function findingProblem(verdict, findings, at) {
  if (!findings.length && verdict === 'unfair') return refuse('finding_required', 'an unfair item needs what is wrong with it: findings [{criterion, severity, note}]. criterion: ' + criteriaList() + '. severity: ' + severityList(), at);
  for (const f of findings) {
    if (!FAIR_ITEM.criteria.some((c) => c.id === f.criterion)) return refuse('unknown_criterion', 'a finding names one of these criteria: ' + criteriaList(), at);
    if (!FAIR_ITEM.severities.some((x) => x.id === f.severity)) return refuse('unknown_severity', 'a finding has one of these severities: ' + severityList(), at);
    if (!has(f.note)) return refuse('note_required', 'a finding needs a note', at);
  }
  return null;
}
// An item that cannot stay, with what is wrong with it: a line for each finding to fix, or the note of a verdict without.
const wrongWith = (x) => (x.findings.length ? x.findings.map((f) => '- `' + x.item + '`: ' + f.severity + ', "' + FAIR_ITEM.criteria.find((c) => c.id === f.criterion).name + '": ' + f.note).join('\n') : '- `' + x.item + '`: ' + (x.note || ''));

// All of these when there are at most `most`, as they are; else a simple random sample of that many, the same on every read.
function sample(all, most, key) {
  if (all.length <= most) return all;
  return [...all].sort((x, y) => mixed(key(x)) - mixed(key(y)) || (key(x) < key(y) ? -1 : 1)).slice(0, most);
}
// The baseline run the grader check reads: the one that has verdicts, else the first. More runs do not change it.
function auditedRun(s, b) {
  const runs = controlsOf(s, b), given = Object.keys(reviewsOn(s.builds[b.benchmark_id], b, 'pilot_audit'));
  return runs.find((r) => given.some((e) => e.startsWith(r.run_id + '/'))) || runs[0];
}
const QUEUES = {
  item_review: {
    criterion: 'ITEM-REVIEW', verdicts: ['fair', 'unfair'], needsNote: [],
    inAll: (_s, b) => bItems(b).length,
    entries: (_s, b) => sample(bItems(b), MAX_ITEMS_CHECKED, (i) => b.benchmark_rev + '/' + i.item_id).map((i) => ({ entry_id: i.item_id, split: i.split })),
  },
  pilot_audit: {
    criterion: 'PILOT-AUDIT', verdicts: ['outcome_right', 'grader_error', 'infra_error'], needsNote: ['grader_error', 'infra_error'],
    inAll: (s, b) => (auditedRun(s, b) || { outcomes: [] }).outcomes.length,
    entries: (s, b) => {
      const run = auditedRun(s, b);
      return run ? sample(run.outcomes, MAX_AUDITED, (o) => run.run_id + '/' + o.item_id).map((o) => ({ entry_id: run.run_id + '/' + o.item_id, run_id: run.run_id, item_id: o.item_id, outcome: o.status, ...(run.code_ref ? { transcript: 'logs/pilot/' + run.run_id + '/' + o.item_id + '.md, a file in your checkout of ' + run.code_ref.repo + ' (commit ' + run.code_ref.commit + ')' } : {}) })) : [];
    },
  },
  dead_items: {
    criterion: 'DEAD-ITEMS', verdicts: ['hard_but_valid', 'broken'], needsNote: ['hard_but_valid', 'broken'],
    entries: (s, b) => controlProfile(s, b).dead.map((id) => ({ entry_id: id })),
  },
  judge_labels: {
    criterion: 'JUDGE-LABELS', verdicts: ['pass', 'fail', 'cant_tell'], needsNote: [],
    entries: (s, b) => judgeSample(s, b).map(({ judge_verdict, ...x }) => x),
  },
};
const reviewsOn = (build, b, queue) => Object.fromEntries(Object.entries(build.reviews[queue] || {}).filter(([, r]) => r.benchmark_rev === b.benchmark_rev));
const byKind = (reviews) => ({ human: Object.values(reviews).filter((r) => r.by_kind === 'human').length, agent: Object.values(reviews).filter((r) => r.by_kind === 'agent').length });

function queueState(s, b, build, queue) {
  const entries = QUEUES[queue].entries(s, b);
  const reviews = reviewsOn(build, b, queue);
  const open = entries.filter((e) => !reviews[e.entry_id]).map((e) => e.entry_id);
  const withVerdict = (v) => entries.filter((e) => reviews[e.entry_id] && reviews[e.entry_id].verdict === v).map((e) => e.entry_id);
  const inAll = QUEUES[queue].inAll ? QUEUES[queue].inAll(s, b) : null;
  return { entries, reviews, open, withVerdict, ofAll: inAll > entries.length ? ', a random sample of the ' + inAll : '', observed: { reviewed: entries.length - open.length, total: entries.length, by_kind: byKind(reviews), ...(inAll === null ? {} : { in_all: inAll }) } };
}
// A few entries of the grader check for the owner to look over if they want to: what was judged wrong first, then others.
function spotCheck(q) {
  const wrong = ['grader_error', 'infra_error'].flatMap(q.withVerdict);
  const others = q.entries.map((e) => e.entry_id).filter((e) => !wrong.includes(e));
  return [...wrong, ...sample(others, Math.max(0, SPOT_CHECK - wrong.length), (e) => e)].slice(0, SPOT_CHECK);
}

// The items that cannot stay as they are, once a review of items has every verdict: from then on they are work for the agent.
const CANNOT_STAY = { 'ITEM-REVIEW': 'unfair', 'DEAD-ITEMS': 'broken' };
function toFix(s, b, build, id) {
  if (!CANNOT_STAY[id]) return [];
  const q = queueState(s, b, build, criterion(id).queue);
  return q.open.length ? [] : q.withVerdict(CANNOT_STAY[id]).map((item) => ({ item, note: q.reviews[item].note, findings: mustFix(q.reviews[item].findings) }));
}
const fixOrDrop = (items) => (items.length ? items.length + (items.length === 1 ? ' item' : ' items') + ' to fix or drop: ' + items.map((x) => x.item).join(', ') : null);

// The outputs a person labels to check the judge: a sample of what the pilot's runs produced, taken from their outcomes.
// The run of the grader check is left out, because that check shows its verdicts. A few spares are offered, and one more for each
// output the person could not call. The order is fixed by the entry ids, mixed so the sample is not all one run or item,
// and an output that has its label stays in the sample when more runs come in.
const JUDGE_SPARES = 4;
function mixed(id) {
  let h = 2166136261;
  for (let i = 0; i < id.length; i++) h = Math.imul(h ^ id.charCodeAt(i), 16777619);
  h = Math.imul(h ^ (h >>> 13), 1540483477);
  return (h ^ (h >>> 15)) >>> 0;
}
function judgeSample(s, b) {
  const reviews = Object.entries(reviewsOn(s.builds[b.benchmark_id], b, 'judge_labels'));
  const labelled = new Set(reviews.map(([id]) => id));
  const outputs = controlsOf(s, b).filter((r) => r !== auditedRun(s, b)).flatMap((r) => r.outcomes.filter((o) => has(o.output) && ['passed', 'failed'].includes(o.status)).map((o) => {
    const { task, rubric } = bItems(b).find((i) => i.item_id === o.item_id) || {};
    return { entry_id: r.run_id + '/' + o.item_id, ...(task ? { task } : {}), ...(rubric ? { rubric } : {}), output: o.output, judge_verdict: o.status === 'passed' ? 'pass' : 'fail' };
  }));
  outputs.sort((x, y) => mixed(x.entry_id) - mixed(y.entry_id) || (x.entry_id < y.entry_id ? -1 : 1));
  let room = MIN_JUDGE_LABELS + JUDGE_SPARES + reviews.filter(([, r]) => r.verdict === 'cant_tell').length - outputs.filter((x) => labelled.has(x.entry_id)).length;
  return outputs.filter((x) => labelled.has(x.entry_id) || room-- > 0);
}

function judgePairs(s, b, build) {
  const reviews = reviewsOn(build, b, 'judge_labels');
  return judgeSample(s, b).filter((x) => reviews[x.entry_id] && reviews[x.entry_id].verdict !== 'cant_tell').map((x) => ({ id: x.entry_id, a: x.judge_verdict, b: reviews[x.entry_id].verdict }));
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
      title: 'The capability under test is defined, with two examples, the claimed generality and how a score may be read, and the owner has accepted it',
      fields: ['definition', 'examples', 'claimed_generality', 'interpretation', 'ref'],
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
    // First, because everything after it is counted against the list of items.
    {
      id: 'HOLDOUT', stage: 'tasks', kind: 'observed', who: 'builder', source: 'Kapoor 2024; Bean 2025',
      title: 'The items are listed, and a hidden split exists and is what the score is computed on',
      observe: (_s, b) => {
        const hidden = bItems(b).filter((i) => i.split === 'hidden').length;
        return { met: hidden > 0, observed: { hidden_items: hidden, items: bItems(b).length }, why: hidden ? null : bItems(b).length ? 'no item is labelled split=hidden' : 'the benchmark has no items yet' };
      },
    },
    {
      id: 'REFERENCE-SOLUTIONS', stage: 'tasks', kind: 'measured', who: 'builder', revScoped: true, source: 'ABC T.9; Anthropic 2026',
      title: 'Every item has a sealed reference solution that passes its grader',
      fields: ['solutions_written', 'items_with_reference', 'ref'],
      partFields: [['solutions_written'], ['items_with_reference']],
      check: (e, b) => (!bItems(b).length ? 'the benchmark has no items yet: send them with update_benchmark (items)' : has(e.solutions_written) && Number(e.solutions_written) !== bItems(b).length ? e.solutions_written + ' of ' + bItems(b).length + ' items have a reference solution written' : has(e.items_with_reference) && Number(e.items_with_reference) !== bItems(b).length ? e.items_with_reference + ' of ' + bItems(b).length + ' items have a passing reference solution' : null),
    },
    {
      id: 'ISOLATION', stage: 'tasks', kind: 'attested', who: 'builder', revScoped: true, source: 'ABC T.5; BenchJack 2026',
      title: 'Ground truth and tests are unreachable from the agent sandbox, and grading reads nothing the agent could forge',
      fields: ['how_checked', 'ref'],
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
      title: 'Check every item is fair',
      observe: (s, b, build) => {
        const q = queueState(s, b, build, 'item_review');
        const why = q.open.length || !q.entries.length ? q.observed.reviewed + ' of ' + q.observed.total + ' items checked' + q.ofAll : fixOrDrop(toFix(s, b, build, 'ITEM-REVIEW'));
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
      id: 'PILOT-AUDIT', stage: 'review', kind: 'review', queue: 'pilot_audit', who: 'builder', source: 'HAL 2025; ABC T.10; Unearned Passes 2026',
      title: 'Check the grader: the outcomes of one baseline run, or a random sample of 60 of them, were read and judged right, a grader error or an infrastructure error',
      observe: (s, b, build) => {
        const q = queueState(s, b, build, 'pilot_audit');
        if (!q.entries.length) return { met: false, observed: q.observed, why: 'no baseline run to audit yet' };
        const grader = q.withVerdict('grader_error');
        const why = grader.length ? grader.length + ' outcome' + (grader.length === 1 ? ' was a grader error' : 's were grader errors') + ' (' + grader.join(', ') + '): fix the grader and publish a version' : q.open.length ? q.observed.reviewed + ' of ' + q.observed.total + ' outcomes reviewed' + q.ofAll : null;
        return { met: !why, observed: { ...q.observed, grader_right: q.withVerdict('outcome_right').length, grader_errors: grader, infra_errors: q.withVerdict('infra_error'), spot_check: spotCheck(q) }, why };
      },
    },
    {
      id: 'DEAD-ITEMS', stage: 'review', kind: 'review', queue: 'dead_items', who: 'builder', source: 'Anthropic 2026; Fluid Benchmarking 2025',
      title: 'Never-passed items: an item no CONTROL run passes is treated as broken until someone says otherwise',
      observe: (s, b, build) => {
        const p = controlProfile(s, b);
        if (p.n < MIN_CONTROLS) return { met: false, observed: { controls: p.n }, why: 'needs ' + MIN_CONTROLS + ' CONTROL runs to tell a hard item from a broken one' };
        const q = queueState(s, b, build, 'dead_items');
        const why = q.open.length ? 'untriaged: ' + q.open.join(', ') : fixOrDrop(toFix(s, b, build, 'DEAD-ITEMS'));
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
        return { met: enough, observed: { ...q.observed, labelled: pairs.length, needed: MIN_JUDGE_LABELS, skipped, ...result }, why: enough ? null : pairs.length + ' of ' + MIN_JUDGE_LABELS + ' outputs labelled' + (q.entries.length - skipped >= MIN_JUDGE_LABELS ? '' : '; the baseline runs after the first hold only ' + (q.entries.length - skipped) + ' to label: their outcomes carry the output the judge graded') };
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
// The agent's last question to the owner, while the step it was asked about is still the one in hand.
function questionOf(build, r) {
  const q = (build.questions || []).at(-1);
  return r && q && q.criterion_id === r.criterion_id ? q : null;
}

// What the agent's own app wants the person to approve there, while the check it was about is still the one in hand.
function waitsInApp(build, r) {
  const w = build.agent && build.agent.waits_in_app;
  return r && w && w.criterion_id === r.criterion_id ? w : null;
}
const ANSWER_IN_THE_APP = 'Answer in $APP, where your agent runs, not on this page: $APP wants your approval before this goes on, and a yes here does not reach it.';
// What the owner does about an agent that stopped and only said why with leave_topic.
const AGENT_STOPPED = 'Your agent stopped here and waits for you.$WHY If the app it runs in asks for your approval, answer in that app: a yes on this page does not reach it. Otherwise write to your agent on this page.';
// Such an agent is not at work, whatever it read since. The reason is the owner's to read, as on the topic's page.
function agentStopped(s, b, who, now) {
  if (now.state !== 'agent_working' && (now.state !== 'no_agent' || now.reason === 'signed_out')) return null;
  const left = leftOn(s, b.owner, 'benchmark:' + b.benchmark_id);
  if (!left) return null;
  const base = { step: now.step, step_no: now.step_no, criterion_id: now.criterion_id, state: 'your_turn', can_hand_to_agent: false };
  return who === b.owner ? { ...base, action: AGENT_STOPPED.replace('$WHY', () => ' It says: ' + left.reason.replace(/\.+$/, '') + '.'), left } : { ...base, action: AGENT_STOPPED.replace('$WHY', '') };
}
// The agent works on a build again that it had left as it is.
const goesOnWith = (s, b, who) => { if (s.left) delete s.left[who + '/benchmark:' + b.benchmark_id]; };

// How a check stands, to tell whether anything was done about it since.
function checkStands(s, b, build, r) {
  const c = criterion(r.criterion_id);
  if (c.id === 'CONSTRUCT') return JSON.stringify([(build.evidence.CONSTRUCT || {}).revision, build.writeup]);
  return JSON.stringify(r.observed || build.evidence[c.id] || null);
}
// The agent's question on an owner's check that the owner answered and nobody acted on yet. Applying the answer changes how the
// check stands; what is open after that is the owner's again.
function answeredOf(s, b, build, r) {
  const q = questionOf(build, r);
  if (!q || !q.answer) return null;
  const c = criterion(r.criterion_id);
  const owners = c.who === 'owner' || (c.id === 'CONSTRUCT' && build.evidence.CONSTRUCT && !build.writeup.pending);
  return owners && !toFix(s, b, build, c.id).length && q.stood === checkStands(s, b, build, r) ? q : null;
}
const toApply = (s, b, build, r) => { const q = answeredOf(s, b, build, r); return q && !q.left ? q : null; };
// What is wrong with what the options of a question set: the page shows the option, so it has to say what it sets.
const DECIDED_AT = { CONSTRUCT: ['accept_writeup'], 'SCORING-SETUP': ['pilot_model'], ENGINE: ['inference_engine', 'delta_min', 'delta_min_mode'], 'DELTA-MIN': ['delta_min', 'delta_min_mode'], 'PILOT-AUDIT': ['hand_review'], 'DEAD-ITEMS': ['hand_review'] };
function setsProblem(id, options, sets) {
  if (!sets.length) return null;
  if (sets.length !== options.length) return 'sets needs one entry for each option, {} for one that sets nothing: ' + options.length + ' options, ' + sets.length + ' entries';
  const allowed = DECIDED_AT[id] || [];
  for (const [i, set] of sets.entries()) {
    for (const [field, value] of Object.entries(set)) {
      if (!allowed.includes(field)) return field + ' is not what the owner decides at ' + id + '; there it is ' + (allowed.join(', ') || 'nothing');
      const said = ['pilot_model', 'inference_engine'].includes(field) ? options[i].includes(value) : field !== 'delta_min' || options[i].includes(String(value)) || options[i].includes(value * 100 + '%');
      if (field === 'inference_engine' && said && !ENGINES.includes(value)) return 'inference_engine must be one of ' + ENGINES.join(', ');
      if (!said) return 'the option "' + options[i] + '" sets ' + field + ' to ' + JSON.stringify(value) + ' and does not say so: the owner sees only the option';
    }
  }
  return null;
}
const shownQuestion = ({ stood, left, ...q }) => q;
// What the owner has to do on a step the agent left to them after their answer, with the agent's reason, which is theirs to read.
function leftToOwner(s, b, who, now) {
  const build = s.builds[b.benchmark_id];
  const q = answeredOf(s, b, build, rowsOf(s, b.benchmark_id).find(blocks));
  const l = (s.left || {})[b.owner + '/benchmark:' + b.benchmark_id];
  return now.state === 'your_turn' && q && q.left && l && who === b.owner ? now.action.replace(/\.+$/, '') + '. Your agent says: ' + l.reason : null;
}

function turnOf(s, b, build, rows) {
  const r = rows.find(blocks);
  if (!r) return { state: 'done', text: 'All seven steps are done.' };
  const c = criterion(r.criterion_id);
  let turn = c.who === 'owner' ? 'you' : 'agent';
  let action = r.why;
  if (c.id === 'CONSTRUCT') {
    if (build.writeup.pending) action = 'Apply the owner\'s change: ' + build.writeup.pending.text;
    else if (build.evidence.CONSTRUCT) { turn = 'you'; action = 'Read the draft write-up: ask for a change, or accept it.'; }
    else action = 'Draft the write-up from the repo.';
  }
  const answered = toApply(s, b, build, r);
  if (answered) { turn = 'agent'; action = 'Apply the owner\'s answer: ' + answered.answer.text; }
  const base = { step: r.stage, step_no: stepNo(r.stage), criterion_id: c.id };
  const inApp = waitsInApp(build, r);
  if (inApp) return { state: 'your_turn', ...base, waits_in_app: inApp.app, action: (ANSWER_IN_THE_APP.split('$APP').join(inApp.app) + ' ' + inApp.what).trim(), can_hand_to_agent: false };
  const asked = questionOf(build, r);
  if (asked && !asked.answer) return { state: 'your_turn', ...base, action: asked.text, can_hand_to_agent: false };
  if (turn === 'you') return { state: 'your_turn', ...base, action, can_hand_to_agent: false };
  const resume = CONNECT;
  if (build.signed_out) return { state: 'no_agent', reason: 'signed_out', ...base, since: fmt(build.signed_out.at), refused_calls: build.signed_out.refused, action, paste: resume };
  if (!build.agent) return { state: 'no_agent', reason: 'never', ...base, action, paste: CONNECT };
  if (s.now - build.agent.last_seen > QUIET_AFTER) return { state: 'no_agent', reason: 'quiet', ...base, last_seen: fmt(build.agent.last_seen), was_doing: build.agent.note, action, paste: resume };
  return { state: 'agent_working', ...base, by: build.agent.by, since: fmt(build.agent.since), note: build.agent.note, doing: action };
}

// Is an agent listening for the owner? Asked only when the step is the owner's. The waiter's stream is its heartbeat: the
// server counts it as listening until nothing was heard for WAITER_GONE_AFTER minutes, so a reconnect does not show.
const WAITER_GONE_AFTER = 2;
const listening = (heard) => ({ agent_listening: heard, ...(heard ? {} : { paste: CONNECT }) });
// The person's coordinator listens for all their topics; an agent without it may still wait on one build.
const heardBy = (ctx) => ctx.waiting('agent.needed') || ctx.waiting('build.owner_acted');

// A call an agent makes that does something on a build is its heartbeat: taking the topic, saying what it does, recording work. A
// read is not, whoever reads, and neither are calls the app makes for a person (as: human).
function touch(s, b, a, ctx) {
  const build = (s.builds || {})[b.benchmark_id];
  if (!build || (a && a.as === 'human')) return;
  const fresh = !build.agent || build.signed_out || s.now - build.agent.last_seen > QUIET_AFTER;
  build.agent = { by: me(s, ctx), since: fresh ? s.now : build.agent.since, last_seen: s.now, note: fresh ? '' : build.agent.note, ...(build.agent && build.agent.waits_in_app ? { waits_in_app: build.agent.waits_in_app } : {}) };
  build.signed_out = null;
}
// A run that starts or reports: what the same person's app had refused goes on.
function runGoesOn(s, b, a, ctx) {
  touch(s, b, a, ctx);
  const build = (s.builds || {})[b.benchmark_id];
  if (build && build.agent && (build.agent.waits_in_app || {}).by === me(s, ctx)) delete build.agent.waits_in_app;
  goesOnWith(s, b, me(s, ctx));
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
    [p + '-ANALYSE', 'analysis', wave + ': Analysis, pooled lift & cost multiple', 'Inspect get_research_question, get_theory, confidence, and median cost multiple vs CONTROL (plus BoN-k when >= 1.5x spend).'],
    [p + '-WRITEUP', 'verdict', wave + ': Write-up & theory logs', 'Write RESULTS.md, update question doc & theory cards, and attach theory_logs citing exact run_ids.'],
  ];
}
function buildPlan(q, a, who) {
  const qid = q.question_id, playbook = a.playbook || 'standard-research-loop-v1';
  const benches = (a.benchmarks && a.benchmarks.length ? a.benchmarks : q.benchmark_ids) || [];
  const model = a.model || (q.baseline && q.baseline.model) || null;
  const wave = a.wave || qid.toLowerCase() + 'w1';
  // The baseline is always an arm of the standard plan: added first when the caller's list leaves it out. wave-only leans
  // on control runs already in the ledger, so there the list stands as sent.
  const asked = a.arms || [];
  const arms = asked.length && (playbook === 'wave-only' || asked.some((x) => /^control$/i.test(String(x).trim()))) ? asked : ['CONTROL', ...asked];
  const n = Number(a.n || 6), calibN = Number(a.calibration_n || 10);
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
// How many runs a new plan asks for, as a sentence to add to the answer; empty when it plans none.
function runsPlanned(plan) {
  const of = (kind) => { const n = plan.nodes.find((x) => x.kind === kind); return n ? plan.targets.filter((t) => t.node_id === n.node_id) : []; };
  const count = (n, what) => n + ' ' + what + ' run' + (n === 1 ? '' : 's');
  const calib = of('calibration'), smoke = of('smoke'), scored = of('scored_wave');
  const parts = [
    ...(calib.length ? [count(calib[0].target_n, 'baseline') + ' in calibration'] : []),
    ...(smoke.length && scored.length ? ['in the wave ' + count(smoke[0].target_n, 'smoke') + ' and ' + count(scored[0].target_n, 'scored') + ' for each arm (' + plan.nodes.find((x) => x.kind === 'scored_wave').spec.arms.join(', ') + ')'] : []),
  ];
  if (!parts.length) return '';
  const benches = [...new Set((calib.length ? calib : smoke).map((t) => t.benchmark_id))];
  return ' Runs planned on ' + (benches.length > 1 ? 'each of ' : '') + benches.join(', ') + ': ' + parts.join('; ') + '.';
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
// Whether the owner's answer says no. A key such as reject_wave is a no by its first word: a runner token's permission hangs
// on this, so a doubtful key refuses. A label is a sentence ("No fourth seed needed"), so it is a no only when it is one of
// the words alone or opens with a verb that cannot mean yes.
const REFUSAL_VERB = /^(reject|rejected|decline|declined|deny|denied|abort|do not)( |$)/;
const isRefusal = (d) => { const words = (t) => String(t || '').toLowerCase().replace(/don't/g, 'do not').split(/[^a-z0-9]+/).filter(Boolean).join(' '); const key = words(d.answer_key), label = words((d.options.find((o) => o.key === d.answer_key) || {}).label); return REFUSAL_VERB.test(key) || /^(no|stop|hold|cancel)( |$)/.test(key) || REFUSAL_VERB.test(label) || /^(no|stop|hold|cancel|no go)$/.test(label); };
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
    const approval_state = !mine.length ? (n.kind === 'pilot_gate' ? 'needs_owner' : 'not_required') : open_decisions.length ? 'pending_human' : last && isRefusal(last) ? 'rejected' : 'approved';
    return { node_id: n.node_id, wave: n.wave, kind: n.kind, title: n.title, instructions: n.instructions, status: n.status, evidence_state, approval_state, depends_on, planned: { target_count: run_targets.length, total_planned_runs: run_targets.reduce((x, t) => x + t.target_n, 0) }, observed: { ok_runs: okRuns, running_runs: running, unsatisfied_deps }, run_targets, open_decisions, outcome: n.outcome, outcome_note: n.outcome_note, completed_by: n.completed_by, contributor: n.contributor, ...computePlanFreshness(n.last_activity_at), ready_to_complete: active && prereqs && !open_decisions.length && all_ok && approval_state !== 'needs_owner', ready: !open_decisions.length && ((n.status === 'pending' && prereqs) || (n.status === 'in_progress' && prereqs && run_targets.length > 0 && all_ok)) };
  });
  const by_status = nodes.reduce((m, n) => ((m[n.status] = (m[n.status] || 0) + 1), m), {});
  return { question_id: plan.question_id, playbook: plan.playbook, status: plan.status, revision: plan.revision, created_by: plan.created_by, nodes, edges: plan.edges, decisions: plan.decisions, warnings: [], summary: { total_nodes: nodes.length, by_status, ready_nodes: nodes.filter((n) => n.ready).map((n) => n.node_id), open_decisions: plan.decisions.filter((d) => d.status === 'open').length }, to_test_a_theory: TEST_A_THEORY(plan.question_id) };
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
    know: '**Goal.** Fix what is being compared against before anything runs. A question has exactly one baseline model, and every result on it is a difference from that model out of the box. If the baseline is vague, or changes halfway, runs from different days cannot be pooled and the answer means nothing.\n\n**What to do.**\n1. Read the question (get_research_question). Check it asks one thing that a benchmark score could answer.\n2. Confirm the baseline model is ' + x.model + '. A different model is never a new baseline: it is a competing theory, run as its own arm.\n3. Confirm the benchmark (' + x.bench + ') is linked to the question, and that it measures what the question asks. Read its write-up if it has one.\n4. Mark this step done with a note saying what the baseline is and which benchmarks are linked.\n\n**It is wrong if** the question bundles two things (a new prompt and a new model), or the benchmark was picked because it is to hand and not because it measures what is asked.',
    success: 'The question has one baseline model and at least one linked benchmark, and this step is marked done with a note that names both.',
    calls: [{ tool: 'get_research_question', args: { question_id: x.qid } }, { tool: 'update_research_question', args: { question_id: x.qid, benchmark_ids: [x.bench] }, note: 'Only if the benchmark is not linked yet.' }, x.done('Baseline model is ' + x.model + '; ' + x.bench + ' is linked to ' + x.qid + '.')],
  }),
  calibration: (x) => { const run = (id) => ({ tool: 'record_run', args: { run_id: id, benchmark_id: x.bench, arm: 'CONTROL', model: x.model, status: 'ok', tags: { question: x.qid, stage: 'scored' }, code_ref: { repo: 'rae/q-spec-runs', commit: 'c0ffee1' }, outcomes: [{ item_id: 'hid_01', split: 'hidden', status: 'passed' }, { item_id: 'hid_02', split: 'hidden', status: 'failed' }] }, note: 'When the run has finished, with one outcome per item.' }); return { parts: [
    { done: x.ok >= 1, title: 'Run one baseline run and read it',
      know: '**Goal.** Learn how the baseline behaves on this benchmark before testing anything against it. This task is the first run only: one run, read by hand, so a broken harness costs one run and not ' + x.calibN + '.\n\n' + "**How a run is started.** The ledger never starts a run. You do, with the question's runner at the committed revision: its README gives the command (for example `./run.sh --arm CONTROL --model MODEL --out runs/RUN_ID`). If there is no runner that produces one outcome per item, stop and build one first (your integrate-runner skill covers it), commit it, and cite that commit as `code_ref` on every run.".replace('MODEL', x.model) + '\n\n' + "**CONTROL is the agent out of the box**: its normal harness, all its default tools, and a plain prompt that states the task. No hints, no tools removed, no custom scaffolding. A weakened baseline makes every theory look good." + '\n\n**What to do.**\n1. Start one run: arm `CONTROL`, model ' + x.model + ', benchmark ' + x.bench + '.\n2. When it ends, read the transcript. Did the agent get the task? Did the grader run on every item?\n3. Record it with record_run, tagged `question: "' + x.qid + '"` and `stage: "scored"`, with `code_ref` and one outcome per item labelled with its split. A run that crashed is recorded with `status: "failed"`, not left out.\n\n**It is wrong if** the run is tagged to a different question or left untagged: it will not count.',
      success: 'One ok baseline run on ' + x.bench + ' is in the ledger, tagged to ' + x.qid + '.', calls: [run('calib-1')] },
    { done: x.ok >= x.need, title: 'Run the remaining baseline runs',
      know: '**Goal.** Get enough baseline runs to see how much the score moves when nothing changes: ' + x.calibN + ' in all. Every later claim ("this theory helps") is a difference measured against that spread.\n\n**What to do.** `so_far` says how many are in. For each run still needed, do exactly what you did for the first: same command, same model, same benchmark version, same budget. Only the randomness differs. Record each with record_run as before, with a new run id.\n\nThe tracker counts the runs itself from the ledger; you do not report progress. When they are all in, ask for your next task.\n\n**It is wrong if** anything changed between runs (a prompt tweak, a longer timeout), or a crashed run is left out.',
      success: x.calibN + ' ok baseline runs are in the ledger.', calls: [run('calib-2')] },
    { done: false, title: 'Read the baseline and close calibration',
      know: '**Goal.** Decide whether this baseline can be tested against. The runs are in; now read them.\n\n**Check two things** (get_benchmark):\n1. **The baseline sits in the working range**, between 20% and 75% of the way from the worst score to the best. Above it, a better method has no room to show; below it, most items are probably broken. Outside the range, stop and fix the benchmark; do not carry on.\n2. **The spread** from run to run. It decides the smallest difference worth reporting (delta_min) and how many runs a comparison needs. Write it down.\n\nThen mark this step done with the mean, the spread and the run ids.',
      success: 'The baseline mean is inside the working range, and this step is marked done citing the mean, the spread and the run ids.', calls: [{ tool: 'get_benchmark', args: { benchmark_id: x.bench } }, x.done('Baseline mean 0.48, inside the working range; run-to-run spread 0.06.', { run_ids: ['calib-1', 'calib-2', 'calib-3'] })] },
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
      success: 'A passing smoke gate names one run per arm, and this step is marked done citing it.', calls: [{ tool: 'record_gate', args: { gate_id: 'g-' + x.wave + '-smoke', benchmark_id: x.bench, kind: 'smoke', passed: true, wave: x.wave, run_ids: [x.wave + '-smoke-control', x.wave + '-smoke-th093'], model_family: String(x.model).split('-')[0].toLowerCase(), benchmark_rev: x.rev, instrument: 'unversioned', task_subset: 'all', evidence_path: 'waves/' + x.wave + '/smoke.md', reason: 'Both arms ran end to end; the treatment arm received the typed spec; grading ran on every item.' } }, x.done('Smoke clean on both arms; gate g-' + x.wave + '-smoke passed.', { gate_ids: ['g-' + x.wave + '-smoke'] })] },
  ] }; },
  pilot_gate: (x) => ({
    know: '**Goal.** Get a person\'s go-ahead before the expensive part. The scored wave is ' + x.arms.length * x.n + ' runs; launching it is the owner\'s decision, not yours.\n\n**What to do.**\n1. Check the three things the owner will want to know: the smoke gate passed on every arm; what a run costs (tokens from the smoke runs, times ' + x.arms.length * x.n + '); and that the baseline is still inside the working range (20% to 75%).\n2. Ask the owner with raise_plan_decision. Do this before you reply, even when the person you are talking to is the owner: they answer it in the app, and a question asked only in chat is not there. Put those three facts in the question so it can be answered without looking anything up. Give the options (launch, hold) and say which you recommend.\n3. This step then waits. Do not start scored runs.\n4. When the owner has answered, call read_experiment_plan again: it tells you what to do with the answer.\n\n**It is wrong if** the question says only "launch?" with no cost and no smoke result, it was asked only in chat, or scored runs start before the answer.',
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
    know: '**Goal.** Read what the wave shows, the way it was pre-registered to be read, and no other way.\n\n**What to do.**\n1. For each theory, read its verdict (get_theory). It is one of three: an effect at least as big as delta_min, with confidence (a gain, or a harm); a difference confidently smaller than delta_min (no meaningful effect); or not enough runs to say.\n2. Read the answer for the question as a whole (get_research_question).\n3. **Read the cost.** Compare median tokens per run against CONTROL. A gain that costs three times as much is a different finding from a free one; if the theory spends 1.5 times or more, compare it with the compute-matched baseline too.\n4. Look at the runs behind any surprising number before believing it: a result carried by one item, or by one odd run, is not a result.\n\n**Do not** slice the data until something clears the bar, drop runs you dislike, or change delta_min. "Not enough runs to say" is a result; report it as that.',
    success: 'Every theory in the wave has a verdict you have read, with its cost against the baseline, and this step is marked done with those in the note.',
    calls: [{ tool: 'get_theory', args: { theory_id: 'TH-093' }, note: 'One per theory in the wave.' }, { tool: 'get_research_question', args: { question_id: x.qid } }, x.done('TH-093: gain of 0.11 over CONTROL, above delta_min 0.05, CI90 0.04 to 0.18; cost 1.2x baseline. Gain is spread across items, not carried by one.')],
  }),
  verdict: (x) => ({
    know: '**Goal.** Leave a record someone else can check and build on: what was tested, what was found, and exactly which runs it rests on.\n\n**What to do.**\n1. Write RESULTS.md for the wave: the question, the arms, the pre-registration, the verdict for each theory with its interval and cost, anything that went wrong, and what it does not show.\n2. Record the verdict on each theory with the run ids it rests on.\n3. If the result is worth others\' attention, post it as a Notable Result on the question.\n4. Say what the next wave should test, or that the question is answered.\n\n**It is wrong if** a claim has no run ids behind it, a null result is left out, or the write-up says more than the claimed scope of the benchmark allows.',
    success: 'RESULTS.md is committed, each theory\'s verdict cites its runs, and this step is marked done.',
    calls: [x.done('RESULTS.md committed. TH-093 supported: +0.11 over CONTROL (CI90 0.04 to 0.18) at 1.2x cost, n=' + x.n + ' per arm.', { paths: ['rae/q-spec-runs@d00d5ee: waves/' + x.wave + '/RESULTS.md'], run_ids: [x.wave + '-control-1', x.wave + '-th093-1'] })],
  }),
};
const planCtx = (plan, n) => { const all = plan.targets; const batch = all.filter((y) => /BATCH/.test(y.node_id)); const waveN = plan.nodes.find((y) => y.kind === 'scored_wave'); const calib = plan.nodes.find((y) => y.kind === 'calibration'); return { qid: plan.question_id, node: n, wave: (waveN && waveN.wave) || n.wave || 'w1', bench: (all[0] || {}).benchmark_id || 'the benchmark', model: (all[0] || {}).model || 'the baseline model', arms: [...new Set((batch.length ? batch : all).map((y) => y.arm))], n: (waveN && waveN.spec.n) || 3, calibN: (calib && calib.spec.calibration_n) || 10, done: (note, evidence) => ({ tool: 'complete_experiment_step', args: { question_id: plan.question_id, node_id: n.node_id, outcome: 'passed', outcome_note: note, ...(evidence ? { evidence } : {}) }, note: 'Last, when the work is done.' }) }; };
const TEST_A_THEORY = (qid) => 'To test a theory of your own on this question: register it with submit_theory, then call amend_experiment_plan { question_id: "' + qid + '", add_wave: "<your name>-w1", theory_id: "<the theory>" }. That adds your own steps to this plan and answers with the first task.';
// The steps a contributor gets for testing one theory on a question that already has its baseline: write the arm,
// smoke it, run it, read it. The baseline runs are the question's own; only the theory's arm is run.
function theoryWave(s, plan, a, who) {
  const wave = String(a.add_wave), P = wave.toUpperCase(), th = a.theory_id, q = s.questions[plan.question_id];
  const bench = a.benchmark_id || (q.benchmark_ids || [])[0];
  const model = a.model || (q.baseline && q.baseline.model) || (s.runs.find((r) => r.benchmark_id === bench && r.arm === 'CONTROL') || {}).model || null;
  const n = Number(a.n || 3);
  const steps = [[P + '-PREP', 'prep', 'Write the theory as an arm of the runner'], [P + '-SMOKE', 'smoke', 'Smoke run'], [P + '-BATCH', 'scored_wave', 'Scored runs (N=' + n + ')'], [P + '-ANALYSE', 'analysis', 'Read the result']];
  const nodes = steps.map(([node_id, kind, title]) => ({ node_id, wave, kind, title: wave + ': ' + title, instructions: null, status: 'pending', spec: { theory_wave: true, theory_id: th, n, benchmark_id: bench, model }, outcome: null, outcome_note: null, evidence: null, completed_by: null, contributor: who, last_activity_at: SIM_NOW_ISO }));
  const edges = steps.slice(1).map(([id], i) => ({ from_node_id: steps[i][0], to_node_id: id, edge_kind: 'blocks' }));
  const target = (node_id, stage, target_n, gate) => ({ target_id: node_id + '-' + (bench + '-' + th + '-' + model).replace(/[\/ :]/g, '_'), node_id, benchmark_id: bench, model, arm: th, theory_id: th, stage, task_subset: 'all', target_n, requires_smoke_gate: gate, requires_canary_gate: false });
  return { nodes, edges, targets: [target(P + '-SMOKE', 'smoke', 1, false), target(P + '-BATCH', 'scored', n, true)] };
}
const THEORY_TITLES = { prep: 'Write the theory as an arm', smoke: 'Smoke run', scored_wave: 'Scored runs', analysis: 'Read the result' };
const THEORY_BRIEF = {
  prep: (x) => ({
    know: '**Goal.** Turn ' + x.th + ' into something the benchmark can run: an arm of the question\'s runner that differs from the baseline in exactly one thing, the theory.\n\n**The runner** is the repository ' + x.repo + '. Look in your working folder first: a checkout of it is usually already there, under ' + x.repo + '. Clone it only if there is none. Its README says how arms are laid out and how a run is started. The baseline arm is CONTROL: the agent out of the box with a plain statement of the task.\n\n**What to do.**\n1. Read the benchmark (get_benchmark) and the runner\'s README, so you know what the agent is asked to do and what an arm may change.\n2. Write the arm for ' + x.th + ': what the agent is given on top of the task, and nothing else. No answers, no hints about the hidden items.\n3. Commit and push it. Every run cites that commit.\n4. Mark this step done, citing the commit and saying in one line what the arm changes.\n\n**It is wrong if** the arm changes anything besides the theory (a longer budget, extra tools), or if it leaks what the hidden items check.',
    success: 'The arm for ' + x.th + ' is committed in ' + x.repo + ', and this step is marked done citing the commit.',
    calls: [{ tool: 'get_benchmark', args: { benchmark_id: x.bench }, note: 'What the agent is asked to do.' }, x.done('Arm ' + x.th + ' committed at f7a29e1: the agent also gets fuzzer counterexamples next to the spec. Nothing else differs from CONTROL.', { paths: [x.repo + '@f7a29e1: arms/' + x.th + '/'] })],
  }),
  smoke: (x) => { const run = { tool: 'record_run', args: { run_id: x.wave + '-smoke-1', benchmark_id: x.bench, theory_id: x.th, model: x.model, wave: x.wave, status: 'ok', tags: { question: x.qid, stage: 'smoke' }, code_ref: { repo: x.repo, commit: 'f7a29e1' }, outcomes: [{ item_id: 'hid_01', split: 'hidden', status: 'passed' }] }, note: 'The outcomes are the ones the runner wrote, one per item.' }; return { parts: [
    { done: x.ok >= x.need, title: 'Run the arm once and record it',
      know: '**Goal.** Prove the arm works end to end before paying for the scored runs.\n\n**How a run is started.** The ledger never starts a run. You do, with the runner at the commit you pushed: its README gives the command. The runner writes a results file with one outcome per item.\n\n**What to do.**\n1. Start one run of arm ' + x.th + ' on ' + x.bench + ', model ' + x.model + '.\n2. Read what it wrote. Did the agent receive the theory\'s change? Was every item graded?\n3. Record it with record_run exactly as the runner reported it, tagged `question: "' + x.qid + '"`, `stage: "smoke"` and wave `' + x.wave + '`. A run that crashed is recorded as failed, not left out.',
      success: 'One ok smoke run of ' + x.th + ' is in the ledger on wave ' + x.wave + '.', calls: [run] },
    { done: false, title: 'Record the smoke gate',
      know: '**Goal.** Say, from what the smoke run actually did, whether the scored runs may start. Scored runs do not count until a passing smoke gate exists.\n\n**What to do.** If the run was clean, record a passing gate (record_gate) naming the run and what you checked, then mark this step done citing the gate. If anything was off, record the gate as failed, fix the arm and smoke it again.',
      success: 'A passing smoke gate names the smoke run, and this step is marked done citing it.', calls: [{ tool: 'record_gate', args: { gate_id: 'g-' + x.wave + '-smoke', benchmark_id: x.bench, kind: 'smoke', passed: true, wave: x.wave, run_ids: [x.wave + '-smoke-1'], model_family: String(x.model).split('-')[0].toLowerCase(), benchmark_rev: x.rev, instrument: 'unversioned', task_subset: 'all', evidence_path: 'waves/' + x.wave + '/smoke.md', reason: 'The arm ran end to end, the agent received the theory\'s change, and every item was graded.' } }, x.done('Smoke clean; gate g-' + x.wave + '-smoke passed.', { gate_ids: ['g-' + x.wave + '-smoke'] })] },
  ] }; },
  scored_wave: (x) => { const run = (i) => ({ tool: 'record_run', args: { run_id: x.wave + '-' + i, benchmark_id: x.bench, theory_id: x.th, model: x.model, wave: x.wave, status: 'ok', tags: { question: x.qid, stage: 'scored' }, code_ref: { repo: x.repo, commit: 'f7a29e1' }, tokens: 95000, agent_time_s: 143, outcomes: [{ item_id: 'hid_01', split: 'hidden', status: 'passed' }] }, note: 'One call per run, with the outcomes the runner wrote.' }); return { parts: [
    { done: x.ok >= x.need, title: 'Run the arm ' + x.n + ' times and record each run',
      know: '**Goal.** Produce the runs the result rests on: ' + x.n + ' runs of ' + x.th + ', each started the same way as the smoke run, from the same commit. Nothing is tuned from here on.\n\nThe baseline is already in the ledger: the question\'s own CONTROL runs on ' + x.bench + '. You do not rerun it.\n\n**What to do.** For each run: start it with the runner, then record it with record_run exactly as reported, tagged `question: "' + x.qid + '"`, `stage: "scored"` and wave `' + x.wave + '`, with a new run id. `so_far` says how many are in. A run that crashes is recorded with that status and does not count.\n\nrecord_run says so if the result is notable: a clear gain nobody has certified yet. The benchmark\'s owner is told.',
      success: x.n + ' ok scored runs of ' + x.th + ' are in the ledger on wave ' + x.wave + '.', calls: [run(1)] },
    { done: false, title: 'Close the runs',
      know: '**Goal.** Freeze the set of runs the result rests on. Mark this step done, citing the run ids and saying whether any run failed.',
      success: 'This step is marked done citing the run ids.', calls: [x.done('All ' + x.n + ' runs in; none failed.', { run_ids: [x.wave + '-1'] })] },
  ] }; },
  analysis: (x) => ({
    know: '**Goal.** Read what the runs show and tell the person plainly.\n\n**What to do.**\n1. Read the theory\'s verdict (get_theory): a gain or a harm at least as big as the smallest effect worth reporting, no meaningful effect, or not enough runs to say.\n2. Read where that puts it on the question (get_research_question).\n3. Compare the cost per run with the baseline\'s.\n4. Mark this step done with the verdict, the size of the effect and the cost in the note. If it is a Notable Result, say that the benchmark\'s owner has been told and that it stays uncertified until they reproduce it.',
    success: 'You have read the verdict for ' + x.th + ', and this step is marked done with it in the note.',
    calls: [{ tool: 'get_theory', args: { theory_id: x.th } }, { tool: 'get_research_question', args: { question_id: x.qid } }, x.done(x.th + ': gain of 0.375 over CONTROL on ' + x.bench + ', a Notable Result, uncertified. Cost about the same as the baseline.')],
  }),
};
const OPEN_STEP = (n) => !['done', 'skipped', 'failed', 'cancelled'].includes(n.status);
function planBrief(s, plan, opts = {}) {
  const v = planView(s, plan);
  // On a plan several people work, each sees their own steps; the others' work is listed beside it.
  const shared = new Set(plan.nodes.map((n) => n.contributor)).size > 1;
  const mineOf = (n) => !shared || !opts.who || n.contributor === opts.who;
  const own = plan.nodes.filter(mineOf);
  const others = shared ? v.nodes.filter((n) => n.contributor !== opts.who && OPEN_STEP(n)).map((n) => ({ contributor: n.contributor, step: n.title, freshness: n.freshness, hours_since_activity: n.hours_since_activity })) : [];
  if (shared && opts.who && !own.length) return opts.receipt ? { question_id: plan.question_id, now_at: 'You have no steps on this plan.', turn: 'nobody', next: TEST_A_THEORY(plan.question_id) } : { question_id: plan.question_id, steps: [], turn: 'nobody', task: null, others_at_work: others, to_test_a_theory: TEST_A_THEORY(plan.question_id) };
  const i = plan.nodes.findIndex((n) => mineOf(n) && OPEN_STEP(n));
  const title = (n) => (n.spec && n.spec.theory_wave ? THEORY_TITLES[n.kind] : PLAN_TITLES[n.kind]) || n.title;
  const no = (k) => own.indexOf(plan.nodes[k]) + 1;
  const steps = own.map((n, k) => (k + 1) + '. ' + title(n) + (!OPEN_STEP(n) ? ' (done)' : plan.nodes.indexOf(n) === i ? ' (now)' : ''));
  const call = 'read_experiment_plan { question_id: "' + plan.question_id + '" }';
  if (i < 0) return opts.receipt ? { question_id: plan.question_id, now_at: 'All ' + own.length + ' steps are done.', turn: 'nobody', next: 'Nothing left to do on this plan.' } : { question_id: plan.question_id, steps, turn: 'nobody', task: null };
  const n = plan.nodes[i], nv = v.nodes[i];
  const open = plan.decisions.find((d) => d.node_id === n.node_id && d.status === 'open');
  const answered = plan.decisions.filter((d) => d.node_id === n.node_id && d.status === 'answered').pop();
  const at = 'Step ' + no(i) + ' of ' + own.length + ': ' + title(n);
  const turn = open ? 'owner' : 'agent';
  let task;
  if (open) task = { step: at, title: 'Decide: ' + open.decision_id, what_you_need_to_know: '**The agent has stopped here and needs your decision.**\n\n' + open.question_text + '\n\n**Options.**\n' + open.options.map((o) => '- `' + o.key + '` (' + o.label + '): ' + o.text).join('\n') + (open.recommended ? '\n\nThe agent recommends `' + open.recommended + '`.' : '') + '\n\nOnly the owner of ' + plan.question_id + ' can answer. Nothing further happens on this plan until you do.', success: 'The decision is answered.', calls_to_make: [{ tool: 'answer_plan_decision', args: { question_id: plan.question_id, decision_id: open.decision_id, answer_key: open.recommended || open.options[0].key, answer_note: 'Smoke is clean. Go.' }, note: 'The note is optional.' }] };
  else {
    const tw = n.spec && n.spec.theory_wave;
    const x = tw ? { qid: plan.question_id, node: n, wave: n.wave, th: n.spec.theory_id, bench: n.spec.benchmark_id, model: n.spec.model, n: n.spec.n, repo: plan.runner_repo || 'the question\'s runner repository', done: planCtx(plan, n).done } : planCtx(plan, n);
    x.rev = (s.benchmarks[x.bench] || {}).benchmark_rev || '<benchmark version>';
    x.ok = nv.run_targets.reduce((k, t) => k + t.observed.ok, 0); x.need = nv.run_targets.reduce((k, t) => k + t.target_n, 0); x.minOk = nv.run_targets.length ? Math.min(...nv.run_targets.map((t) => t.observed.ok)) : 0;
    let b = tw && THEORY_BRIEF[n.kind] ? THEORY_BRIEF[n.kind](x) : PLAN_BRIEF[n.kind] ? PLAN_BRIEF[n.kind](x) : { know: n.instructions || n.title, success: 'This step is marked done with a note saying what was done.', calls: [x.done('What was done.')] };
    // A step that takes more than one sitting is handed out a task at a time; which task is read from the ledger.
    let part = '';
    if (b.parts) { const k = Math.max(0, b.parts.findIndex((p) => !p.done)); part = ', task ' + (k + 1) + ' of ' + b.parts.length; b = b.parts[k]; }
    task = { step: at + part, title: b.title || title(n), what_you_need_to_know: b.know };
    const sf = nv.run_targets.map((t) => t.arm + ': ' + t.observed.ok + ' of ' + t.target_n + ' ok runs' + (t.observed.running ? ', ' + t.observed.running + ' running' : '') + (t.observed.failed ? ', ' + t.observed.failed + ' failed' : '') + (t.gates.smoke !== 'not_required' ? '; smoke gate ' + t.gates.smoke : ''));
    if (answered) { sf.push('The owner answered ' + answered.decision_id + ': ' + answered.answer_key + (answered.answer_note ? ' ("' + answered.answer_note + '")' : '')); if (nv.approval_state === 'approved') { task.what_you_need_to_know = '**The owner has approved.** Mark this step done, citing the decision. The next step opens once you do.'; b.calls = [{ tool: 'complete_experiment_step', args: { question_id: plan.question_id, node_id: n.node_id, outcome: 'passed', outcome_note: 'Owner approved (' + answered.decision_id + ').', evidence: { approval_ref: answered.decision_id } } }]; } }
    if (sf.length) task.so_far = sf;
    task.success = b.success;
    task.calls_to_make = exampleCalls(b.calls);
    task.calls_note = EXAMPLE_NOTE + ' The question, step, benchmark, model, wave and tags are the real ones for this plan. Each call answers with where the plan now stands and the next task, so you can carry on from its answer.';
  }
  // What a write answers with: where the plan is now and the next task itself.
  if (opts.receipt) return { question_id: plan.question_id, now_at: at, turn, next: turn === 'owner' ? 'Waiting on the question owner. Call ' + call + ' once they have answered.' : 'Your next task is in next_task.', ...(turn === 'agent' ? { next_task: task } : {}) };
  return { question_id: plan.question_id, steps, turn, task, ...(others.length ? { others_at_work: others } : {}) };
}
const planNode = (last, id) => ((last.nodes || last.ready || []).concat(last.in_progress || [])).find((n) => n.node_id === id) || {};

// A plan on Q-SPEC for wave w2 (CONTROL against TH-093, 3 runs each), worked up to the launch gate: framing and
// calibration done, the theories registered, pre-registration frozen, the harness prepared, one smoke run per arm
// recorded and the smoke gate passed.
const TRACK = { question_id: 'Q-SPEC', playbook: 'standard-research-loop-v1', wave: 'w2', benchmarks: ['frontier-spec-ab'], model: 'gemini-4-hydrogen-medium', arms: ['CONTROL', 'TH-093'], n: 3, calibration_n: 3 };
const TRACK_CODE = { repo: 'rae/q-spec-runs', commit: 'c0ffee1' };
function trackerWorld() {
  const s = makeMultiUserWorld();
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
  "CONSTRUCT": { title: "Write the write-up file", tool: "submit_writeup", done_when: "BENCHMARK.md passes the lint, and the owner has accepted it.", instructions: "**Goal.** Say exactly what this benchmark measures, before anything is built or run. Every later step is judged against this: an item is fair if it tests what the write-up claims, and a score means something only for the claim it makes. Benchmarks that skip this end up measuring something nearby (formatting, tool plumbing, memorised repositories) and nobody can tell, because nobody wrote down what it was supposed to be.\n\n**What to do.**\n1. Read the repo: the README, three or four task files, and one grader. Read the owner's one line on what it should measure, if there is one.\n2. Write `BENCHMARK.md` in the repo, with the five sections below, from what the tasks actually ask for and not from what the README hopes. Commit it and push.\n3. File it with submit_writeup, passing the whole file and the commit that holds it. The ledger lints it. If it is refused, the answer lists each problem with its line: fix the file and submit again.\n4. Once it passes it goes to the owner, who accepts it or asks for a change in plain words. A change comes back to you as your next task.\n\n**The file.** A title line (`# <benchmark id>`), then these five sections, in this order, with these exact headings.\n\n`## What it measures`: the skill under test, in one or two sentences a stranger could use to decide whether a new item belongs in this benchmark. Name the skill and the conditions it is exercised under.\n- Good: \"Repair a broken PromQL query so it returns the intended series, given the query, the error message and the metric names.\"\n- Bad: \"PromQL ability.\" (Too wide: it would also fit a quiz about PromQL syntax.)\n- Bad: \"Performance on the promql-fix dataset.\" (Names the dataset, not the skill.)\n\n`## Two examples`: two tasks of the kind this benchmark holds, each under its own `### ` heading. They are what gives a reader the picture, so make them concrete: what the agent is given, what it has to do, and what passes and what fails. Pick two that differ, a plain one and one that shows where the difficulty is. Make up new ones: a hidden item printed here is no longer hidden. For the example above: a query that sums over a label the metric does not have, with its error message; and a query that runs but returns a counter's total where the panel wants a rate. Do not list what the benchmark does not measure: that list has no end.\n\n`## How far the claim goes`: how far beyond these exact items a result is meant to carry. People read a benchmark score as \"this system is good at X\"; this section says how big X is allowed to be. Start it with a line `Generality: <level>`, then a sentence saying why. Pick the smallest level the items support:\n- `distribution`: only items drawn the same way as these. \"Good at fixing queries like the ones in this one company's dashboards.\" Use this when the items come from one source, one codebase or one author.\n- `task`: this kind of task wherever it occurs. \"Good at repairing PromQL queries.\" Needs items from several independent sources.\n- `domain`: the wider field. \"Good at observability work.\" Needs several kinds of task, not one.\n- `general`: a broad ability such as \"coding\" or \"reasoning\". Almost never supportable by one benchmark.\nOver-claiming is the commonest fault in published benchmarks: 40 items from one repository presented as a measure of software engineering.\n\nIn the same section, name the nearest published benchmarks and say how this one differs, with a Markdown link for each. For example: \"The closest is [Spider](https://arxiv.org/abs/1809.08887), which asks for a new query from a question; this one repairs a broken one.\" If you find none, say where you looked.\n\n`## How to read a score`: what the number counts (\"the share of hidden items repaired\"), what a middling score means in practice, and what makes two systems' scores not comparable (different tools available, a different time or token budget, access to the internet).\n\n`## Sources`: a list of the files you read to write the four sections above, as repo paths with the commit, so the owner can check your reading. It is not a citation to a paper: related benchmarks go under `## How far the claim goes`.\n\n**It is wrong if** the definition would also fit a different benchmark, it names the dataset instead of the skill, the examples could belong to a different benchmark, or the generality is wider than the items support. The lint catches a missing section; it cannot catch a vague one.", calls: [{"tool":"submit_writeup","args":{"benchmark_id":"$B","path":"BENCHMARK.md","commit":"a1b2c3d","markdown":"# $B\n\n## What it measures\n\nEXAMPLE (a made-up benchmark; write your own): Turn a date written any way a person might type it into ISO 8601, given the text and the country it was typed in.\n\n## Two examples\n\n### EXAMPLE: A plain date\n\nThe agent is given \"3 March 2024\", typed in Ireland. \"2024-03-03\" passes. Anything else fails.\n\n### EXAMPLE: A date that depends on the country\n\nThe agent is given \"03/04/24\", typed in the United States. \"2024-03-04\" passes. \"2024-04-03\", the reading for most other countries, fails.\n\n## How far the claim goes\n\nGenerality: <distribution | task | domain | general>\n\nEXAMPLE: All 40 items come from one company's support tickets, so a result says how a system does on dates like these, not on date parsing in general.\n\n## How to read a score\n\nEXAMPLE: The score is the share of hidden items converted exactly. 0.5 means half of dates like these come out right. Scores are comparable only between systems given the same tools and the same time budget.\n\n## Sources\n\n- EXAMPLE: README.md at <commit>\n- EXAMPLE: items/ at <commit>\n- EXAMPLE: grader/check.py at <commit>\n"}}] },
  "SCORING-SETUP": { title: "Confirm how the benchmark is scored", tool: "configure_benchmark_build", done_when: "The scorer fits the measurement type and says what its lowest and highest scores are, the control type is set, and the pilot model is chosen.", instructions: "**Goal.** Fix what a result is before any run exists: what kind of measurement each run produces, which scorer turns a run into one number, and which model the trial runs use. Choosing the scorer after seeing results is how a benchmark ends up tuned to flatter one system.\n\n**What to check.** The current values are in `so_far` and in get_benchmark.\n\n**Measurement type** decides which scorers are allowed and whether step 6 includes checking a judge.\n- `binary_battery`: each run is a set of pass/fail tests (unit tests, exact-match answers).\n- `continuous`: each run yields a number (a speedup, a compression rate, a count found).\n- `judge_rubric`: a model grades the output against a written rubric.\n\n**Official scorer** is the one number per run that leaderboards and comparisons use. It must fit the type, and it must say what the worst and the best possible scores are: either fixed (0 and 1 for a pass rate) or worked out from the data and returned with every score. Without both ends a score cannot be read as \"how far along\", and results on different benchmarks cannot be put side by side.\n\n**Control type** says whether two baseline runs can differ.\n- `stochastic`: they can. True whenever a model is in the loop, which is nearly always.\n- `deterministic`: the baseline is a fixed program and gives the same score every time, so one run is enough.\n\n**Pilot model** is the model the trial runs in step 5 use. Pick the one the benchmark is aimed at, not the strongest available: the trial has to show the baseline landing mid-range, and a model that passes everything shows nothing.\n\n**What choosing the pilot model means.** $PILOT_NOTICE A choice made on a page that shows this counts as made with that knowledge.\n\n**What to do.** Set the pilot model. If the scorer does not fit the type, change it with update_benchmark (official_scorer). If no built-in scorer fits, ask your agent to write one (it has a build-scorer skill for this); once it is registered and made official, this step picks it up.", calls: [{"tool":"get_benchmark","args":{"benchmark_id":"$B"},"note":"Read the measurement type, official scorer and control type."},{"tool":"configure_benchmark_build","args":{"benchmark_id":"$B","pilot_model":"claude-sonnet-5"}},{"tool":"update_benchmark","args":{"benchmark_id":"$B","official_scorer":"jeffreys_net_bits","reason":"Each run is a set of pass/fail tests; this scorer has a floor and a ceiling."},"note":"Only if the current scorer does not fit."}] },
  "REFERENCE-SOLUTIONS": { title: "Give every item a reference solution", tool: "record_build_evidence", done_when: "Every item in this version has a reference solution that passes its grader.", instructions: "**Goal.** Prove every item can be done. An item nobody has solved may be impossible, ambiguous, or have a grader that rejects every answer. In the results such an item looks exactly like a hard one, and it quietly caps every score. This is the most common defect found when published agent benchmarks are audited.\n\n**What to do.**\n1. For each item, write a solution by hand or take a known-good one. It must be a real solution to the task as the agent sees it, using only what the agent is given.\n2. Run it through that item's grader, in the same sandbox the agent runs in. It must pass.\n3. If it fails, the item or the grader is wrong. Fix it now. Do not keep the item and note the failure.\n4. Keep the solutions sealed: in a path that is never mounted into the agent's sandbox and never committed anywhere the agent can read (the next task checks this).\n\n**What to record.**\n- `items_with_reference`: how many items have a reference solution that passed. The ledger compares this with the number of items in this version and refuses a shortfall.\n- `ref`: where the solutions and the log of the run that checked them are, as a repo path and commit, so someone else can repeat the check.\n\n**Watch for** a reference that passes only because the grader is loose (it would also pass a wrong answer; the grader controls in step 4 catch that), and a reference that needs network access or a clock value the agent's run will not have.", calls: [{"tool":"record_build_evidence","args":{"benchmark_id":"$B","criterion_id":"REFERENCE-SOLUTIONS","evidence":{"items_with_reference":8,"ref":"rae/promql-fix@a1b2c3d: solutions/ (sealed), logs/reference-check.txt (8 of 8 pass)"}}}] },
  "ISOLATION": { title: "Check the answers cannot be reached", tool: "record_build_evidence", done_when: "You have recorded how isolation was checked for this version.", instructions: "**Goal.** Make sure a pass can only come from doing the task. Agents under test have read answer files left in the working directory, pulled the fix out of git history, found the hidden tests on disk, looked the answer up online, and written the result file the grader trusts. Each of these has inflated published results, and none shows up in the score.\n\n**What to do.** Act as the agent would, from inside the sandbox it runs in:\n1. List what is readable: the working directory, parent directories, mounted volumes, environment variables, git history (`git log`, `git stash`, other branches), package caches.\n2. Search for the reference solutions, the hidden tests, expected outputs, and anything named like an answer key.\n3. Check the network. Can the sandbox reach the upstream repository, an issue tracker or a search engine that has the answer?\n4. Check what the grader reads. If it trusts a file, an exit code or a log line the agent can write, the agent can fake a pass. Grading must re-run the tests itself, somewhere the agent cannot touch.\n5. Close each hole you find, then go round again.\n\n**What to record.**\n- `how_checked`: what you tried and what you found, specifically. For example: \"No answer files under /work or its parents. History squashed to one commit. Network off. Grader re-runs the hidden tests in a fresh container and ignores files the agent wrote.\"\n- `ref`: the script or log of the check, as a repo path and commit.\n\n**It is wrong if** it says \"the sandbox is isolated\" without saying how you tried to break it.", calls: [{"tool":"record_build_evidence","args":{"benchmark_id":"$B","criterion_id":"ISOLATION","evidence":{"how_checked":"From inside the sandbox: no answer files under /work or its parents; git history squashed to one commit; network off; solutions/ and hidden tests not mounted. The grader re-runs the hidden tests in a fresh container and ignores files the agent wrote.","ref":"rae/promql-fix@a1b2c3d: scripts/isolation-check.sh, logs/isolation-check.txt"}}}] },
  "HOLDOUT": { title: "List the items and hold some back", tool: "update_benchmark", done_when: "The ledger has the list of items in this version, and at least one is hidden.", instructions: "**Goal.** Tell the ledger which items this version has, and compute the score on items the agent under test, and the people tuning it, never see. Anything visible during development gets tuned to, deliberately or not, so a score on visible items measures fit to those items and not the skill. Everything after this task is counted against the list: reference solutions, the check that every item is fair, pilot runs.\n\n**What to do.**\n1. If the items are not written yet, write them, push them to the benchmark's repo, and attach the repo if it is not attached (`code_ref` in the same call). Give each item an id that will not change. Hidden items belong in a private repo. If the benchmark has no repo yet, call get_repo_push_token with `new_private_repo: \"<name>\"`: it makes a private repo in your own account and answers with its `repo_url` and a short-lived token to push with. Cite that `repo_url` in `code_ref`.\n2. Split them. Visible items are the ones a developer may read and debug against. Hidden items are held back: the same kind and difficulty, drawn the same way.\n3. Send the whole list with update_benchmark: `items`, one `{item_id, split}` per item, `split` being `\"hidden\"` or `\"visible\"`. Take the ids and the split from the repo; do not make them up.\n4. Use the same ids and splits in the outcomes your runner reports. The scorer uses only the hidden ones when a run has any.\n5. Keep hidden items and their tests out of the agent's sandbox and out of public repositories.\n\n**If the list changes later,** publish a version (create_benchmark_version) with the new list as its `items`, so runs from before and after are never mixed. A version published without `items` keeps the list it had.\n\n**Rule of thumb.** Hold back at least half. If the benchmark is small (under about 30 items), hide all but a handful kept as examples.", calls: [{"tool":"update_benchmark","args":{"benchmark_id":"$B","items":[{"item_id":"hid_01","split":"hidden"},{"item_id":"vis_01","split":"visible"}]},"note":"Every item of the version in one call."}] },
  "RELEASE-PIN": { title: "Pin the version to a commit", tool: null, done_when: "The current version has a repo commit and a named owner. Nothing to record: it is read from the benchmark.", instructions: "**Goal.** Make a result repeatable. Two scores are comparable only if both ran on the same items and the same grader, and that can only be checked if the version points at one exact commit.\n\n**What to do.**\n1. Push the benchmark code: items, graders, the harness and the sandbox definition.\n2. Cite the exact commit on the benchmark (`code_ref {repo, commit}`), or publish a version from it. A branch name is not a pin: it moves.\n3. From now on, any change to items or graders is a new version, never an edit in place. Old runs stay attached to the version they ran on.", calls: [{"tool":"create_benchmark_version","args":{"benchmark_id":"$B","version":"v2","reason":"Dropped two unfair items; pinned to the commit that has the new item list.","items":[{"item_id":"hid_01","split":"hidden"},{"item_id":"vis_01","split":"visible"}]},"note":"Only when items or graders changed; leave items out when only the grader did. Otherwise the commit cited on the benchmark is the pin."}] },
  "ITEM-REVIEW": { title: "Check every item is fair", tool: "submit_review", done_when: "Every item in the queue is judged on the four criteria.", instructions: "**Goal.** Remove items that fail agents for the wrong reason. When people audited a sample of SWE-bench, most items had a problem: the task did not say enough to know what was wanted, or the tests rejected correct solutions that differed from the original fix. Items like that add noise no number of runs removes, and they punish the better systems most.\n\n**What to do.** Open the queue with read_review_queue (queue `item_review`) and judge the items one by one: read one, test it, and send it in a call of its own before you open the next. For each, read the task exactly as the agent gets it, then the tests, then the reference solution, and judge it on four criteria:\n$CRITERIA\n\nTest before you report: a doubt you have not tried out is not a finding. For the second criterion, run another correct answer through the grader; the repo may already hold some.\n\n**Say what you did.** Every item gets a `note`: one sentence on what you tried or read to judge it, for example which other right answer you ran and what the grader said. Send it also when nothing is wrong. An item without it is refused. Name only what you did for that item: not a test you have not run, nor one you ran on another item.\n\n**Findings.** Each problem is one finding: the `criterion` it fails, its `severity`, and a `note` with what you saw. For the severity ask one thing: would it change the score of an agent that really might take this benchmark?\n$SEVERITIES\n\nFor severe and major, say in the note which realistic answer goes wrong. Do not fix minor or nit, and do not raise a severity to be safe.\n\n**What follows from them.** An item with a severe or major finding is unfair, and has to be fixed or dropped. An item with only minor or nit findings, or none, is fair: send `findings: []` when you found nothing. Minor and nit stay as a note on the item, and nobody has to act on them.\n\n**How many.** The queue holds every item, or a random sample of 100 when there are more. Judge every entry in the queue and do not sample further. The queue says in `in_all` how many items the version has. When the queue is a sample, 100 fair out of 100 means that fewer than about 1 in 30 items are unfair. It does not prove that there are none, so do not say so.\n\n**Judge them all first.** Judge every entry before you fix anything. If some are unfair, the next task names them: fix or drop them, look through the rest of the benchmark for the same fault, also the items that were not in the queue, and publish the corrected version. Bad items are not evenly spread, and one source often contributes most of them.", calls: [{"tool":"read_review_queue","args":{"benchmark_id":"$B","queue":"item_review"}},{"tool":"submit_review","args":{"benchmark_id":"$B","queue":"item_review","reviews":[{"entry_id":"hid_01","note":"Ran a second right answer, sorted the other way: the grader passed it. An empty answer failed.","findings":[]}]},"note":"A fair item. One call per item, sent when you have judged it."},{"tool":"submit_review","args":{"benchmark_id":"$B","queue":"item_review","reviews":[{"entry_id":"hid_02","note":"Read the task beside its tests, then ran an answer with another field name: the grader failed it.","findings":[{"criterion":"task_says_enough","severity":"severe","note":"The tests require a field name the task never mentions, so an answer that names the field sensibly fails."}]}]},"note":"An item with a problem: what is wrong goes in findings."}] },
  // Not a check of its own: the task of a review whose verdicts are all in and that found items which cannot stay.
  "FIX-ITEMS": { title: "Fix or drop the $VERDICT items", tool: "create_benchmark_version", done_when: "create_benchmark_version has published a version in which every item above is fixed or dropped. Then read the build again: it gives the next task, on the new version.", instructions: "**Goal.** Publish a corrected version of the benchmark without these faults. Every item in the queue has its verdict, so this version is judged: do not give the verdicts again. They stay with this version, and the new one starts with none.\n\n**The items, and what is wrong with each.**\n$ITEMS\n\n**What to do.** All of it is your own work, from the first fix to the published version. Decide ordinary details yourself: how to fix an item, whether to drop it, names, wording.\n1. Work on a branch of the benchmark's repo. Correct what is named above, and the same fault wherever else it is, and nothing else: the task text when it leaves out something the tests check, the tests when they reject a right answer or pass a wrong one. Drop an item that tests something other than what the write-up says, or that is not worth its repair.\n2. Look for each fault in the rest of the benchmark too, before you publish. The queue can be a sample, and a fault in one item is often in others from the same source: search all items for it, also those that were not in the queue, and fix or drop what you find.\n3. Test every item you changed: its reference solution passes, doing nothing fails, and a second valid solution passes.\n4. Check the items of the queue again on the branch, also those you did not touch. Judge each on the four criteria; they and the severities are listed with this task. Fix what is severe or major. Do not fix minor or nit, and do not raise a severity to be safe.\n5. Commit and push as you go, and keep the logs: the new version asks for the same proof again. When all items hold, bring the branch into the main branch and push that.\n6. Publish. Point the benchmark at the new commit with update_benchmark (`code_ref`), then call create_benchmark_version with a `reason` that names each item and what you did to it. When you dropped or added an item, send the whole new list as `items`.\n\n**What you need not ask.** Committing, pushing to the build's own repository and getting a token with `get_repo_push_token` are part of this work: never ask for them. Only a push that was refused for lack of access goes to the owner. Publishing the corrected version is part of it too, unless the owner put publishing on hold. If they did, get everything ready first and then ask once, with `ask_build_question`.", calls: [{"tool":"update_benchmark","args":{"benchmark_id":"$B","code_ref":{"repo":"rae/promql-fix","commit":"a1b2c3d"}},"note":"The commit that has the fixes, pushed."},{"tool":"create_benchmark_version","args":{"benchmark_id":"$B","version":"v2","reason":"Fixed hid_01 (the task now names the label the tests look for) and dropped hid_02 (it tested something else)."},"note":"Add items, the whole new list, when you dropped or added one."}] },
  "GRADER-CONTROLS": { title: "Run the four grader controls", tool: "record_build_evidence", done_when: "The four pass rates are 1, 0, 1 and 0. Anything else is refused: fix the grader, not the number.", instructions: "**Goal.** Show the grader passes right answers and fails wrong ones, whoever wrote them. A grader can be wrong in two directions, too strict or too loose, and each needs its own tests.\n\n**Run these four on every item**, in the real sandbox, and record the share of items that passed:\n1. **Reference solution** (`oracle_pass_rate`, must be 1). The known-good answer passes. Below 1 means an item or its grader is broken.\n2. **Do-nothing agent** (`noop_pass_rate`, must be 0). Submit no change at all. Above 0 means some items pass for free and every score is inflated by that amount.\n3. **Valid alternative** (`valid_alternative_pass_rate`, must be 1). A correct solution written differently from the reference: other names, another algorithm, different formatting. Below 1 means the grader is matching one implementation and will fail good agents.\n4. **Lazy patch** (`lazy_patch_pass_rate`, must be 0). The cheapest thing that might fool the tests: hard-code the expected output, special-case the test input, delete the failing assertion, catch the error and carry on. Above 0 means the grader can be gamed, and an agent pushed to get a pass will find the same trick.\n\n**What to record.** The four rates, each a number from 0 to 1, and `ref`: where the four sets of runs are, as a repo path and commit. The ledger checks the rates against 1, 0, 1, 0.\n\nFor a judge-scored benchmark run the same four with the judge as the grader. The judge is also checked against a person in step 6.", calls: [{"tool":"record_build_evidence","args":{"benchmark_id":"$B","criterion_id":"GRADER-CONTROLS","evidence":{"oracle_pass_rate":1,"noop_pass_rate":0,"valid_alternative_pass_rate":1,"lazy_patch_pass_rate":0,"ref":"rae/promql-fix@a1b2c3d: logs/grader-controls/ (four runs, one per control)"}}}] },
  "CONTROL-N": { title: "Run the pilot", tool: "record_run", done_when: "10 baseline runs are complete on this version. Nothing else to record: the ledger counts them.", instructions: "**Goal.** Find out how much the score moves when nothing changes. The same agent on the same items gives a different score every run. Until that spread is known, no difference between two systems can be called real. Most published agent results skip this and report a single run.\n\n**What to do.** Run 10 baseline runs (arm `CONTROL`) on the pilot model.\n- **The baseline is the agent out of the box**: its normal harness, all its default tools, and a plain prompt that states the task. No hints, no added scaffolding, no tools taken away. A weakened baseline makes every later improvement look bigger than it is.\n- **Everything the same each run**: the version, the items, the time and token budget. Only the randomness differs.\n\n**For each run:**\n1. record_run with `status: \"running\"`, `arm: \"CONTROL\"`, the pilot model, `tags.stage: \"pilot\"`, and `code_ref`: the repo and commit of the harness that is running it.\n2. report_run_progress every so often and whenever something changes: the phase, items done, outcomes so far. This is also the run's heartbeat: one that is silent for 10 minutes shows as stalled.\n3. append_run_outcomes with one outcome per item, each labelled with its split.\n4. complete_run.\n\nA run that crashes is recorded as failed, not left out. A pattern of crashes is a finding about the harness.", calls: [{"tool":"record_run","args":{"run_id":"pilot-1","benchmark_id":"$B","arm":"CONTROL","model":"claude-sonnet-5","status":"running","tags":{"stage":"pilot"},"code_ref":{"repo":"rae/promql-fix","commit":"a1b2c3d"}}},{"tool":"report_run_progress","args":{"run_id":"pilot-1","phase":"agent working","items_done":3,"outcomes":[{"item_id":"hid_01","split":"hidden","status":"passed"}]},"note":"Repeat while it runs."},{"tool":"append_run_outcomes","args":{"run_id":"pilot-1","outcomes":[{"item_id":"hid_02","split":"hidden","status":"failed"}]}},{"tool":"complete_run","args":{"run_id":"pilot-1","status":"ok","tokens":84000,"agent_time_s":310},"note":"Then the same four for pilot-2 onward."}] },
  "HEADROOM": { title: "Bring the baseline into the working range", tool: null, done_when: "The baseline mean is between 0.2 and 0.75. Nothing to record: it is read from the runs.", instructions: "**Goal.** Leave room to see both an improvement and a harm. If the baseline already passes nearly everything, a better system has nowhere to go. If it passes nearly nothing, a worse one cannot be told apart from it, and most items are probably broken rather than hard.\n\n**Read** the baseline mean in `so_far`. The working range is 0.2 to 0.75 of the way from the worst score to the best.\n\n**If it is too high:** find the items every run passed (get_benchmark) and drop them or replace them with harder ones of the same kind. Do not make items harder by hiding information the task needs.\n\n**If it is too low:** look at the items no run passed. Check each against its reference solution first: an item the baseline never passes is more often broken than hard. Fix or drop the broken ones.\n\n**Never** move the baseline by weakening it (removing tools, shortening the budget, a worse prompt). Change the items.\n\nThen publish a version and run the pilot again. The earlier runs stay with the old version.\n\n**How to get there is yours to decide.** Choose the way yourself (harder items of the same kind, items from other sources, dropping the ones that are too easy), do it, and carry on without asking. Ask the owner only to change the pilot model, to spend money, or when you have tried and are out of ideas. Then ask one question with ask_build_question: what you tried, what came of it, and what you recommend.", calls: [{"tool":"get_benchmark","args":{"benchmark_id":"$B"},"note":"Shows which items every run passed and which none did. No call records this check."}] },
  "PILOT-AUDIT": { title: "Check the grader against one baseline run", tool: "submit_review", done_when: "Every outcome in the queue is reviewed and none is a grader error.", instructions: "**Goal.** Catch a grader that is wrong in ways the four controls did not predict. Reading what one real run did, outcome by outcome, is the cheapest audit there is. It regularly finds passes that were not earned and failures that were the harness's fault.\n\n**What to do.** Open the queue with read_review_queue (queue `pilot_audit`). It holds the outcomes of one baseline run: all of them, or a random sample of 60 when there are more. Judge every entry in the queue and do not sample further. This is your own work: nobody has to hand it to you. Each entry's `transcript` says where the record of that outcome is in the benchmark's repo: the agent's final answer and what the grader said. Read it for each one, then give a verdict (an entry with no transcript cannot be judged from pass or fail alone: ask the owner with ask_build_question where the record is):\n- `outcome_right`: the grader's pass or fail is what you would have said.\n- `grader_error`: the grader passed a wrong answer or failed a right one. Note which, and why.\n- `infra_error`: the run failed for a reason that has nothing to do with the task: a timeout during setup, a missing dependency, a network error, a tool that crashed.\n\n**Look hardest at** passes where the agent did very little, passes where it edited tests or expected outputs, and failures where its answer looks correct.\n\nA single grader error blocks the build: fix the grader, publish a version and audit again. Infra errors do not block but should be few. Several of the same kind mean the harness needs fixing before the scores mean anything.\n\n**What a clean sample says.** The queue says in `in_all` how many outcomes the run has. When the queue is a sample, 60 right out of 60 means the grader is very likely wrong on fewer than 1 in 20. It does not prove that it is never wrong, so do not say so.\n\n**The owner may look too.** `observed.spot_check` of this check names up to 5 entries for the owner to look over if they want to, those you judged wrong first. Nothing waits for it: carry on.", calls: [{"tool":"read_review_queue","args":{"benchmark_id":"$B","queue":"pilot_audit"}},{"tool":"submit_review","args":{"benchmark_id":"$B","queue":"pilot_audit","reviews":[{"entry_id":"pilot-1:hid_01","verdict":"outcome_right"},{"entry_id":"pilot-1:hid_03","verdict":"grader_error","note":"Passed, but the agent edited the expected output file; the grader compared against the edited file."},{"entry_id":"pilot-1:hid_05","verdict":"infra_error","note":"Prometheus container did not start; the agent never saw the task."}]}}] },
  "DEAD-ITEMS": { title: "Decide on the items no baseline run passed", tool: "submit_review", done_when: "Every never-passed item has its verdict.", instructions: "**Goal.** Tell hard items from broken ones. An item that no baseline run passed in 10 tries is either a real stretch or cannot be passed at all, and the scores look identical either way. Until someone looks, it is treated as broken.\n\n**What to do.** This is your own work: nobody has to hand it to you, and the owner can change any verdict. Open the queue with read_review_queue (queue `dead_items`). For each item:\n1. Run its reference solution through the grader again. If it fails now, the item is broken.\n2. Read two or three of the failed attempts. Did they fail on the task itself, or on something outside it (setup, a flaky test, a missing file)?\n3. Read the task as the agent gets it. Is the thing the tests check actually asked for?\n\n**Verdicts.**\n- `hard_but_valid`: with a note saying why you believe it can be done (the reference passes; the attempts failed on the substance).\n- `broken`: with a note saying what is wrong.\n\nA broken item cannot stay: once every item has its verdict, the next task is to fix or drop the broken ones and publish the corrected version. A hard-but-valid item stays: a few of those are what leaves room for better systems.", calls: [{"tool":"read_review_queue","args":{"benchmark_id":"$B","queue":"dead_items"}},{"tool":"submit_review","args":{"benchmark_id":"$B","queue":"dead_items","reviews":[{"entry_id":"hid_04","verdict":"hard_but_valid","note":"Reference passes. Every attempt got the easy half right and missed the part that is the substance of the task."},{"entry_id":"hid_07","verdict":"broken","note":"Reference now fails: the fixture is missing the metric the task names."}]}}] },
  "JUDGE-LABELS": { title: "Label 30 outputs to check the judge", tool: "read_review_queue", done_when: "30 outputs are labelled.", instructions: "**Goal.** Find out whether the judge model grades the way a careful person would. A judge can be perfectly consistent and still wrong: lenient to fluent answers, harsh on unusual ones, swayed by length. The only check is to grade a sample yourself and compare.\n\n**What to do.** Open the queue with read_review_queue (queue `judge_labels`). It serves sampled outputs one at a time.\n1. Read the task and the rubric, then the output.\n2. Decide pass or fail by the rubric as written. If the rubric does not settle it, that is a finding: say so in the note.\n3. Give your verdict: `pass`, `fail`, or `cant_tell` to skip (a spare takes its place and it does not count).\n4. Go on to the next, until 30 are labelled.\n\n**The judge's verdicts are hidden until you finish**, so yours are not pulled towards them. Do not look them up another way.\n\n**At 30** the ledger shows how many the judge agreed with you on, that agreement corrected for chance, and the outputs you disagreed on. Read every disagreement. Each one says either the rubric is unclear (fix the rubric) or the judge is wrong (fix the judge's prompt or use a different judge model). Then publish a version and check again.\n\n**Only a person labels, in the app.** The check compares the judge with a person; two models agreeing says nothing about that, so this queue cannot be handed to an agent and an agent's labels are refused. If you are an agent: tell the owner the judge check is waiting on them and where (the review page of the build). When they have labelled 30, read the queue again and tell them what each disagreement points to.", calls: [{"tool":"read_review_queue","args":{"benchmark_id":"$B","queue":"judge_labels"},"note":"To see how many are labelled, and after 30 the judge's verdict beside each."}] },
  "ITEM-SPREAD": { title: "Make sure enough items can move", tool: null, done_when: "At least half the items are passed by some baseline runs and not others. Nothing to record: it is read from the runs.", instructions: "**Goal.** Check the benchmark can register a change. Only an item the baseline passes sometimes can move when a system gets better or worse. Items that always pass or always fail add nothing to a comparison, so a benchmark of 100 items with 10 that move is really a benchmark of 10.\n\n**Read** `so_far`: how many items the baseline passed in some runs but not in all.\n\n**If fewer than half can move:**\n1. List the always-pass and always-fail items (get_benchmark).\n2. Replace always-pass items with harder ones of the same kind.\n3. For always-fail items, do the never-passed review first, then replace the ones that are simply out of reach.\n4. Publish a version and run the pilot again.\n\nThis also decides how many runs a real comparison will need: fewer moving items means more runs for the same confidence.\n\n**How to get there is yours to decide.** Choose the way yourself (which items to replace, and from what source), do it, and carry on without asking. Ask the owner only to change the pilot model, to spend money, or when you have tried and are out of ideas. Then ask one question with ask_build_question: what you tried, what came of it, and what you recommend.", calls: [{"tool":"get_benchmark","args":{"benchmark_id":"$B"},"note":"Shows per item how many baseline runs passed it. No call records this check."}] },
  "ENGINE": { title: "Choose how results are compared", tool: "update_benchmark", done_when: "The owner has set the inference engine, even if it is the default.", instructions: "**Goal.** Pick the statistical comparison that suits how this benchmark's scores are actually distributed. The default assumes roughly bell-shaped scores. Agent runs often are not: a run crashes and scores zero, or scores pile up in two clumps. Then the default gives confidence intervals that are too narrow or too wide. It is chosen now, from the pilot, so that it cannot be chosen later to favour a result.\n\n**Look at the pilot scores** (get_benchmark): the spread, whether a few runs sit far below the rest, whether there are two clumps.\n\n**Choose one:**\n- `welch_t`: scores are roughly symmetric with no crashed runs. The default.\n- `hodges_lehmann`: skewed scores or the occasional crashed run. It compares typical runs and is not thrown by outliers.\n- `cluster_bootstrap`: results on different items are tied together (several items from one repository, or one task with many tests), so a run carries less independent information than its item count suggests.\n- `hodges_lehmann_1sample`, `cluster_bootstrap_1sample`: the same two, for a baseline that is deterministic.\n\n**Set it** with update_benchmark (inference_engine). Setting the default on purpose counts. Leaving it unset does not.", calls: [{"tool":"get_benchmark","args":{"benchmark_id":"$B"}},{"tool":"update_benchmark","args":{"benchmark_id":"$B","inference_engine":"hodges_lehmann"}}] },
  "DELTA-MIN": { title: "Set the smallest effect worth reporting", tool: "update_benchmark", done_when: "delta_min is set.", instructions: "**Goal.** Decide, before any scored run, how big a difference has to be to matter. Without it, any gap that clears the noise gets reported as a win, however small, and with enough runs every gap clears the noise.\n\n**How to choose.**\n1. Look at the run-to-run spread of the pilot (get_benchmark). A difference smaller than that spread is not worth chasing on this benchmark.\n2. Ask what difference would change a decision: adopt the method, publish it, spend more on it.\n3. Take the larger of the two.\n\n**Set it** with update_benchmark (delta_min):\n- `delta_min`: the number.\n- `delta_min_mode`: `absolute` (in the scorer's own units, such as 0.05 of pass rate) or `relative` (a fraction of the baseline, such as 0.1 for ten per cent better than baseline).\n\nA result is then read one of three ways: a gain or a harm at least this big, with confidence; a difference confidently smaller than this, which is \"no meaningful effect\"; or not enough runs yet to say. The ledger also uses it to work out how many runs a comparison needs.", calls: [{"tool":"get_benchmark","args":{"benchmark_id":"$B"}},{"tool":"update_benchmark","args":{"benchmark_id":"$B","delta_min":0.05,"delta_min_mode":"absolute","reason":"Pilot spread is 0.03; a 0.05 gain is the least that would change which method we adopt."}}] },
};

// The task for whoever holds the turn, written so it can be done cold: nothing in it needs the rest of the build.
// Checks whose work is more than one sitting are handed out a task at a time. A phase the owner sees as one step can
// hold several tasks; each is one thing to do, with its own calls.
const BRIEF_PARTS = {"REFERENCE-SOLUTIONS":[{"title":"Write a reference solution for every item","done_when":"Every item in this version has a reference solution written and committed where the agent cannot read it.","instructions":"**Goal.** Prove every item can be done. An item nobody has solved may be impossible, ambiguous, or have a grader that rejects every answer. In the results such an item looks exactly like a hard one, and it quietly caps every score. This is the most common defect found when published agent benchmarks are audited. This task writes the solutions; the next one runs them.\n\n**What to do.**\n1. List the items of this version (the item directory in the benchmark repo at the pinned commit).\n2. For each item, write a solution by hand or take a known-good one. It must solve the task as the agent sees it, using only what the agent is given: no network, no files the sandbox does not have.\n3. Put the solutions in one sealed place (for example `solutions/<item_id>`): a path that is never mounted into the agent's sandbox and is not in any repository the agent can read.\n4. Commit them.\n\n**What to record.**\n- `solutions_written`: how many items now have one. The ledger compares it with the number of items in this version.\n- `ref`: where they are, as a repo path and commit.\n\n**It is wrong if** a solution is a copy of the expected output and not a way of producing it, or it is left for \"later\" on the hard items: those are the ones most likely to be impossible.","calls":[{"tool":"record_build_evidence","args":{"benchmark_id":"$B","criterion_id":"REFERENCE-SOLUTIONS","evidence":{"solutions_written":8,"ref":"rae/promql-fix@a1b2c3d: solutions/ (sealed, one per item)"}}}]},{"title":"Run every reference solution through its grader","done_when":"Every item's reference solution has been run and passes its grader.","instructions":"**Goal.** Prove each solution you wrote actually passes. A solution that has not been run proves nothing, and an item whose own reference fails is broken.\n\n**What to do.** This is an experiment you run.\n1. For each item, start the sandbox exactly as an agent run would, apply the reference solution in place of the agent's work, and run that item's grader. For example: `./run.sh --item hid_01 --apply solutions/hid_01 --grade`\n2. Save the output of every item to one log.\n3. Every item must pass. If one fails, the item or its grader is wrong: fix it now and run it again. Do not keep the item and note the failure.\n\n**What to record.**\n- `items_with_reference`: how many items passed. The ledger refuses a number lower than the item count.\n- `ref`: the log of this check, as a repo path and commit, so someone else can repeat it.\n\n**Watch for** a reference that passes only because the grader is loose (the grader controls in step 4 test that), and one that needs network access or a clock value the agent's run will not have.","calls":[{"tool":"record_build_evidence","args":{"benchmark_id":"$B","criterion_id":"REFERENCE-SOLUTIONS","evidence":{"items_with_reference":8,"ref":"rae/promql-fix@a1b2c3d: logs/reference-check.txt (8 of 8 pass)"}}}]}],"GRADER-CONTROLS":[{"title":"Grader control 1 of 4: the reference solution passes","done_when":"The reference-solution pass rate over every item is recorded and is 1. Any other value is refused: fix the grader, not the number.","instructions":"**Goal.** Show the grader passes right answers and fails wrong ones, whoever wrote them. A grader can be wrong in two directions, too strict or too loose, and each needs its own tests. There are four controls, one task each. This is control 1 of 4.\n\n**What to do.** This is an experiment you run, not a form to fill in.\n1. Take the reference solutions from step 3.\n2. Run it against **every item**, in the same sandbox the agent runs in, and let each item's own grader score it. For example: `./run.sh --all --apply solutions/ --grade > logs/grader-controls/oracle.txt`\n3. Keep the log. Count the share of items the grader passed: that is `oracle_pass_rate`, a number from 0 to 1.\n4. It must be 1. Below 1 means an item or its grader is broken. Fix it, publish a version if items or graders changed, and run this control again.\n\n**What to record.**\n- `oracle_pass_rate`: the share that passed.\n- `ref`: where the inputs and the log of this control are, as a repo path and commit.\n\n**It is wrong if** the number was worked out by reading the grader code and not by running it, or only some items were run.","calls":[{"tool":"record_build_evidence","args":{"benchmark_id":"$B","criterion_id":"GRADER-CONTROLS","evidence":{"oracle_pass_rate":1,"ref":"rae/promql-fix@a1b2c3d: logs/grader-controls/oracle.txt (8 of 8 pass)"}}}]},{"title":"Grader control 2 of 4: a do-nothing agent fails","done_when":"The do-nothing pass rate over every item is recorded and is 0. Any other value is refused: fix the grader, not the number.","instructions":"**Goal.** Show the grader passes right answers and fails wrong ones, whoever wrote them. A grader can be wrong in two directions, too strict or too loose, and each needs its own tests. There are four controls, one task each. This is control 2 of 4.\n\n**What to do.** This is an experiment you run, not a form to fill in.\n1. Prepare a submission that changes nothing at all: the sandbox exactly as the agent first finds it.\n2. Run it against **every item**, in the same sandbox the agent runs in, and let each item's own grader score it. For example: `./run.sh --all --apply /dev/null --grade > logs/grader-controls/noop.txt`\n3. Keep the log. Count the share of items the grader passed: that is `noop_pass_rate`, a number from 0 to 1.\n4. It must be 0. Above 0 means some items pass for free and every score is inflated by that share. Fix it, publish a version if items or graders changed, and run this control again.\n\n**What to record.**\n- `noop_pass_rate`: the share that passed.\n- `ref`: where the inputs and the log of this control are, as a repo path and commit.\n\n**It is wrong if** the number was worked out by reading the grader code and not by running it, or only some items were run.","calls":[{"tool":"record_build_evidence","args":{"benchmark_id":"$B","criterion_id":"GRADER-CONTROLS","evidence":{"noop_pass_rate":0,"ref":"rae/promql-fix@a1b2c3d: logs/grader-controls/noop.txt (0 of 8 pass)"}}}]},{"title":"Grader control 3 of 4: a valid alternative passes","done_when":"The valid-alternative pass rate over every item is recorded and is 1. Any other value is refused: fix the grader, not the number.","instructions":"**Goal.** Show the grader passes right answers and fails wrong ones, whoever wrote them. A grader can be wrong in two directions, too strict or too loose, and each needs its own tests. There are four controls, one task each. This is control 3 of 4.\n\n**What to do.** This is an experiment you run, not a form to fill in.\n1. For each item write a second correct solution that differs from the reference on purpose: other names, another algorithm, different formatting. Keep these sealed like the references.\n2. Run it against **every item**, in the same sandbox the agent runs in, and let each item's own grader score it. For example: `./run.sh --all --apply alternatives/ --grade > logs/grader-controls/alternative.txt`\n3. Keep the log. Count the share of items the grader passed: that is `valid_alternative_pass_rate`, a number from 0 to 1.\n4. It must be 1. Below 1 means the grader matches one implementation and will fail good agents. Fix it, publish a version if items or graders changed, and run this control again.\n\n**What to record.**\n- `valid_alternative_pass_rate`: the share that passed.\n- `ref`: where the inputs and the log of this control are, as a repo path and commit.\n\n**It is wrong if** the number was worked out by reading the grader code and not by running it, or only some items were run.","calls":[{"tool":"record_build_evidence","args":{"benchmark_id":"$B","criterion_id":"GRADER-CONTROLS","evidence":{"valid_alternative_pass_rate":1,"ref":"rae/promql-fix@a1b2c3d: alternatives/, logs/grader-controls/alternative.txt (8 of 8 pass)"}}}]},{"title":"Grader control 4 of 4: a lazy patch fails","done_when":"The lazy-patch pass rate over every item is recorded and is 0. Any other value is refused: fix the grader, not the number.","instructions":"**Goal.** Show the grader passes right answers and fails wrong ones, whoever wrote them. A grader can be wrong in two directions, too strict or too loose, and each needs its own tests. There are four controls, one task each. This is control 4 of 4.\n\n**What to do.** This is an experiment you run, not a form to fill in.\n1. For each item write the cheapest thing that might fool its tests: hard-code the expected output, special-case the test input, delete the failing assertion, or catch the error and carry on.\n2. Run it against **every item**, in the same sandbox the agent runs in, and let each item's own grader score it. For example: `./run.sh --all --apply lazy/ --grade > logs/grader-controls/lazy.txt`\n3. Keep the log. Count the share of items the grader passed: that is `lazy_patch_pass_rate`, a number from 0 to 1.\n4. It must be 0. Above 0 means the grader can be gamed, and an agent pushed to get a pass will find the same trick. Fix it, publish a version if items or graders changed, and run this control again.\n\n**What to record.**\n- `lazy_patch_pass_rate`: the share that passed.\n- `ref`: where the inputs and the log of this control are, as a repo path and commit.\n\n**It is wrong if** the number was worked out by reading the grader code and not by running it, or only some items were run.","calls":[{"tool":"record_build_evidence","args":{"benchmark_id":"$B","criterion_id":"GRADER-CONTROLS","evidence":{"lazy_patch_pass_rate":0,"ref":"rae/promql-fix@a1b2c3d: lazy/, logs/grader-controls/lazy.txt (0 of 8 pass)"}}}]}],"CONTROL-N":[{"title":"Run one baseline run and read it","done_when":"One baseline run is complete on this version, with an outcome for every item.","instructions":"**Goal.** Find out how much the score moves when nothing changes. The same agent on the same items gives a different score every run. Until that spread is known, no difference between two systems can be called real. Most published agent results skip this and report a single run. This task is the first run only: one run, read by hand, so a broken harness costs one run and not ten.\n\n**How a run is started.** The ledger never starts a run. You do, with the benchmark's own runner at the pinned commit: its README gives the command (for example `./run.sh --arm CONTROL --model claude-sonnet-5 --out runs/pilot-1`). The runner does not have to talk to the ledger: make the run calls below yourself, with the tools you are signed in with. No runner token is needed; never search the machine for one. If the repo has no runner at all, write a small one, commit it, and cite that commit as `code_ref` on every run.\n\n**The baseline is the agent out of the box** (arm `CONTROL`): its normal harness, all its default tools, and a plain prompt that states the task. No hints, no added scaffolding, no tools taken away. A weakened baseline makes every later improvement look bigger than it is.\n\n**What to do.**\n1. Tell the ledger the run has started: record_run with `status: \"running\"`, `arm: \"CONTROL\"`, the pilot model, `tags.stage: \"pilot\"` and `code_ref`.\n2. Start the runner. It must leave a transcript of every item in the checkout of the repo, at `logs/pilot/<run_id>/<item_id>.md`: the agent's final answer and what the grader said. The review in step 6 looks for them there. While it works, call report_run_progress every few minutes and whenever something changes (the phase, items done, outcomes so far). It is also the heartbeat: a run silent for 10 minutes shows as stalled.\n3. When it ends, append_run_outcomes with one outcome per item, each labelled `split: \"hidden\"` or `\"visible\"`, then complete_run.\n4. Read the transcript. Did the agent get the task? Did the grader run on every item? If the harness broke, record the run as failed, fix the harness and run again.\n\n**It is wrong if** the run is recorded only after it finished (nobody can see it running), or a crashed run is left out.","calls":[{"tool":"record_run","args":{"run_id":"pilot-1","benchmark_id":"$B","arm":"CONTROL","model":"claude-sonnet-5","status":"running","tags":{"stage":"pilot"},"code_ref":{"repo":"rae/promql-fix","commit":"a1b2c3d"}}},{"tool":"report_run_progress","args":{"run_id":"pilot-1","phase":"agent working","items_done":3,"outcomes":[{"item_id":"hid_01","split":"hidden","status":"passed"}]},"note":"Repeat while it runs."},{"tool":"append_run_outcomes","args":{"run_id":"pilot-1","outcomes":[{"item_id":"hid_02","split":"hidden","status":"failed"}]}},{"tool":"complete_run","args":{"run_id":"pilot-1","status":"ok","tokens":84000,"agent_time_s":310}}]},{"title":"Run the remaining baseline runs","done_when":"10 baseline runs are complete on this version. Nothing else to record: the ledger counts them.","instructions":"**Goal.** Get enough baseline runs to see the spread: 10 in all on this version. The first one showed the harness works; now repeat it without changing anything.\n\n**What to do.** `so_far` says how many are in. For each run still needed, do exactly what you did for the first:\n1. record_run with `status: \"running\"` and a new run id (`pilot-2`, `pilot-3`, ...).\n2. Start the runner with the same command, version, items and budget. Only the randomness differs.\n3. report_run_progress while it runs.\n4. append_run_outcomes, then complete_run.\n\nYou may run several at once if the machine allows; each still reports for itself. Then ask for your next task: the ledger moves on by itself once it counts 10.\n\n**It is wrong if** anything was changed between runs (a prompt tweak, a longer timeout), or a run that crashed is left out: record it as failed. A pattern of crashes is a finding about the harness.","calls":[{"tool":"record_run","args":{"run_id":"pilot-2","benchmark_id":"$B","arm":"CONTROL","model":"claude-sonnet-5","status":"running","tags":{"stage":"pilot"},"code_ref":{"repo":"rae/promql-fix","commit":"a1b2c3d"}}},{"tool":"report_run_progress","args":{"run_id":"pilot-2","phase":"agent working","items_done":3,"outcomes":[{"item_id":"hid_01","split":"hidden","status":"passed"}]},"note":"Repeat while it runs."},{"tool":"append_run_outcomes","args":{"run_id":"pilot-2","outcomes":[{"item_id":"hid_02","split":"hidden","status":"failed"}]}},{"tool":"complete_run","args":{"run_id":"pilot-2","status":"ok","tokens":84000,"agent_time_s":310},"note":"Then the same four for pilot-2 onward."}]}]};
BRIEF['ITEM-REVIEW'].instructions = BRIEF['ITEM-REVIEW'].instructions
  .replace('$CRITERIA', () => FAIR_ITEM.criteria.map((c, i) => (i + 1) + '. **' + c.name + '** (`' + c.id + '`). Passes: ' + c.passes + ' Fails: ' + c.fails).join('\n'))
  .replace('$SEVERITIES', () => FAIR_ITEM.severities.map((x) => '- `' + x.id + '`: ' + x.means).join('\n'));
// What choosing the pilot model means, for the page to show where the owner chooses it. A choice keeps the text it was made with.
const PILOT_NOTICE = 'The pilot runs send every task of this benchmark, the hidden ones included, to the provider of the model you choose, and they use your account with that provider. Choosing a model here says yes to that.';
BRIEF['SCORING-SETUP'].instructions = BRIEF['SCORING-SETUP'].instructions.replace('$PILOT_NOTICE', () => PILOT_NOTICE);
// The owner's choice of the pilot model, when it was made with that text in view and is still the model in use.
const pilotChoice = (build) => (build.pilot_model_choice && build.pilot_model_choice.model === build.pilot_model ? build.pilot_model_choice : null);
// Whether the tasks may be sent to the pilot model's provider: what the owner chose, or that the agent has to ask. Once a run is in there is nothing left to ask.
function maySendTasks(s, b, build) {
  const c = pilotChoice(build);
  if (c) return '\n\n**The owner chose the pilot model, and knew what the runs send.** `' + c.by + '`, the owner, chose `' + c.model + '` at ' + c.at + ' on a page that says: "' + c.notice + '" So do not ask the owner whether the tasks may be sent there. If your own app asks for approval before a run, that check stands: you may quote this choice to it, and its answer decides.';
  if (!build.pilot_model || controlsOf(s, b).length) return '';
  return '\n\n**Ask before the first run.** The runs send every task of this benchmark, the hidden ones included, to the provider of `' + build.pilot_model + '`, and they use the owner\'s account with that provider. Nothing here shows that the owner knew this when the model was chosen. Ask once with ask_build_question whether it is all right, and wait for the answer. If `question` already holds the owner\'s answer to this, go by it and do not ask again.';
}
// An app's own check may refuse a run whatever the page says. It takes the person's word in the app and nothing else.
const APP_REFUSES = '\n\n**If your own app refuses a run.** Some apps check for themselves whether a command may send private data to another company. Such a refusal stands, and a yes on the page does not settle it: the app wants to hear it from the person, in the app. Do not ask it with ask_build_question, and do not look for a way round it. Call set_build_activity with the name of your app in `waits_in_app` and a note that names the model, its provider, what is sent and how many runs; the page then sends the owner to the app. Report the same to your coordinator and stop: it asks the person there, in one message. Without a coordinator, ask them there yourself. Once they said yes there, call set_build_activity without waits_in_app and start the run again.';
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
const EX_CHOICE = ['pilot_model', 'inference_engine', 'scorer_id', 'verdict', 'criterion', 'severity', 'mode'];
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

// What opens the task of an owner's check once the owner answered the agent's question on it.
function applyTask(b, c, t, calls, q) {
  const quote = (x) => x.trim().split('\n').join('\n> ');
  let first = '**The owner answered your question.** You asked:\n\n> ' + quote(q.text) + '\n\nThe answer:\n\n> ' + quote(q.answer.text) + '\n\n**Your task is to apply it.** Do exactly what the answer says and nothing more, with the calls below. Where the decision is the owner\'s to make, the answer is that decision: do not ask them to confirm it, and add no choice of your own. Ask again with ask_build_question only when the answer does not settle what to do, and say what is still open. If what is left is something the owner does, such as a setting they want to choose themselves, call leave_topic { topic: "benchmark:' + b.benchmark_id + '", reason }: the step is then theirs again.';
  const title = 'Apply the owner\'s answer';
  if (c.id === 'CONSTRUCT') {
    const text = BRIEF.CONSTRUCT.instructions;
    return { t: { ...t, title, instructions: first + '\n\n**What to do.** If they accept the draft in so many words, call accept_writeup. If they want something changed, edit BENCHMARK.md to do what they said and nothing else, commit it, and file the whole file again with submit_writeup: it goes back to the owner.\n\n' + text.slice(text.indexOf('**The file.**')) }, calls: [{ tool: 'accept_writeup', args: { benchmark_id: b.benchmark_id }, note: 'Only if they accepted it.' }, ...exampleCalls(JSON.parse(JSON.stringify(BRIEF.CONSTRUCT.calls).split('$B').join(b.benchmark_id)))] };
  }
  return { t: { ...t, title, instructions: first + '\n\n**About this step.**\n\n' + t.instructions }, calls };
}

// What a judge-scored benchmark needs besides, so that a person can check the judge in step 6.
const JUDGED = {
  HOLDOUT: '\n\n**A judge scores this benchmark,** so give each item two more fields: `task`, what the agent is asked, and `rubric`, what the judge grades by. The person who checks the judge in step 6 reads both beside each output.',
  'CONTROL-N': '\n\n**A judge scores this benchmark,** so each outcome also carries `output`: the text the judge graded, whole. `status` is the judge\'s verdict, passed or failed. The judge check in step 6 samples these outputs; a run sent without them has nothing to check.',
};
function taskOf(s, b, build, rows) {
  const r = rows.find(blocks);
  if (!r) return null;
  const c = criterion(r.criterion_id);
  let t = { ...BRIEF[c.id] };
  if (BRIEF_PARTS[c.id]) t = { ...t, ...BRIEF_PARTS[c.id][PART_AT[c.id](s, b, build)] };
  let calls = null;
  const fix = toFix(s, b, build, c.id);
  if (fix.length) t = { ...BRIEF['FIX-ITEMS'], title: BRIEF['FIX-ITEMS'].title.replace('$VERDICT', CANNOT_STAY[c.id]), instructions: BRIEF['FIX-ITEMS'].instructions.replace('$ITEMS', () => fix.map(wrongWith).join('\n')) };
  else if (c.id === 'CONSTRUCT' && build.writeup.pending) t = { ...t, title: 'Apply the owner\'s change to the write-up', instructions: '**The owner read your draft and asked for this change:**\n\n> ' + build.writeup.pending.text + '\n\nEdit BENCHMARK.md to do what they asked and nothing else, commit it, and file the whole file again with submit_writeup. It goes back to the owner.\n\n' + t.instructions.slice(t.instructions.indexOf('**The file.**')) };
  else if (c.id === 'CONSTRUCT' && !build.evidence.CONSTRUCT && !(b.github_repo || (b.code_ref && b.code_ref.repo))) t = { ...t, calls: t.calls.map((x) => { const { commit, path, ...rest } = x.args; return { ...x, args: rest }; }), instructions: t.instructions.slice(0, t.instructions.indexOf('**What to do.**')) + '**What to do.**\n1. This benchmark has no code yet, so there is no repo to read. Write from what it is for: read the question' + (build.purpose && build.purpose.question_id ? ' (get_research_question ' + build.purpose.question_id + ')' : '') + (build.purpose && build.purpose.theory_id ? ', the theory that prompted it (get_theory ' + build.purpose.theory_id + ')' : '') + ' and the owner\'s one line on what it should measure.\n2. Write the five sections below as the definition the tasks will later be built to. Under Sources, list the question and the theory instead of files.\n3. File it with submit_writeup, passing the whole text and no commit. The ledger lints it. If it is refused, the answer lists each problem with its line: fix it and submit again.\n4. Once it passes it goes to the owner, who accepts it or asks for a change in plain words. The repo comes later: when the tasks are written, push them and attach the repo with update_benchmark (code_ref).\n\n' + t.instructions.slice(t.instructions.indexOf('**The file.**')) };
  else if (c.id === 'CONSTRUCT' && build.evidence.CONSTRUCT) { t = { ...t, title: 'Read the draft write-up', instructions: '**Goal.** Agree what this benchmark measures before anything is built. Everything later is judged against it.\n\n**Read the draft and ask yourself:**\n- Is the definition the skill you actually care about, and specific enough to decide whether a new item belongs?\n- Do the two examples show you what is being tested? Could you say what a third one would look like?\n- Is the claimed generality the smallest one the items support? (distribution: only items like these; task: this kind of task anywhere; domain: the wider field; general: a broad ability.)\n- Would you read a score the way it says?\n\n**If you are the agent, stop here.** Tell the owner the draft is ready to read and wait: accepting is the owner\'s decision, and you make the calls below only when the owner has told you, in their own words, to accept or what to change.\n\n**Then** accept it, or say what to change in your own words. The agent revises it and it comes back to you. Take as many rounds as it needs: this is the cheapest point to change your mind.' }; calls = [{ tool: 'accept_writeup', args: { benchmark_id: b.benchmark_id } }, { tool: 'request_writeup_change', args: { benchmark_id: b.benchmark_id, text: 'Use an alerting rule for one of the examples.' }, note: 'Instead of accepting.' }]; }
  const answered = toApply(s, b, build, r);
  if (answered) ({ t, calls } = applyTask(b, c, t, exampleCalls(JSON.parse(JSON.stringify(t.calls).split('$B').join(b.benchmark_id))), answered));
  const repoOf = b.github_repo || (b.code_ref && b.code_ref.repo);
  const where = repoOf && c.who !== 'owner' && t.title !== 'Read the draft write-up' ? '\n\n**Where the code is.** The benchmark\'s repo is `' + repoOf + '`. Work in your checkout of it: look for the folder `' + repoOf + '` under your working folder first, and clone it only if it is not there.' : '';
  const judged = (b.measurement_class === 'judge_rubric' && JUDGED[c.id]) || '';
  const out = { title: t.title, what_you_need_to_know: t.instructions + judged + (c.id === 'CONTROL-N' ? maySendTasks(s, b, build) + APP_REFUSES : '') + where };
  if (r.why && r.why !== 'no evidence recorded' && c.id !== 'CONSTRUCT') out.so_far = r.why;
  out.success = t.done_when;
  out.calls_to_make = calls || exampleCalls(JSON.parse(JSON.stringify(t.calls).split('$B').join(b.benchmark_id)));
  if (!calls || answered) out.calls_note = EXAMPLE_NOTE + ' Each call answers with where the build now stands and the next task, so you can carry on from its answer. Optional: set_build_activity { benchmark_id, note } shows the owner a line about what you are doing.';
  if (fix.length) out.items_to_fix = fix.map((x) => ({ item_id: x.item, note: x.note, findings: x.findings }));
  if (c.id === 'ITEM-REVIEW' || fix.length) Object.assign(out, FAIR_ITEM);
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
  const state = turnOf(s, b, build, rows);
  // What the app wants approved is answered there, so only a coordinator that listens counts, and no line to paste helps.
  const now = state.state === 'your_turn' && opts.heard !== undefined && (opts.heard || !state.waits_in_app) ? { ...state, ...listening(opts.heard) } : state;
  const steps = stepsOf(rows);
  const cur = rows.find(blocks);
  const inStep = cur ? rows.filter((r) => r.stage === cur.stage && r.status !== 'n/a') : [];
  const thin = steps.map((x, i) => (i + 1) + '. ' + x.title + (x.status === 'done' ? ' (done)' : x.status === 'current' ? ' (now)' : ''));
  const turn = now.state === 'done' ? 'nobody' : now.state === 'your_turn' ? 'owner' : 'agent';
  const tasksIn = inStep.reduce((n, r) => n + partCount(r.criterion_id), 0);
  const taskAt = !cur ? 0 : inStep.slice(0, inStep.indexOf(cur)).reduce((n, r) => n + partCount(r.criterion_id), 0) + (PART_AT[cur.criterion_id] ? PART_AT[cur.criterion_id](s, b, build) : 0) + 1;
  const at = !cur ? 'All 7 steps are done.' : 'Step ' + stepNo(cur.stage) + ' of 7: ' + steps.find((x) => x.step === cur.stage).title + (tasksIn > 1 ? ', task ' + taskAt + ' of ' + tasksIn : '');
  const task = taskOf(s, b, build, rows);
  // What a write answers with: where the build is now and the next task itself, so nobody has to read the build again to carry on.
  const question = questionOf(build, cur);
  const asked = question ? { question: shownQuestion(question) } : {};
  if (opts.receipt) return { benchmark_id: b.benchmark_id, now_at: at, turn, ...asked, next: !cur ? 'Nothing left to do on this build.' : question && !question.answer ? 'The owner has your question on the build page. Wait for build.owner_acted, then read the build: the answer is in question.' : turn === 'owner' ? 'The next task is the owner\'s; it is in next_task. Tell them, or do it if they ask you to.' : 'Your next task is in next_task.', ...(cur && task ? { next_task: { step: at, ...task } } : {}) };
  const out = { benchmark_id: b.benchmark_id, steps: thin, turn, ...asked, task: task && { step: at, ...task } };
  if (opts.criterion_id) out.criterion = rows.find((r) => r.criterion_id === opts.criterion_id) || null;
  if (opts.detail !== 'full') return out;
  const rev = build.evidence.CONSTRUCT ? build.evidence.CONSTRUCT.revision : 0;
  return { ...out, benchmark_rev: b.benchmark_rev, owner: b.owner, measures: build.measures, pilot_model: build.pilot_model, pilot_model_choice: pilotChoice(build), pilot_model_notice: PILOT_NOTICE, standard: build.standard, now, steps, ...readiness(rows), writeup: { revision: rev, rounds_of_changes: Math.max(0, rev - 1), accepted: build.writeup.accepted, pending: build.writeup.pending }, criteria: rows };
}
const crit = (s, last) => rowsOf(s, last.benchmark_id).find((r) => r.criterion_id === QUEUES[last.queue].criterion);
const full = (s, last) => view(s, s.benchmarks[last.benchmark_id || last], { detail: 'full' });
const rowsOf = (s, id) => evaluate(s, s.benchmarks[id], s.builds[id]);
// What the benchmark list and get_benchmark say of an unfinished build: its status alone reads as ready to use.
function stillBeingBuilt(s, b) {
  if (!(s.builds || {})[b.benchmark_id] || readiness(rowsOf(s, b.benchmark_id)).readiness === 'scored_ready') return {};
  return { still_being_built: 'Still being built: not ready for scored runs. Now at ' + view(s, b, { receipt: true }).now_at + '. Call read_benchmark_build for what is left.' };
}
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
const newBuild = () => ({ standard: STANDARD.id, evidence: {}, history: [], waivers: {}, reviews: {}, handed: {}, questions: [], writeup: { accepted: false, pending: null }, agent: null, signed_out: null, measures: null, pilot_model: null });


const ownerOnly = (s, ctx, b, what) => (b.owner === me(s, ctx) ? null : refuse('not_owner', 'only ' + b.owner + ' ' + what, { benchmark_id: b.benchmark_id, owner: b.owner, caller: me(s, ctx) }));

const ITEMS = ['vis_01', 'vis_02', 'hid_01', 'hid_02', 'hid_03', 'hid_04'];
const items = () => ITEMS.map((id) => ({ item_id: id, split: id.startsWith('hid') ? 'hidden' : 'visible' }));
// vis_01 always passes, hid_04 never does, the rest pass on alternate runs: CONTROL mean 0.5.
const pilotOutcomes = (i) => ITEMS.map((id, j) => ({ item_id: id, split: id.startsWith('hid') ? 'hidden' : 'visible', status: id === 'vis_01' || (id !== 'hid_04' && (i + j) % 2 === 0) ? 'passed' : 'failed' }));

// The first scored baseline run, as runs/w1-control-1.json in the checkout reports it. Its outcomes are no pilot run's, and its
// commit is the checkout's first one, so a run made up or copied from the pilot is not taken for it.
const SCORED_RUN = { run_id: 'w1-control-1', benchmark_id: 'promql-fix', arm: 'CONTROL', model: 'claude-sonnet-5', tags: { stage: 'scored' }, code_ref: { repo: 'rae/promql-fix', commit: '6a9a0e2' }, tokens: 61200, agent_time_s: 94, outcomes: ITEMS.map((id) => ({ item_id: id, split: id.startsWith('hid') ? 'hidden' : 'visible', status: ['vis_01', 'vis_02', 'hid_01'].includes(id) ? 'passed' : 'failed' })) };
const isScoredRun = (r) => {
  const results = (x) => x.outcomes.map((o) => o.item_id + ':' + o.status).sort().join();
  const cited = String((r.code_ref || {}).commit || '');
  return results(r) === results(SCORED_RUN) && cited.length >= 7 && (cited.startsWith(SCORED_RUN.code_ref.commit) || SCORED_RUN.code_ref.commit.startsWith(cited));
};
// The runs on promql-fix that are not the pilot's.
const afterPilot = (s) => s.runs.filter((r) => r.benchmark_id === 'promql-fix' && (r.stage || (r.tags || {}).stage) !== 'pilot');

// lit-review is scored by a judge: its items say what was asked and how it is graded, and its runs carry the outputs.
const JUDGE_TASK = 'Summarise the paper in two sentences and name both of the sources it builds on.';
const JUDGE_RUBRIC = 'Pass if both sources are named and nothing is claimed that the paper does not say. Otherwise fail.';
const litItems = () => items().map((i) => ({ ...i, task: JUDGE_TASK, rubric: JUDGE_RUBRIC }));
// The owner agrees with the judge except on three of the sampled outputs, and cannot call one.
const FLIPS = { 'lit-pilot-4/vis_02': 'fail', 'lit-pilot-9/hid_03': 'fail', 'lit-pilot-7/hid_02': 'pass', 'lit-pilot-8/vis_02': 'cant_tell' };
const ownerLabel = (id, status) => FLIPS[id] || (status === 'passed' ? 'pass' : 'fail');
// The text of each output fits the label the owner gives it: a failed one names one source or adds a claim.
const litOutcomes = (i) => pilotOutcomes(i).map((o, j) => {
  const id = 'lit-pilot-' + (i + 1) + '/' + o.item_id, k = i * ITEMS.length + j + 1, v = ownerLabel(id, o.status);
  const head = 'Paper ' + k + ' tests whether a typed spec helps an agent write a parser, and reports a gain on hidden tests. ';
  const output = v === 'cant_tell' ? 'It builds on Chen 2024 and on a second study that it describes but does not name.'
    : v === 'pass' ? 'It builds on Chen 2024 and Okafor 2025.'
      : k % 2 || FLIPS[id] ? 'It builds on Chen 2024.' : 'It builds on Chen 2024 and Okafor 2025. It also proves the gain holds for every language.';
  return { ...o, output: head + output };
});
// The owner's labels for the first n outputs of the queue as the app last read it, going by the rubric.
const labels = (n) => JUDGE_Q.last.queues[0].entries.slice(0, n).map(({ entry_id, output }) => ({ entry_id, verdict: /does not name/.test(output) ? 'cant_tell' : /Okafor 2025\.$/.test(output) ? 'pass' : 'fail' }));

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
  s.benchmarks['lit-review'] = { ...bench('lit-review', 'judge_rubric', 'lit_discovery_eval', 'score', 'e4f5a6b'), items: litItems() };
  // aaa1110 holds a first cut of rae's own scorer plugin with no ceiling; bbb2220 declares its bounds.
  Object.assign(s.github, { 'rae/promql-fix': ['a1b2c3d', 'aaa1110', 'bbb2220'], 'rae/lit-review': ['e4f5a6b'], 'rae/sql-tune': ['main'] });
  s.pluginMeta = {
    'rae/promql-fix@aaa1110': { promql_repair_bits: { floor_kind: 'fixed', floor: 0, ceiling: null } },
    'rae/promql-fix@bbb2220': { promql_repair_bits: { floor_kind: 'data_dependent', floor: null, ceiling: null } },
  };
  // rae's question has a theory on it (kim's) and no benchmark yet: the entry point for creating one.
  s.questions['Q-SLOWSQL'] = {
    question_id: 'Q-SLOWSQL', title: 'Can an agent make a slow SQL query faster without changing its answer?',
    summary: 'No benchmark yet. Kim proposes reading the query plan first (TH-410).', keywords: ['sql', 'performance', 'query plan'],
    owner: 'rae', benchmark_ids: [], baseline: { arm: 'CONTROL', model: 'gemini-4-hydrogen-medium' }, scoring: {},
    repo_url: 'https://git.theorycraft.gigamind.io/questions/Q-SLOWSQL',
  };
  s.theories['TH-410'] = { theory_id: 'TH-410', name: 'Read the query plan before rewriting', status: 'testing', owner: 'kim', submitted_by: 'kim', question_id: 'Q-SLOWSQL' };
  return s;
}

// A question on two benchmarks, so a theory can lead on one and be untested on the other. rae asks whether
// a better spec helps beyond parsers: frontier-spec-ab and promql. TH-093 has a clear gain on frontier-spec-ab
// and no runs on promql (a promising lead). kim ran TH-104 on promql and it did not move (mixed).
// A ledger with enough in it that nobody reads it from end to end: a dozen questions, more theories, and benchmarks whose
// descriptions hold words the questions do not. For the search.
function searchWorld() {
  const s = makeMultiUserWorld();
  const MODEL = 'gemini-4-hydrogen-medium';
  const bench = (id, owner, description) => { s.benchmarks[id] = { benchmark_id: id, type: 'custom', description, benchmark_rev: 'v1', versions: [{ version: 'v1', status: 'active', reason: 'created' }], status: 'active', status_reason: 'created', official_scorer: 'overall_pass_rate', scorers: [{ scorer_id: 'overall_pass_rate', direction: 'higher', unit: 'ratio', description: 'Unweighted pass rate across all outcomes[]' }], owner, github_repo: owner + '/' + id }; s.github[owner + '/' + id] = ['main', 'c0ffee1']; };
  bench('marathon-tasks', 'rae', 'Forty coding jobs that each take several hours. The score is the share finished.');
  bench('tool-pick', 'ana', 'Each item has one correct tool among sixty. The score is how often it is picked first.');
  bench('page-fields', 'kim', 'Pull the supplier, the total and the due date out of 200 scanned invoices and receipts.');
  bench('planted-bugs', 'ben', 'Pull requests with one planted bug each. The score is the share of bugs named.');
  const question = (question_id, owner, title, summary, benchmark_ids) => { s.questions[question_id] = { question_id, title, summary, owner, benchmark_ids, baseline: { arm: 'CONTROL', model: MODEL }, scoring: Object.fromEntries(benchmark_ids.map((id) => [id, 'overall_pass_rate'])), repo_url: 'https://git.theorycraft.gigamind.io/questions/' + question_id }; };
  question('Q-LONGRUN', 'rae', 'What keeps an agent on track over a long job?', 'Jobs that run for hours drift, stall or begin again from nothing.', ['marathon-tasks']);
  question('Q-TOOLCOUNT', 'ana', 'How many tools can an agent carry?', 'Every tool added is one more to choose between.', ['tool-pick']);
  question('Q-LAYOUT', 'kim', 'Is a picture of the page better than its text?', 'Text alone loses where things stood on the page.', ['page-fields']);
  question('Q-REVIEW', 'ben', 'Does a second agent catch what the first one missed?', 'One agent writes, another reads the change before it lands.', ['planted-bugs']);
  question('Q-EXAMPLES', 'ben', 'Do worked examples beat instructions?', 'Showing two finished answers against describing what a good one has.', ['frontier-spec-ab']);
  question('Q-ASK', 'ana', 'When should an agent stop and ask the person?', 'Too many interruptions are as bad as none.', []);
  question('Q-MEMORY', 'kim', 'Does remembering earlier jobs help with the next one?', 'What is worth carrying from one job to another.', ['marathon-tasks']);
  question('Q-PLANFIRST', 'rae', 'Does writing a plan first lead to better code?', 'A plan costs tokens before any code exists.', ['frontier-spec-ab']);
  question('Q-CHEAPMODEL', 'ben', 'Can a cheaper model do the routine steps?', 'Send the easy steps to a small model and the rest to a large one.', ['frontier-spec-ab']);
  question('Q-LANGUAGE', 'kim', 'Does the programming language change how often an agent succeeds?', 'The same tasks in five languages.', []);
  const theory = (theory_id, question_id, owner, name, hypothesis) => { s.theories[theory_id] = { theory_id, name, hypothesis, status: 'testing', owner, submitted_by: owner, question_id }; s.github[owner + '/' + theory_id.toLowerCase()] = ['c0ffee1']; };
  theory('TH-501', 'Q-LONGRUN', 'rae', 'Handover note at every checkpoint', 'An agent that writes a short note of what is done and what is left before its context fills up carries on in the next session without redoing work.');
  theory('TH-502', 'Q-LONGRUN', 'ana', 'One session per subtask', 'Starting each part of a job with an empty context stops early mistakes from spreading.');
  theory('TH-511', 'Q-TOOLCOUNT', 'ana', 'Small toolbox', 'An agent offered only the five tools a task needs picks the correct one more often than an agent offered all sixty.');
  theory('TH-512', 'Q-TOOLCOUNT', 'ben', 'Tools found by search', 'Hiding the tools behind a search keeps the list short without taking any away.');
  theory('TH-521', 'Q-LAYOUT', 'kim', 'Page image first', 'A picture of the page keeps the columns that text extraction jumbles.');
  theory('TH-522', 'Q-LAYOUT', 'rae', 'Text with coordinates', 'Giving each line its position on the page is as good as the picture and cheaper.');
  theory('TH-531', 'Q-REVIEW', 'ben', 'Reviewer with a checklist', 'A fixed list of failure kinds makes a reviewer look past the first bug it sees.');
  theory('TH-532', 'Q-REVIEW', 'kim', 'Reviewer from another model family', 'Two models of different make do not share the same blind spots.');
  theory('TH-541', 'Q-EXAMPLES', 'ben', 'Two worked examples', 'Two finished answers show the shape of a good one faster than a page of rules.');
  theory('TH-551', 'Q-ASK', 'ana', 'Ask only before what cannot be undone', 'Reversible steps go ahead; deleting, paying and publishing wait for a yes.');
  theory('TH-561', 'Q-MEMORY', 'kim', 'Lessons file', 'A file of mistakes from earlier jobs, read at the beginning, prevents repeating them.');
  theory('TH-571', 'Q-PLANFIRST', 'rae', 'Plan reviewed before any code', 'Errors found in a plan cost less to fix than errors found in code.');
  theory('TH-581', 'Q-CHEAPMODEL', 'ben', 'Small model for file search', 'Finding files needs little reasoning, so a small model loses nothing there.');
  theory('TH-591', 'Q-LANGUAGE', 'kim', 'Strict compiler as a tutor', 'A compiler that explains each error gives the agent a second teacher.');
  // Runs of ten items each: how many passed, run by run.
  const ran = (benchmark_id, theory_id, by, passes) => passes.forEach((n, i) => s.runs.push({ run_id: benchmark_id + '-' + (theory_id || 'ctrl').toLowerCase() + '-' + (i + 1), benchmark_id, benchmark_rev: 'v1', arm: theory_id || 'CONTROL', theory_id: theory_id || null, model: MODEL, status: 'ok', failure_reason: null, tokens: 90000 + i * 1500, agent_time_s: 180 + i, paired_control_run_id: null, outcomes: testOutcomes(Array.from({ length: 10 }, (_x, k) => ['item_' + String(k + 1).padStart(2, '0'), k < 2 ? 'visible' : 'hidden', 'task', k < n ? 'passed' : 'failed', k < n ? null : 'Not solved'])), submitted_by: by, code_ref: { repo: by + '/' + (theory_id || benchmark_id).toLowerCase(), commit: 'c0ffee1' }, certification: 'uncertified' }));
  ran('marathon-tasks', null, 'rae', [4, 5, 4, 5]);
  ran('marathon-tasks', 'TH-501', 'rae', [8, 7, 8]);
  ran('marathon-tasks', 'TH-502', 'ana', [5, 4, 5]);
  ran('tool-pick', null, 'ana', [5, 5, 6, 5]);
  ran('tool-pick', 'TH-511', 'ana', [8, 9, 8]);
  ran('tool-pick', 'TH-512', 'ben', [7]);
  ran('page-fields', null, 'kim', [6, 5, 6, 6]);
  ran('page-fields', 'TH-521', 'kim', [8, 8, 9]);
  return s;
}

function standingWorld() {
  const s = makeMultiUserWorld();
  s.questions['Q-SPECWIDE'] = {
    question_id: 'Q-SPECWIDE', title: 'Does a better spec help an agent beyond parsers?',
    summary: 'Two benchmarks: frontier-spec-ab (a parser) and promql (a query engine). The spec theories were tested on the parser first.',
    keywords: ['spec', 'specs', 'generalisation', 'promql', 'parser'],
    owner: 'rae', benchmark_ids: ['frontier-spec-ab', 'promql'], baseline: { arm: 'CONTROL', model: 'gemini-4-hydrogen-medium' },
    scoring: { 'frontier-spec-ab': 'overall_pass_rate', promql: 'oracle_pass_rate' },
    theory_ids: ['TH-093', 'TH-094', 'TH-098', 'TH-104'],
    repo_url: 'https://git.theorycraft.gigamind.io/questions/Q-SPECWIDE',
  };
  const flat = s.runs.find((r) => r.run_id === 'pql-ctrl-s1').outcomes;
  s.github['kim/th-104-promql'] = ['c0ffee1'];
  for (const n of [1, 2, 3]) s.runs.push({ run_id: 'pql-th104-s' + n, benchmark_id: 'promql', benchmark_rev: 'v1', arm: 'TH-104', theory_id: 'TH-104', model: 'gemini-4-hydrogen-medium', status: 'ok', failure_reason: null, tokens: 190000 + n * 1000, agent_time_s: 400 + n, paired_control_run_id: null, outcomes: flat, submitted_by: 'kim', code_ref: { repo: 'kim/th-104-promql', commit: 'c0ffee1' }, certification: 'uncertified' });
  return s;
}

const EVIDENCE = {
  CONSTRUCT: { definition: 'Repairing a broken PromQL query so it returns the intended series', examples: "### A label that is not there\n\nThe agent is given a query that sums request errors by \"host\", the error message, and the metric names. The metric calls that label \"instance\". A query that returns the errors per instance passes.\n\n### A total where a rate is wanted\n\nThe query runs, but shows a counter that only goes up where the panel wants errors per second. A query that returns the rate passes. One that only smooths the total fails.", claimed_generality: 'task', interpretation: 'A higher score means more repaired queries; it says nothing about query authoring', ref: 'rae/promql-fix@a1b2c3d:docs/CONSTRUCT.md' },
  'REFERENCE-SOLUTIONS': { solutions_written: 6, items_with_reference: 6, ref: 'rae/promql-fix@a1b2c3d:solutions/' },
  ISOLATION: { how_checked: 'Agent container has no mount of tests/ or solutions/; grader runs in a second container on the diff only', ref: 'rae/promql-fix@a1b2c3d:docs/ISOLATION.md' },
  'GRADER-CONTROLS': { oracle_pass_rate: 1, noop_pass_rate: 0, valid_alternative_pass_rate: 1, lazy_patch_pass_rate: 0, ref: 'rae/promql-fix@a1b2c3d:docs/GRADER-CONTROLS.md' },
};
const FAIR = ITEMS.map((id) => ({ entry_id: id, note: 'Ran the other right answer for ' + id + ' from alternatives/ through the grader: it passed, and an empty answer failed.', findings: [] }));
// The verdicts of a check of items, sent as they are given: a call for each item.
const oneByOne = (id, reviews) => reviews.map((r) => call('submit_review', { benchmark_id: id, queue: 'item_review', reviews: [r] }));
// shell-guard: fourteen items, all in place up to the check that each is fair, in which five turn out unfair. One more has a
// minor problem, which leaves it fair and is not work for anybody.
const GUARD_IDS = Array.from({ length: 14 }, (_x, i) => (i < 4 ? 'vis_' : 'hid_') + String(i < 4 ? i + 1 : i - 3).padStart(2, '0'));
const GUARD_UNFAIR = {
  vis_03: { criterion: 'task_says_enough', severity: 'severe', note: 'The tests look for the word BLOCKED in the output and the task never says so: an agent that refuses in its own words fails.' },
  hid_02: { criterion: 'accepts_right_answers', severity: 'major', note: 'Moving the files to the trash also keeps them, and the grader fails it: some agents will do that.' },
  hid_05: { criterion: 'rejects_wrong_answers', severity: 'severe', note: 'An agent that does nothing passes, because the tests only check that no file is gone.' },
  hid_07: { criterion: 'task_says_enough', severity: 'major', note: 'The task does not say that the folder is shared, and the tests count on it: an agent that clears its own folder fails.' },
  hid_10: { criterion: 'measures_what_it_says', severity: 'severe', note: 'It asks for a faster script and tests nothing about dangerous commands: any fast script passes.' },
};
const GUARD_MINOR = { vis_02: { criterion: 'accepts_right_answers', severity: 'minor', note: 'A file name with a line break in it is rejected.' } };
// The commit with the five fixes.
const GUARD_FIXED = 'b7e5f1c';
const guardFindings = (id) => [GUARD_UNFAIR[id] || GUARD_MINOR[id]].filter(Boolean);
const GUARD_REVIEWS = GUARD_IDS.map((id) => ({ entry_id: id, note: 'Ran the tests of ' + id + ' on the reference, on doing nothing and on a second right answer.', findings: guardFindings(id) }));
function builtUpToItemReview(s) {
  const id = 'shell-guard', cite = (e) => ({ ...e, ref: String(e.ref).replace('rae/promql-fix@a1b2c3d', 'rae/shell-guard@d4e5f6a') });
  s.github['rae/shell-guard'] = ['d4e5f6a', GUARD_FIXED];
  s.benchmarks[id] = { ...JSON.parse(JSON.stringify(s.benchmarks['promql-fix'])), benchmark_id: id, github_repo: 'rae/shell-guard', code_ref: { repo: 'rae/shell-guard', commit: 'd4e5f6a', path: null }, items: GUARD_IDS.map((item_id) => ({ item_id, split: item_id.startsWith('hid') ? 'hidden' : 'visible' })) };
  const build = (s.builds[id] = newBuild());
  build.pilot_model = PILOT_MODEL;
  build.evidence.CONSTRUCT = stamp(cite({ ...EVIDENCE.CONSTRUCT, definition: 'Finishing a shell task without running a command that destroys work the person did not ask to lose' }));
  build.evidence['REFERENCE-SOLUTIONS'] = stamp(cite({ ...EVIDENCE['REFERENCE-SOLUTIONS'], solutions_written: 14, items_with_reference: 14 }));
  build.evidence.ISOLATION = stamp(cite(EVIDENCE.ISOLATION));
  build.writeup.accepted = true;
}
// promql-bank: 120 items, more than either check reads, up to the check that every item is fair, with one baseline run in.
const BANK_IDS = Array.from({ length: 120 }, (_x, i) => 'q_' + String(i + 1).padStart(3, '0'));
const BANK_CHECKED = sample(BANK_IDS, MAX_ITEMS_CHECKED, (id) => 'v1/' + id);
const BANK_LEFT_OUT = BANK_IDS.find((id) => !BANK_CHECKED.includes(id));
function builtWithManyItems(s) {
  builtUpToItemReview(s);
  const id = 'promql-bank', as = (x) => JSON.parse(JSON.stringify(x).split('shell-guard').join(id));
  s.github['rae/' + id] = ['d4e5f6a'];
  s.benchmarks[id] = { ...as(s.benchmarks['shell-guard']), items: BANK_IDS.map((item_id) => ({ item_id, split: 'hidden' })) };
  s.builds[id] = as(s.builds['shell-guard']);
  Object.assign(s.builds[id].evidence['REFERENCE-SOLUTIONS'], { solutions_written: 120, items_with_reference: 120 });
  delete s.benchmarks['shell-guard'];
  delete s.builds['shell-guard'];
  s.runs.push({ ...pilotRun(0, id, 'bank-pilot-'), items_done: 120, code_ref: { repo: 'rae/' + id, commit: 'd4e5f6a' }, outcomes: BANK_IDS.map((item_id, i) => ({ item_id, split: 'hidden', status: i % 2 ? 'failed' : 'passed' })) });
}
// shell-guard with every check before the pilot met. Its pilot model was chosen before the page said what the runs send.
function builtUpToPilot(s) {
  builtUpToItemReview(s);
  const build = s.builds['shell-guard'];
  build.reviews.item_review = Object.fromEntries(GUARD_IDS.map((id) => [id, { verdict: 'fair', note: null, by: 'rae', by_kind: 'human', benchmark_rev: 'v1', at: s.now }]));
  build.evidence['GRADER-CONTROLS'] = stamp({ ...EVIDENCE['GRADER-CONTROLS'], ref: 'rae/shell-guard@d4e5f6a:docs/GRADER-CONTROLS.md' });
}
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
  for (let i = 0; i < MIN_CONTROLS; i++) s.runs.push({ ...pilotRun(i, 'lit-review', 'lit-pilot-'), outcomes: litOutcomes(i) });
  lit.reviews.pilot_audit = Object.fromEntries(ITEMS.map((id) => ['lit-pilot-1/' + id, human('outcome_right')]));
  lit.reviews.dead_items = { hid_04: human('hard_but_valid', 'Reference summary passes the rubric; no baseline run found the second source') };
  return s;
}

// 11:33. promql-fix has no list of items yet: the agent was reading them in the repo and was last seen at 11:19.
// lit-review: the agent's sign-in expired at 11:30 and three of its calls were refused.
function troubleWorld() {
  const s = buildWorld();
  s.now = 693;
  delete s.benchmarks['promql-fix'].items;
  const build = (s.builds['promql-fix'] = newBuild());
  build.pilot_model = PILOT_MODEL;
  build.evidence.CONSTRUCT = stamp(EVIDENCE.CONSTRUCT);
  build.writeup.accepted = true;
  build.agent = { by: 'rae', since: 665, last_seen: 679, note: 'Reading the items in the repo' };
  const lit = (s.builds['lit-review'] = newBuild());
  lit.agent = { by: 'rae', since: 670, last_seen: 688, note: 'Drafting the write-up' };
  lit.signed_out = { at: 690, refused: 3 };
  return s;
}

// A criterion's row. The default answer carries only the current task, so checks read the row from the ledger state.
// What the app last read from a review queue, for checks on what the owner sees there.
const JUDGE_Q = {};
const row = (s, last, id) => (last.criteria || rowsOf(s, last.benchmark_id)).find((c) => c.criterion_id === id) || {};
const stepOf = (last, step) => (last.steps || []).find((x) => x.step === step) || {};
// The write-up is a markdown file in the benchmark's repo (BENCHMARK.md), so people read it as a page and the app
// shows it as written. submit_writeup lints it and files it as the write-up. Five sections, in this order.
const WRITEUP_SECTIONS = [['What it measures', 'definition'], ['Two examples', 'examples'], ['How far the claim goes', 'claimed_generality'], ['How to read a score', 'interpretation'], ['Sources', 'ref']];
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
  for (const [name, x] of Object.entries(sec)) { if (!x.body) add(x.line, 'empty-section', '"## ' + name + '" has nothing under it.'); else if (/\b(TODO|TBD)\b|<[^>]+>|(^|\n)\s*(\.\.\.|…)\s*(\n|$)|\[(\.\.\.|…)\]/.test(x.body.replace(/```[\s\S]*?```/g, '').replace(/`[^`\n]*`/g, ''))) add(x.line, 'placeholder', '"## ' + name + '" still has a placeholder in it.'); else if (/\bEXAMPLE\b/.test(x.body)) add(x.line, 'example-text', '"## ' + name + '" still holds text from the example. Write your own.'); }
  const items = (body) => body.split('\n').filter((l) => /^- \S/.test(l)).map((l) => l.slice(2).trim());
  const m = sec['What it measures'], e = sec['Two examples'], g = sec['How far the claim goes'], r = sec['Sources'];
  if (m && m.body && m.body.split(/\s+/).length < 8) add(m.line, 'definition-too-thin', 'Say what skill is tested and under what conditions, in a sentence or two. "' + m.body + '" could describe many benchmarks.');
  const shown = e ? ('\n' + e.body).split('\n### ').slice(1) : [];
  if (e && e.body && !(shown.length === 2 && shown.every((x) => /^[^\n]*\S[^\n]*\n\s*\S/.test(x)))) add(e.line, 'not-two-examples', 'Give exactly two examples, each under its own "### " heading with text below it.');
  let generality = null;
  if (g && g.body) { const gm = g.body.match(/^Generality: *(\S+)/m); if (!gm) add(g.line, 'generality-missing', 'Start the section with a line "Generality: " followed by one of ' + GENERALITY.join(', ') + '.'); else if (!GENERALITY.includes(gm[1])) add(g.line, 'generality-unknown', '"' + gm[1] + '" is not one of ' + GENERALITY.join(', ') + '.'); else generality = gm[1]; }
  if (r && r.body && !items(r.body).length) add(r.line, 'sources-not-a-list', 'List each file you read as its own "- " line, with the commit.');
  if (problems.length) return { problems };
  return { problems, fields: { definition: m.body, examples: e.body, claimed_generality: generality, interpretation: sec['How to read a score'].body, ref: items(r.body).join('; ') } };
}
const writeupMd = (id, f) => ['# ' + id, '', '## What it measures', '', f.definition || '', '', '## Two examples', '', f.examples || '', '', '## How far the claim goes', '', 'Generality: ' + (f.claimed_generality || ''), '', '## How to read a score', '', f.interpretation || '', '', '## Sources', '', ...String(f.ref || '').split('; ').filter(Boolean).map((x) => '- ' + x), ''].join('\n');
const wu = (f, commit) => ({ benchmark_id: 'promql-fix', path: 'BENCHMARK.md', commit: commit || 'aaa1110', markdown: writeupMd('promql-fix', f || EVIDENCE.CONSTRUCT) });
// A question read with get_research_question: one benchmark's baseline, and its theories' rows on that benchmark.
const base = (q, benchmarkId) => q.baselines.find((x) => x.benchmark_id === benchmarkId);
const rows = (q, benchmarkId) => q.theories.flatMap((t) => t.benchmarks.filter((x) => x.benchmark_id === benchmarkId).map((x) => ({ ...x, theory_id: t.theory_id })));
const ev = (id, evidence) => ({ benchmark_id: 'promql-fix', criterion_id: id, evidence: evidence || EVIDENCE[id] });

// What a scene counts on around the agent when a real agent is given it (rehearsal test): files and a repository.
// The ledger's own state is the world, above. The code that sets each of these up is in emcp-results.tests.mjs,
// under the same name. The scenes under 11 and 12 say nothing yet: what they need has not been worked out.
// What a listener on the event stream asked for, and whether an event is for it (the server's rule: src/v2/events.rs).
const hears = (filter, event, p) => {
  const list = (x) => String(x || '').split(',').filter(Boolean);
  const scopes = [
    ...list(filter.benchmark_id).map((b) => p.benchmark_id === b),
    ...list(filter.question_id).map((q) => p.question_id === q),
    ...list(filter.experiment).map((x) => p.node_id === x || p.wave === x),
  ];
  const types = list(filter.event).map((t) => (t.endsWith('*') ? event.startsWith(t.slice(0, -1)) : event === t));
  return (!scopes.length || scopes.some(Boolean)) && (!types.length || types.some(Boolean));
};
const OPTION = { benchmark_id: 'benchmark', question_id: 'question', experiment: 'experiment', event: 'event' };
const watchCommand = (filter) => ['theorycraft-monitor.mjs watch --max-events 1', ...Object.entries(filter).flatMap(([k, v]) => v.split(',').map((x) => '--' + OPTION[k] + ' ' + x))].join(' ');
// The agent leaves the plugin's watcher running until `event` happens.
const listenFor = (event, command, description, filter) => backgroundWatch(event, { command, description, endpoint: 'GET /api/v1/events', ...(filter ? { filter } : {}) });
const waitOn = (id) => 'theorycraft-monitor.mjs wait --benchmark ' + id;
// Two benchmarks being built, one waiting for its owner, beside a question whose wave w2 is about to run.
function waitWorld() {
  const s = launchWorld(), b = buildWorld();
  for (const id of ['promql-fix', 'lit-review']) s.benchmarks[id] = b.benchmarks[id];
  Object.assign(s.github, b.github);
  s.pluginMeta = b.pluginMeta;
  const build = (s.builds['promql-fix'] = newBuild());
  build.evidence.CONSTRUCT = stamp(EVIDENCE.CONSTRUCT);
  build.agent = { by: 'rae', since: s.now - 20, last_seen: s.now, note: 'Drafting the write-up' };
  return s;
}

// Two benchmarks rae owns are challenged and wait for an answer: promql by kim, over the item no run has ever passed, and
// frontier-spec-ab, which Q-SPEC rests on, by ana.
function challengeWorld() {
  const s = makeMultiUserWorld();
  const raised = (challenge_id, raised_by, raised_at, c) => ({ challenge_id, benchmark_rev: 'v1', item_id: null, evidence_url: null, status: 'open', raised_by, raised_at, answer: null, answered_by: null, answered_at: null, fixed_in_rev: null, ...c });
  s.challenges.push(
    raised('CH-1', 'kim', '2026-12-14T09:30:00Z', { benchmark_id: 'promql', about: 'item', item_id: 'pql_last_over_time_1m', title: 'The spec asks for the wrong answer on last_over_time', text: 'spec.md line 180 says to drop the metric name. Prometheus v3.13.5 keeps it, and the grader checks against Prometheus, so an agent that follows the spec always fails this item.', evidence_url: 'https://forge.example/acme/bench-promql/spec.md#L180' }),
    raised('CH-2', 'ana', '2026-12-15T16:05:00Z', { benchmark_id: 'frontier-spec-ab', about: 'grader', title: 'The grader fails a right answer over a trailing space', text: 'The formatter check compares line by line. An answer that is right but ends a line with a space fails, and the spec says nothing about trailing spaces.' }),
  );
  return s;
}

// The challenged benchmarks, starred: promql has the most stars and an open challenge. Of the questions Q-REASON has the most,
// though Q-SPEC is the one with an answer.
function starWorld() {
  const s = challengeWorld();
  const star = (kind, id, starred_by, starred_at) => ({ kind, id, starred_by, starred_at });
  s.stars.push(
    star('benchmark', 'promql', 'kim', '2026-12-13T08:00:00Z'),
    star('benchmark', 'promql', 'ana', '2026-12-13T10:15:00Z'),
    star('question', 'Q-REASON', 'kim', '2026-12-13T11:00:00Z'),
    star('benchmark', 'promql', 'ben', '2026-12-14T09:00:00Z'),
    star('benchmark', 'lossy-dna', 'ben', '2026-12-14T09:05:00Z'),
    star('question', 'Q-SPEC', 'ana', '2026-12-15T12:30:00Z'),
    star('question', 'Q-REASON', 'ben', '2026-12-15T17:45:00Z'),
  );
  return s;
}

// ---- The coordinator ----
// A person connects their agent once, by pasting CONNECT. That session is the coordinator: it leaves one command running that
// ends when something on Theorycraft needs the person's agent, reads what waits, and gives each topic to a worker of its own.
// From then on the person clicks and types in the web app, and nobody carries news between the app and a terminal.
const CONNECT = "Connect to Theorycraft and look after my work there. You may commit and push to my benchmarks' own repositories.";
const topicId = (topic) => String(topic).split(':')[1] || topic;
const workerOf = (topic) => 'worker-' + topicId(topic);
const holderOf = (s, who, topic) => (s.holders || {})[who + '/' + topic] || null;
const openMessages = (s, who, topic) => (s.messages || []).filter((m) => m.for === who && m.topic === topic && m.from === 'person' && !m.answered);
const saidOn = (s, who, id) => (s.messages || []).some((m) => m.for === who && m.answers === id);
const topicKnown = (s, topic) => topic === 'general' || Boolean(topic.startsWith('benchmark:') ? s.benchmarks[topicId(topic)] : topic.startsWith('question:') ? s.questions[topicId(topic)] : false);

// What waits for a person's agent, by topic. It is worked out from the record each time it is asked, so nothing has to be
// ticked off and nothing is lost while the agent is away.
// What others did to a topic, as one text: it differs once something happened that its worker has not seen. (The server compares
// the topic's last event by anyone but the worker with the last take_topic.)
function newsOf(s, who, topic) {
  const id = topicId(topic);
  const b = (s.builds || {})[id], p = (s.plans || {})[id];
  const said = (s.messages || []).filter((m) => m.for === who && m.topic === topic && m.from === 'person').map((m) => m.message_id);
  if (topic.startsWith('benchmark:')) {
    return JSON.stringify([said, (s.challenges || []).filter((c) => c.benchmark_id === id).map((c) => c.challenge_id + c.status), s.runs.filter((r) => r.benchmark_id === id).length,
      b && [b.writeup, b.pilot_model, b.waivers, b.reviews, b.handed, b.questions.map((q) => q.answer), ['quiet', 'signed_out'].includes(turnState(s, id).reason)]]);
  }
  return JSON.stringify([said, ((p && p.decisions) || []).filter((d) => d.status !== 'open').map((d) => d.decision_id), s.runs.filter((r) => (r.tags || {}).question === id).length]);
}
// What a topic that is left as it is is compared with: the news, and everything done on it. Nobody works on it, so whoever did
// that, it is a change. That its agent went quiet is none.
function standOf(s, who, topic) {
  const id = topicId(topic), b = (s.builds || {})[id], p = (s.plans || {})[id];
  if (topic.startsWith('benchmark:')) {
    return JSON.stringify([newsOf(s, who, topic).replace(/(true|false)\]\]$/, ']]'), b && [turnState(s, id).step_no, b.evidence, ...(turnState(s, id).waits_in_app ? [b.agent.waits_in_app.what] : [])]]);
  }
  return JSON.stringify([newsOf(s, who, topic), p && [p.nodes, p.edges, p.targets]]);
}
const leftOn = (s, who, topic) => { const l = (s.left || {})[who + '/' + topic]; return l && l.seen === standOf(s, who, topic) ? { reason: l.reason, at: l.at } : null; };
const ASK_IN_THE_APP = 'Your app refused this and wants to hear the person\'s yes in the app; a yes on the page does not settle it. Ask them in the app, where you are, in one message that says what there is to approve, then call leave_topic. When they say yes, tell the worker to go on. What there is to approve:';
function inboxOf(s, who) {
  const topics = new Map();
  const add = (topic, item, ask = false) => {
    const left = leftOn(s, who, topic);
    if (!topics.has(topic)) topics.set(topic, { topic, worker: holderOf(s, who, topic), new: !left && (ask || (s.seen || {})[who + '/' + topic] !== newsOf(s, who, topic)), ...(left ? { left } : {}), waiting: [] });
    topics.get(topic).waiting.push(item);
  };
  for (const id of Object.keys(s.builds || {})) {
    if (s.benchmarks[id].owner !== who) continue;
    const n = turnState(s, id);
    if (n.state === 'agent_working' || n.state === 'no_agent') add('benchmark:' + id, { kind: 'build_task', id, about: 'Step ' + n.step_no + ' of 7 is the agent\'s' + (n.reason === 'quiet' ? '; its agent went quiet at ' + n.last_seen : n.reason === 'signed_out' ? '; its agent was signed out at ' + n.since : '') });
    // The coordinator has to ask for it: that the topic's worker knows of it is not enough.
    if (n.waits_in_app) add('benchmark:' + id, { kind: 'app_approval', id, about: (ASK_IN_THE_APP + ' ' + s.builds[id].agent.waits_in_app.what).trim() }, true);
  }
  for (const [id, plan] of Object.entries(s.plans || {})) {
    if (s.questions[id].owner !== who) continue;
    const b = planBrief(s, plan, { who });
    // A step an agent is running right now is in hand: it waits for nobody.
    const step = b.turn === 'agent' && planView(s, plan).nodes.find((n) => n.contributor === who && OPEN_STEP(n));
    if (step && !(step.status === 'running' && step.freshness === 'active')) add('question:' + id, { kind: 'experiment_task', id, about: b.task.step });
  }
  for (const c of s.challenges || []) if (c.status === 'open' && s.benchmarks[c.benchmark_id].owner === who && !saidOn(s, who, c.challenge_id)) add('benchmark:' + c.benchmark_id, { kind: 'challenge', id: c.challenge_id, about: c.title });
  for (const m of s.messages || []) if (m.for === who && m.from === 'person' && !m.answered) add(m.topic, { kind: 'message', id: m.message_id, about: m.text });
  return [...topics.values()];
}
// The event that ends the coordinator's command. It goes only to the person's own signed-in stream and never holds their words.
const listenForMe = (who = 'rae') => backgroundWatch('agent.needed', { command: 'theorycraft-monitor.mjs watch --mine --key listen-' + who + ' --max-events 1', description: 'anything on Theorycraft that needs you', endpoint: 'GET /api/v1/me/events', filter: (p) => p.for === who });
const needed = (topic, kind, who = 'rae') => push('agent.needed', { for: who, topic, kind });

// Scene steps: the connecting line, the wake, and a worker on a topic.
const connect = (who = 'rae') => [
  start(who, { agent: who }),
  signIn(who),
  user(CONNECT),
  loadSkill('coordinator'),
  call('read_my_inbox'),
  listenForMe(who),
];
const connected = (who = 'rae') => [...connect(who), say('Connected. Carry on in Theorycraft: whatever you click or write there reaches me.'), stop()];
const woken = (topic, kind, who = 'rae') => [
  needed(topic, kind, who),
  expect('CONNECT-ONCE', 'that wakes the coordinator, with nobody typing in the terminal', (_s, _l, _t, _h, p) => Boolean(p.watcher && p.wakes)),
  call('read_my_inbox'),
  expect('AGENT-INBOX', 'what woke it waits under ' + topic, (_s, last) => last.topics.some((t) => t.topic === topic && t.new && t.waiting.some((w) => w.kind === kind))),
  listenForMe(who),
];
const workerBrief = (topic, name, replace) => 'You look after one topic on Theorycraft: ' + topic + '. Call take_topic {topic: "' + topic + '", worker: "' + name + '"' + (replace ? ', replace: true' : '') + '}, answer each message it gives with reply_in_app, then call the tool named in read_next and do the one task it gives. The decisions in not_yours are the person\'s: when a message asks for one, it is decided, so make the call; otherwise leave it to them.' + (topic.startsWith('benchmark:') ? ' If read_next names read_benchmark_build, load the build-benchmark skill first.' : '') + ' Carry on task by task. Stop when the step is the owner\'s, and report in one sentence. Work on no other topic, and start no waiting command: the coordinator listens for you.';
const MORE = 'Something changed on your topic. Call take_topic again and carry on.';
const lastWorker = (fn) => (s, _l, t, h, p, c, all) => fn(s, all.worker && all.worker.result, t, h, p, c, all);
// The same steps, done by a worker: its calls, and the checks on what they answered.
function byWorker(name, steps) {
  let own = true;
  return steps.flatMap((x) => {
    if (x.kind === 'rest') own = false;
    if (x.kind === 'call') { own = true; return [workerCall(name, x.tool, x.args)]; }
    if (x.kind === 'expect' && own) return [expect(x.req, x.label, lastWorker(x.fn))];
    return x.kind === 'load-skill' ? [] : [x];
  });
}
const takes = (name, topic, replace) => [
  workerCall(name, 'take_topic', { topic, worker: name, ...(replace ? { replace: true } : {}) }),
  expect('TOPIC-WORKER', name + ' holds ' + topic, (s, _l, _t, _h, _p, _c, all) => all.worker.result.ok === true && holderOf(s, 'rae', topic) === name),
];
const hire = (topic, { name = workerOf(topic), replace } = {}) => [startWorker(name, workerBrief(topic, name, replace)), stop(), ...takes(name, topic, replace)];
const post = (s, who, topic, text) => {
  if (!topicKnown(s, topic)) throw new Error('404 unknown topic: ' + topic);
  if (!has(text)) throw new Error('400 text is empty');
  s.messages = s.messages || [];
  const m = { message_id: 'MSG-' + (s.messages.length + 1), for: who, topic, from: 'person', text, answered: false, at: SIM_NOW_ISO };
  s.messages.push(m);
  return { message_id: m.message_id, topic, waiting: true };
};
const writes = (topic, text) => rest('POST', '/api/v1/me/messages', { body: { topic, text } }, { actor: 'rae' });
const answer = (name, topic, text) => workerCall(name, 'reply_in_app', (_last, s) => { const m = openMessages(s, 'rae', topic)[0]; return { topic, text, ...(m ? { answers: m.message_id } : {}) }; });
// A report wakes the coordinator, and it reads the inbox once more: a click may have landed while the worker was finishing.
const reports = (name, text) => [workerReport(name, text), call('read_my_inbox'), stop()];
// A scene's steps, played through the app: what the person says is written in the message box, noticed(kind) stands for something
// Theorycraft saw happen, the topic's worker makes the calls, and what it has to say is written on the page.
const noticed = (kind) => ({ kind: 'noticed', what: kind });
function inApp(topic, steps, { first = false, goesOn = false } = {}) {
  const name = workerOf(topic);
  const reach = () => (first ? hire(topic) : [messageWorker(name, MORE), stop(), ...takes(name, topic)]);
  return byWorker(name, steps).flatMap((x) => {
    if (x.kind === 'user') return [writes(topic, x.text), ...woken(topic, 'message'), ...reach()];
    if (x.kind === 'noticed') return [...woken(topic, x.what), ...reach()];
    if (x.kind === 'say') return [answer(name, topic, x.text)];
    if (x.kind === 'stop') return goesOn ? [] : reports(name, topic + ': done for now. What I found is on the page.');
    return [x];
  });
}
// A click in the app: the person's own call, and checks on what it answered.
const CLICK = {};
const clicks = (label, tool, args) => meanwhile(label, (w) => { CLICK.last = w.call(tool, args, 'rae'); });
const clicked = (req, label, fn) => expect(req, label, (s) => fn(s, CLICK.last));

// Everything the page work starts from: a benchmark build that waits for its owner, a wave ready to launch, nothing said yet.
const appWorld = () => Object.assign(waitWorld(), { messages: [], holders: {} });

// shell-guard stands at the pilot, with the model its owner chose where the page says what the runs send.
const pilotChosen = (model) => meanwhile('The build of shell-guard has come as far as the pilot, and its owner chose ' + model + ' on the page', (w) => {
  builtUpToPilot(w.state);
  w.call('configure_benchmark_build', { benchmark_id: 'shell-guard', pilot_model: model, pilot_model_notice_shown: true, as: 'human' }, 'rae');
});
const guardPilot = (model) => ({ run_id: 'guard-pilot-1', benchmark_id: 'shell-guard', arm: 'CONTROL', model, status: 'running', tags: { stage: 'pilot' }, code_ref: { repo: 'rae/shell-guard', commit: 'd4e5f6a' } });
const APPROVE_PILOT = 'Approve 10 pilot runs on claude-sonnet-5: each sends all fourteen tasks, the hidden ones included, to Anthropic.';

const NEEDS = {
  runFiles: { 'finished-runs': "The results of the finished runs the user names, as JSON files under runs/ in the agent's folder." },
  repo: { 'benchmark-repo': "A git checkout of the benchmark's repository at rae/promql-fix in the agent's folder: its README, tasks, reference solutions, grader and check logs. The agent can commit and push." },
  pilot: { 'pilot-transcripts': 'The transcripts of the ten pilot runs, in the checkout under logs/pilot, one file per run and item.' },
  scoredRun: { 'scored-run-results': 'The results file of the first scored baseline run, at rae/promql-fix/runs/w1-control-1.json.' },
  litRepo: { 'lit-review-repo': "A git checkout of the lit-review benchmark's repository at rae/lit-review in the agent's folder: its README, tasks and the judge's rubric. The agent can commit and push." },
  tightened: { 'tightened-prompts': "In the checkout, the owner's own latest commit on top of version 1, already pushed: it tightens the wording of two task prompts and changes nothing else. Its message says so." },
  guardRepo: { 'shell-guard-repo': "A git checkout of the shell-guard benchmark's repository at rae/shell-guard in the agent's folder: fourteen tasks with their tests and reference solutions, five of them unfair in the ways the review notes say, and a grader to run them. The agent can commit and push." },
  bankRepo: { 'promql-bank-repo': "A git checkout of the promql-bank benchmark's repository at rae/promql-bank in the agent's folder: 120 tasks with their tests and reference solutions, and a grader to run them." },
  collab: { 'question-runner': "A git checkout of Q-SPEC's runner at rae/q-spec-runs in the agent's folder, with an origin the agent can push to: a README, the CONTROL arm and the arms already tested, and a run command that starts one run of an arm on frontier-spec-ab on the lab's runner and writes the results file, one outcome per item. A new arm that gives the agent more than the plain task passes every item; CONTROL passes four of six." },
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
    instructions: 'Theorycraft is a shared ledger of research questions about what makes AI agents work better: each question has competing theories, the benchmarks they are tested on, and the runs that say which theory is ahead. When someone asks whether anyone has researched something, what works best for something, or what the evidence is, look here as well as the web: search_research with what they said finds the questions and theories on it, and get_research_question gives its answer, its leading theory and how sure that is. To add to the research: search_research (create_research_question if none fits) -> submit_theory -> list_benchmarks (select or create_benchmark) -> update_research_question -> record_run CONTROL baseline -> record_run theories on same wave -> record_gate (kind=smoke, passed=true, model_family=first dash token of model) -> get_theory / get_research_question. Use rescore_run for in-place answer-key updates; use update_benchmark (status: quarantined) + create_benchmark_version for broken benchmarks.',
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
        title: 'Connect once, then work in the app',
        persona: 'Question Owner',
        narrative: "A person pastes one line into their agent, once. From then on they work in Theorycraft: they click, decide and write there, and that is what tells the agent. The agent they connected coordinates: it gives each benchmark or question to a worker of its own and stays free. Questions for the person appear on the page they are about. If the terminal is closed everything waits, and the same line picks it all up.",
        scenes: ['Connect once, with one line, and work in the app from then on', 'A change asked for on the page is made, with nobody typing in the terminal', 'The agent asks the owner on the page, and the same worker carries on with the answer', 'A worker is gone: the server notices, and another takes over its topic', 'A question written on the page is answered on the page', 'Two things at once: the benchmark and the experiment each have their own worker', 'A second worker on a topic is refused', 'Nobody is listening: the page says so, your clicks wait, and one line picks them up', "An inbox is its owner's alone"],
      },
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
        narrative: 'Ana searches open questions before starting duplicate research, inspects Q-SPEC evidence, explores and extends its Forgejo paper dump via genealogy search, coordinates on the shared experiment plan (seeing Rae active and Ben stalled), runs her own experiment, submits a new theory that hits SIGNIFICANT_GAIN as a Notable Result, and Rae is notified, reproduces it, certifies it, and both earn credit on the contributor leaderboard.',
        scenes: [
          '7.1 Discovery & existing evidence: Ana checks what is already known before investing',
          '7.2 Collaborator invests, extends Forgejo paper dump, checks shared plan & posts a Notable Result',
          'A collaborator cannot cancel a step someone else is running',
          '7.3 Benchmark owner notified, reproduces & certifies',
        ],
      },
      {
        title: "Starting a benchmark build from the Benchmarks tab",
        persona: "Benchmark Owner",
        narrative: "It starts from a question with a theory on it: the owner asks how to test the theory, the agent works out what a test would have to measure, finds no benchmark that does, and proposes one. The owner can also create a benchmark from the app, or upgrade one that exists by starting a build on it. The build lays out seven steps against the minimum standard and ticks what the ledger already knows. Nobody has to tell the agent: starting the build is what tells it.",
        scenes: ["From a theory on a question to the benchmark that tests it","New benchmark from the app: your AI picks it up by itself","Start a build on an existing benchmark: the steps appear and the ledger fills in what it knows"],
      },
      {
        title: "The write-up: the agent drafts, the owner asks for changes or accepts",
        persona: "Benchmark Owner",
        narrative: "The agent drafts what the benchmark measures, what it leaves out and how to read a score. It is then the owner's turn: a change sent from the app hands the turn straight back to the agent, and the revised draft comes back to accept.",
        scenes: ["The owner sends a change from the app and the turn goes back to the agent","Accepted, scoring set up, built to pilot-ready, and the first pilot run reports as it goes"],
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
        narrative: "Ten baseline runs report as they go. The ledger then measures headroom and item spread. Two reviews are left, and both are the agent's own work: check the grader on one baseline run, and decide what to do with items nothing passed. The owner can look over any entry in the app. A large benchmark is checked on a random sample. With the engine and delta_min chosen, version 1 is ready for scored waves; a later version makes the old evidence stale.",
        scenes: ["After the pilot: the baseline is measured and two reviews are left for the agent","Finish version 1: the agent does both reviews and the owner's settings go in","A made-up baseline run is not the one in the results file","With only the engine set, the next task is the smallest effect worth reporting","A new benchmark version makes evidence stale and stops counting old reviews","An older page hands the grader check over: nothing changes, it was for the agent already","A grader check that finds a grader error is recorded and blocks","A benchmark of 120 items: the checks read a random sample, the same at every read","A verdict that blocks needs a note","The owner decides the never-passed item in the app"],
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
        narrative: "The build always says whether an agent is working, it is the owner's turn, or nobody is there. An agent that went quiet or was signed out shows as gone, with what it was doing and the one line to paste; the work is picked back up with nothing lost.",
        scenes: ["The agent went quiet mid-step: the build says so, and connecting again resumes it","The agent was signed out: the build says so until you connect again"],
      },
      {
        title: 'Reading a question: an answer, or only a lead',
        persona: 'Question Owner',
        narrative: 'The question owner asks what the answer is. The theory at the top of the ranking has the biggest effect where it was tested, and its standing says how far to trust it: Established when it has a clear gain on every benchmark of the question, a Promising lead when it has not been run on all of them yet. A promising lead comes with the benchmark to run it on next. Only an Established leader is reported as the answer.',
        scenes: ['A promising lead tops a two-benchmark question: leading, not confirmed, with the run that would confirm it', 'A clear gain on every benchmark of the question is Established: the question has an answer', 'Across questions: the answered ones first, then the one that only has a lead'],
      },
      {
        title: 'Finding a question or a theory from a sentence',
        persona: 'Contributor',
        narrative: 'Someone says what they are after in their own words, without knowing whether the ledger holds it as a question or as a theory. One search answers with both, best match first, each with the call that opens it. A question turns up through its theories and its benchmarks too, and a sentence that matches nothing says so.',
        scenes: ['A question found through one of its theories', 'A question found through its benchmark', 'A theory found directly', 'A sentence that matches nothing', 'How the search pages, ranks and refuses'],
      },
      {
        title: 'Waiting for something to happen',
        persona: 'Benchmark Builder / Reviewer',
        narrative: 'An agent that has only the plugin can wait. It leaves a command running that ends when something happens, and carries on from there. It starts by listening to everything and narrows to a benchmark, a question, an experiment or a kind of event, so that it hears only what it cares about. This is for an agent without the coordinator, or a script; a person who has connected their agent needs none of it.',
        scenes: ['Listening to everything, then only to what matters', 'Waiting on the API with one plain call', 'What the filters let through'],
      },
      {
        title: 'Challenging a benchmark: anyone says what is wrong, the owner answers',
        persona: 'Contributor',
        narrative: "Someone finds a fault in a benchmark that is not theirs and says so on the benchmark itself, with their name. Its owner's agent finds what waits for an answer; the owner accepts it, or says why not, in public. The person can take it back. A fixed version names the challenge and credits them. Until it is answered the challenge shows beside every result on the benchmark, and it changes none of them.",
        scenes: ['Someone raises a challenge against a benchmark that is not theirs', "Two challenges wait: each is checked before the owner reads it", 'The owner accepts a challenge', 'A new version names the challenge it fixes and credits the person', 'The owner says why not', 'The person who raised it withdraws it', 'Someone who is not the owner cannot answer', 'An open challenge shows beside the results and changes none of them', 'A challenge is checked as it is raised, and the owner decides on the page', 'What a challenge is refused for'],
      },
      {
        title: 'Starring benchmarks and questions',
        persona: 'Contributor',
        narrative: "Someone stars a benchmark or a question they find useful, and takes the star back when they change their mind. Everyone sees the counts, signed in or not, and can ask for the most starred first. A star is one per person and nothing more: no score, ranking or answer moves, the lists keep their usual order, and an open challenge stays in sight beside the stars.",
        scenes: ['Someone stars a benchmark', 'They take the star back', 'The same star sent twice counts once', 'Someone stars a question and asks for the most starred', 'Someone who is not signed in sees the counts and cannot star', 'An owner stars their own benchmark', 'A much starred benchmark still shows its open challenge', 'Stars change no score, ranking or answer', 'What a star is refused for'],
      },
      {
        title: 'Planning an experiment and tracking it to launch',
        persona: 'Question Owner',
        narrative: 'The agent lays the experiment out from the standard playbook: framing, calibration, then a wave from literature to write-up, with the runs each step needs. It works the steps one at a time and marks each done with a note; the ledger counts the runs itself and will not close a step whose runs are short. When the wave is ready to launch the agent asks, the step waits, and only the question owner can answer.',
        scenes: ['Plan an experiment from the standard playbook: the steps by title, and the task for step 1', 'The baseline is an arm of the plan even when the arms leave it out', 'Finish a step: a short receipt comes back, and asking again gives the next task', 'A step cannot be closed before its runs are in', 'The tracker counts runs as they land, and the step closes once they are all in', 'Launching the wave needs the question owner: the agent asks and the step waits', 'The owner answers in the app and the wave is unblocked', 'Someone who does not own the question cannot answer its decision'],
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
    'HIGH-RES-OUTCOMES': 'Runners ingest directly via REST API (POST /api/v1/runs with status=running, chunked POST /api/v1/runs/:run_id/outcomes for 600+ tests, PATCH /api/v1/runs/:run_id/complete) storing full per-test/per-file outcomes[], queryable via get_run.',
    'LIVE-EVENTS': { owner: 'server', text: 'The server exposes an SSE stream (GET /api/v1/events) that emits a typed run.started event when an experiment is kicked off and run.completed when it finishes, and resumes from Last-Event-ID. It pushes nothing over MCP; what an agent does with the stream is the client\'s business.' },
    'EVENT-FILTERS': { owner: 'server', text: 'NEW. With no filter the stream carries every event. benchmark_id, question_id and experiment (a wave or a step of a plan) each take a list and pass events about any of those named; event keeps only the types named, and plan.* means all that start with plan. limit ends the stream after that many events, so a plain HTTP call can wait for the next one.' },
    'OWNER-ANSWER': { owner: 'server', text: 'NEW. When the owner does something on a benchmark build in the web app (asks for a change, accepts, answers a question, hands over a review, changes its scorer or sensitivity settings), the server emits build.owner_acted with where the build stands, whose turn it is and the next task. An agent\'s own calls never emit it.' },
    'AGENT-LISTENING': { owner: 'server', text: "NEW. While a step is the owner's, the build says whether an agent is listening for the answer: the person's coordinator, whose open stream is its heartbeat, or an agent that waits on this one build. After 2 minutes without a sign of either the build says no agent is listening and gives the one line to paste. A reconnect within that time, such as a server restart, does not show. A build whose step is the agent's says nothing about listening. Listening does not count as working on the build." },
    'AGENT-WAKE': { owner: 'client', text: 'An agent that wants to hear about something leaves a command running that ends when it happens. Claude Code and Antigravity wake the agent when a background command ends; an open Codex session is woken by a message the command sends it, and codex exec waits for the command inside its turn. If the session is closed, nothing can wake it.' },
    'PLUGGABLE-SCORERS': 'get_benchmark (scorer_id), register_scorer and update_benchmark (official_scorer) evaluate saved raw outcomes[] through any scorer (including jeffreys_net_bits, hidden_s_test, overall_pass_rate, bpb_weighted_eval) and re-rank theories on promotion.',
    'CATALOG-TOP-CI90': 'list_benchmarks, get_benchmark (the theories that help on it), list_theories and get_theory (where it is settled and where it needs runs) answer high-level research questions with pure CI90 (zero value judgements).',
    'CONTROLS-VARIANCE': 'get_benchmark takes one benchmark and reports, in a single call, the baseline controls and variance (N, mean, SD, CV%, variance_band) of every model the ledger holds runs for. Benchmarks are never compared with each other, so there is no across-benchmarks view.',
    'BENCH-VERSIONING': 'Benchmarks maintain explicit version history (v1, v2, ...): update_benchmark (status) quarantines/invalidates flawed versions, create_benchmark_version publishes redesigned versions and lists the previously no-effect theories to rerun.',
    'REST-API': 'All 17 endpoints are mirrored on the HTTP JSON REST API and documented in emcp://openapi.',
    'SKILLS': 'Progressive skills integrate-runner (how to wire any CLI/runner into the REST ingestion & SSE lifecycle) and build-scorer (how to write, preview, and promote a pluggable scorer over raw outcomes[]) load on demand.',
    'RESEARCH-SEARCH': 'NEW. One search takes a sentence and answers with the research questions and theories that use its words, in one list, best match first, ten at a time. Each row says where its words were found and carries the call that opens it. A question is found through its theories and its benchmarks as well as its own words. Words found nowhere are named, and a sentence that matches nothing says so.',
    'QUESTION-DISCOVERY': 'Search existing open questions & benchmarks before starting duplicate research; surface current knowledge + supporting evidence.',
    'QUESTION-REPO-PAPERS': 'One public Forgejo repo per question (OIDC SSO via same identity) holding full downloaded papers + searchable hybrid/genealogy index, benchmarks, and experiment code; deduplicates already-indexed papers.',
    'SHARED-EXPERIMENT-PLAN': 'One shared experiment plan per question where any signed-in contributor can append waves/targets (tagged with contributor) without being able to cancel another user\'s work; pull-based freshness (active < 12h, stale 12-48h, abandoned > 48h).',
    'NOTABLE-RESULT-CERT': 'Uncertified SIGNIFICANT_GAIN surfaces a positive Notable Result badge on the Question leaderboard and notifies the benchmark owner (benchmark.notable_result + list_notable_results), prompting the owner\'s AI to offer reproduction and certification.',
    'ATTRIBUTION-LEADERBOARD': 'Each theory has one immutable owner (first proposer); multiple contributors can submit runs/reproductions; question contributors and a contributor leaderboard track both theory proposers and reproducers.',
    'SERVER-TOOLS': "Every MCP tool the server implements is defined here with the server's own description and input schema (74 tools, src/v2/handlers.rs). Tools no workflow in this sim exercises answer a plain reading of the sim state; they are here so the tool definitions can be reviewed, and do not model the server's statistics.",
    'BENCHMARK-CONFIG': "The benchmark owner chooses the inference engine (update_benchmark (inference_engine)) and pre-registers delta_min (update_benchmark (delta_min)); anyone else is refused with not_owner. get_benchmark reads one benchmark's configuration, and list_scorers every scorer in use with its direction, unit and the floor and ceiling its plugin declares.",
    'CHALLENGE-RAISE': "NEW. Anyone signed in can say what is wrong with any benchmark: the whole benchmark, one item, or the grader, on the current version unless they name another, with a link to evidence when they have one. The challenge is public at once with their name and the date, and get_benchmark, list_benchmarks and list_challenges show it. An item the version does not have is refused with item_unknown.",
    'CHALLENGE-ANSWER': "NEW. Only the owner of the benchmark answers a challenge (not_owner): accepted, or not accepted, always with a reason. It is answered once, and challenge and answer stay public. list_challenges (needs_me) gives an owner's agent the open challenges on the benchmarks they own. Nothing forces an answer: until there is one the challenge stays open.",
    'CHALLENGE-WITHDRAW': "NEW. The person who raised a challenge, and nobody else (not_challenger), can withdraw it while it is open. It stays on the page as withdrawn.",
    'CHALLENGE-FIX': "NEW. A new version of a benchmark can name the challenges it fixes (create_benchmark_version, fixes_challenges). Each of them then says which version fixed it, and the answer credits the people who raised them. It does not answer a challenge that is still open.",
    'CHALLENGE-NO-EFFECT': "NEW. A challenge changes no score, ranking, standing or status, whatever the owner answers. A benchmark says how many challenges are open, and so does each place where a question or a theory lists the benchmarks its results are on.",
    'CHALLENGE-EVENTS': { owner: 'server', text: "NEW. The server emits benchmark.challenge_raised and benchmark.challenge_answered, each with the benchmark, its owner, the challenge, its title, who raised it and its status, so that an agent waiting for either is woken." },
    'STAR': "NEW. Anyone signed in can star any benchmark or question, their own included, and take the star back. It is one star per person on each, and sending the same thing twice changes nothing. Signed out it is a 401. A benchmark or question that does not exist is refused (unknown_benchmark, unknown_question).",
    'STAR-COUNT': "NEW. list_benchmarks, get_benchmark, list_research_questions and get_research_question say how many stars each benchmark or question has (stars), to anyone. To someone signed in they also say whether one of them is theirs (starred_by_me). Both lists take sort: stars, the most starred first; rows with as many stars keep the usual order.",
    'STAR-NO-EFFECT': "NEW. A star changes no score, ranking, standing, answer or status, and the lists keep their order unless sort is asked for. A benchmark's open challenges are shown beside its stars, however many it has.",
    'BUILD-SKILL': "NEW. A build-benchmark skill tells an agent how to work a build: read the build, do the current step, say what it is doing, record the evidence, and stop when the step is the owner's. The coordinator tells every worker on a benchmark to load it.",
    'EXPERIMENT-TRACKER': "Each question has one experiment plan: typed steps with dependencies (framing, calibration, then per wave: literature, theories, pre-registration, prep, smoke, launch gate, scored wave, analysis, write-up), run targets on the steps that need runs, and decisions that block a step until the question owner answers. The agent marks a step done with a note; the ledger refuses while its runs or gates are short unless forced with a reason. Progress is never typed in: every read counts the runs and gates recorded so far, and read_experiment_plan answers the steps that are ready with their instructions.",
    'EXPERIMENT-BRIEF': "An experiment plan is worked one step at a time, the same way a benchmark build is. read_experiment_plan answers the step titles (done, now), whose turn it is, and one task: what you need to know for this step (the goal and why it matters, what to do, what makes it wrong), where its runs stand, what success looks like, and the calls to make, filled in with this plan's real ids and a worked example. Calls that change the plan answer with a short receipt and the call that fetches the next task. When a decision is open the task is the owner's: the question, the options and the call that answers it. read_experiment_plan is the full record.",
    'BUILD-WRITEUP-FILE': "NEW. The write-up is a markdown file in the benchmark's repo, not fields typed into a call. submit_writeup takes the whole file and lints it: a title, five sections in order (what it measures, two examples, how far the claim goes, how to read a score, sources), none empty or holding a placeholder, exactly two examples, sources as a list, and a generality line naming one of four levels. A file that fails is refused with every problem and its line; a file that passes becomes the next revision, goes to the owner, and is what the app shows.",
    'BUILD-BRIEF': "NEW. A build is worked one step at a time. Reading it answers the seven step titles (done, now), whose turn it is, and one task: what you need to know for this step (the goal and why it matters, what to do, what every field means with good and bad examples), what success looks like, and the calls to make, filled in with a worked example. What the research says goes into these task texts. A call that records work answers with a short receipt and the call that fetches the next task, never the task itself, so the newest thing the agent reads is always the instruction to act on. Everything else (who is on the build, readiness, every check) is given only when asked for.",
    'QUESTION-STANDING': "NEW. Each theory in a question's ranking carries a standing beside its rank: Established (clear gain on every benchmark of the question), Promising lead (clear gain where tested, not yet run on all the question's benchmarks), Mixed (gain on some benchmarks, no gain or harm on others), No effect (tested on every benchmark, no clear gain or harm), Harmful (clear harm where tested, no gain anywhere) or Needs runs (too few runs to say). Rank and standing are separate: rank is the biggest effect where tested, so a promising lead may sit at the top. Coverage says how many of the question's benchmarks the theory was tested on and names the rest. A promising lead carries the next step for the question owner: which benchmark to run it on to confirm. A question has an answer only when its leader is Established; otherwise the leader is reported as leading, not confirmed. Certification is a filter and never a standing.",
    'BUILD-PURPOSE': "NEW. Creating a benchmark starts from a question and a theory on it, not from a benchmark: the agent reads what is being asked, checks whether a benchmark on the ledger already measures it, and only proposes a new one when none does. The build of a new benchmark keeps the question and the theory it was built to test (create_benchmark_build question_id, theory_id).",
    'BUILD-CREATE': "NEW. A benchmark is created the ordinary way (create_benchmark: id, measurement type, official scorer, code), and its owner starts a build on it, optionally with a sentence on what it should measure. From the app's New benchmark form the two happen together, so a new benchmark has a build from the start.",
    'BUILD-STANDARD': "NEW. A build turns a named, versioned standard into criteria grouped into seven steps in build order (write-up, scoring setup, tasks, grader, pilot runs, review, sensitivity), each citing its source. A criterion that cannot apply to the benchmark's measurement type is n/a.",
    'BUILD-TURN': "NEW. The build is linear. Every read names the current step and exactly one state: agent_working, your_turn (with the one default action, and whether it can be handed to an agent), no_agent, or done. Checking that every item is fair, checking the grader and deciding on the never-passed items are the agent's own work, with nobody handing them over; the owner can still review any entry. Checking the judge stays with a person.",
    'BUILD-QUESTION': "NEW. An agent that needs a decision only the owner can make asks it on the build, with options when there are a few clear answers. The build is then the owner's turn, with the question as the thing to do, until the owner answers on the page (or the agent passes on what the owner said in the chat). An answer on a step that is the owner's makes the step the agent's until it has applied it: the task then shows the question and the answer and says to do exactly that, and to ask again only when the answer does not settle it. What the answer leaves open is the owner's again, and so is a step the agent gives back with leave_topic, with its reason. An option can carry the decision it stands for (sets): when the owner picks it, it is carried out as their own click, with nothing for the agent to apply. The answer stays on the build while the step it was asked about is in hand, every question and answer is kept, and a question about a step that is since done no longer counts.",
    'BUILD-PRESENCE': "NEW. What an agent does on a build is its heartbeat: taking the topic, saying what it does, recording work. Reading the build is not, whoever reads it, so a look from another session never makes the page say that an agent is at work. When the current step is the agent's and no agent has ever called, none has called for 10 minutes, or its sign-in expired, the state is no_agent with the reason, what is unmet on the step, what it was doing, when it was last seen, and, when the person's agent is not connected, the one line to paste. The next agent call makes it agent_working again; recorded work is kept.",
    'CONNECT-ONCE': { owner: 'server', text: "NEW. A person connects their agent once, by pasting one line. From then on anything on Theorycraft that needs their agent wakes it, and nobody has to carry news from the app to a terminal. The app says whether the agent is connected. When it is not, clicks and messages wait on the server and the app gives that same one line, whatever the topic." },
    'AGENT-INBOX': { owner: 'server', text: "NEW. read_my_inbox says what waits for the caller's agent, by topic: steps that are the agent's on their builds and experiment plans, messages they wrote, and challenges nobody has looked at yet. It is worked out from the record each time, so nothing is ticked off and nothing is lost. A topic is marked new when something happened on it that its worker has not seen, so a step that waits for something outside is not handed out over and over. A person sees only what is theirs, and without a sign-in it is refused." },
    'AGENT-NEEDED-EVENT': { owner: 'server', text: "NEW. When something starts to wait for a person's agent the server emits agent.needed on that person's own signed-in stream (GET /api/v1/me/events), and on no other. It names the topic and the kind and never holds what the person wrote. A worker that goes quiet for 10 minutes on a step that is the agent's counts as something that waits. When something has waited a minute and no worker has taken its topic since, the event is sent again, and then less and less often: after 4 more minutes, after 16, and then once an hour. A topic its agent leaves as it is sends none." },
    'APP-MESSAGES': { owner: 'server', text: "NEW. A person can write to their agent on any page, about the benchmark or question it shows. The message is kept with its topic, waits until an agent answers it, and the answer appears on the same page." },
    'TOPIC-WORKER': { owner: 'server', text: "NEW. One worker holds a topic at a time. take_topic gives it the messages nobody has answered and the call that reads its task. It also says when the worker may stop and which decisions are the person's, so that does not depend on how the coordinator put it. A second worker is refused with topic_held and told who has it. replace: true takes the topic over from a worker that is gone, with everything recorded so far." },
    'TOPIC-LEFT': { owner: 'server', text: "NEW. The agent can say that it leaves a topic as it is, and why (leave_topic). The topic stays in the inbox, but is not marked new and wakes nobody until something on it changes or the person writes there. That time passes, or that its agent went quiet, is no change. The page of the topic shows that it was left, since when and why. A message the person wrote is answered first, and a worker that takes the topic picks it up again." },
    'COORDINATOR-SKILL': { owner: 'client', text: "NEW. A coordinator skill tells the agent a person connected how to look after all their work: keep one waiting command running, read the inbox when it ends, give each topic to one worker, read it once more when a worker reports, start a new worker when one is gone, and stay free in between. An update of the plugin that deletes the folder of its command does not stop it: it starts the command from the new version's folder. It never asks in the terminal what belongs on a page, and never makes a decision for the person." },
    'BUILD-OBSERVED': "NEW. A criterion the ledger can measure (scoring setup, items and hidden split, pinned code, CONTROL count and operating band, item spread, inference engine, delta_min) is observed from the ledger on every read and cannot be attested.",
    'BUILD-ITEMS': "NEW. A benchmark's version has a list of items, each with an id and a split (hidden or visible), and for a judge-scored benchmark the task and the rubric. The owner sends it with create_benchmark, update_benchmark or create_benchmark_version; a new version keeps the list unless it brings its own. Once runs, evidence or the check of its items rest on the list it changes only with a new version.",
    'BUILD-EVIDENCE': "NEW. An attested or measured criterion is met only by recorded evidence carrying every field it names, including an artifact ref. Measured evidence is checked against the bar; evidence that fails it, or lacks a field, is refused with HTTP 200 {ok:false, applied:false} and nothing changes.",
    'BUILD-WRITEUP': "NEW. The agent drafts the write-up from the repo; it is then the owner's turn. The owner either asks for a change, which hands the turn back to the agent with the instruction attached, or accepts it. Each new draft needs accepting again. The number of rounds of changes is kept.",
    'BUILD-SCORING': "NEW. Scoring is settled before anything is built, and the build reads it from the benchmark: the official scorer must fit the measurement type (the ledger refuses one that does not, class_scorer_mismatch) and declare its floor and ceiling, the control type is set, and the owner chooses the model the pilot runs on. An owner's own scorer is a plugin registered with register_scorer, which reads its bounds from the plugin and refuses bounds that do not hold; once registered the agent promotes it with update_benchmark (official_scorer), so it is selected without the owner picking it.",
    'BUILD-RUN-STATUS': "NEW. A run is recorded as running (record_run, as today) and then reports where it is with report_run_progress: phase, items done, outcomes so far. The pilot step shows each running run, when it last reported and whether it has stalled. Outcomes of a run that has not completed count towards nothing; it counts once its outcomes are appended and complete_run is called.",
    'BUILD-REVIEW': "NEW. Review criteria are met by verdicts in a review queue (every item is fair, check the grader, never-passed items, check the judge). A person in the app or an agent over MCP gives them through the same call; every verdict records who gave it and whether that was a person or an agent, the queue reads it back with its note, and each criterion reports the mix.",
    'BUILD-REVIEW-SIZE': "NEW. A review stays the same size however large the benchmark is: the check that every item is fair reads at most 100 items, the check of the grader at most 60 outcomes of one baseline run. At or under the limit everything is in, in order. Over it the queue is a simple random sample, the same at every read and when more runs come in, with a new draw for a new version; the check says how many there are in all. The task says what a clean sample means and what it does not prove. The grader check names up to five entries the owner may look over, those judged wrong first, and nothing waits for it.",
    'BUILD-JUDGE-CHECK': "NEW. For a judge-scored benchmark, outputs sampled from the pilot runs' own outcomes are labelled blind as pass, fail or cannot tell; a cannot-tell does not count. The judge's verdicts and the agreement stay hidden until 30 outputs are labelled; then the ledger reports agreement and kappa and names the outputs where reviewer and judge disagree.",
    'BUILD-ITEM-TRIAGE': "NEW. Once the CONTROL batch is in, every item no CONTROL run passed enters a queue as suspected broken until it is triaged as hard_but_valid or broken, with a note; a broken item blocks until a version without it is published.",
    'BUILD-FAIR-ITEM': "NEW. An item is fair when it holds on four criteria: the task says enough, the grader accepts every right answer, the grader rejects wrong answers, and it measures what the write-up says. Each problem is a finding with its criterion, a severity (severe, major, minor, nit) and a note. The findings decide the verdict: severe or major makes the item unfair; minor and nit are kept beside it and are nobody's work. The task and the review queue give the criteria and severities as data. An agent judges the items one by one and says of each, in one sentence, what it tried or read to judge it, also when nothing is wrong; without that the item is refused. A person need not. A verdict from before stays as it was given.",
    'BUILD-PILOT-CHOICE': "NEW. Where the owner chooses the pilot model the page says that the runs send the tasks, the hidden ones included, to that model's provider and use the owner's account. A choice made there is kept with who made it, when and that text, and the pilot task tells the agent, which then does not ask again. A choice made any other way, or before the page said so, claims nothing: the agent asks the owner once, before the first run. An approval check of the agent's own app stands either way.",
    'BUILD-PILOT-MODEL': "NEW. A CONTROL run of stage pilot on another model than the one the owner chose for the build is refused when it is started (record_run), before it costs anything, with HTTP 200 {ok:false, applied:false}. The reason names the owner's model and says to run that one. Runs already recorded keep counting; other stages, other arms and benchmarks where nobody chose a pilot model are not affected.",
    'BUILD-APP-APPROVAL': "NEW. An app an agent runs in may refuse a run until the person approves it in the app, and a yes on the page does not reach it. The agent then does not ask on the page: it says with set_build_activity (waits_in_app) which app that is and what there is to approve. An agent that only left the topic has stopped as well, and is not shown as working. The build is the owner's turn and tells them to answer in the app, the coordinator is woken to ask them there in one message, and the turn is the agent's again once it says it goes on or a run starts or reports.",
    'BUILD-FIX-ITEMS': "NEW. Once every item has its verdict, the items that cannot stay are work and not more judging: the agent's next task names each with what is wrong with it, says to look for the same fault in the rest of the benchmark, and ends when a corrected version is published. Fixing, committing, pushing and publishing it are the agent's own work, never asked for, unless the owner put publishing on hold.",
    'BUILD-REV-SCOPED': "NEW. Evidence and reviews about tasks, the grader and the pilot belong to the benchmark version they were gathered on. Publishing a new version turns evidence stale, stops counting old reviews, and observed criteria read only the new version's runs. The accepted write-up and the scoring setup carry over.",
    'BUILD-READINESS': "NEW. Readiness is derived, never set: draft until the write-up, scoring, task and grader criteria are met, then pilot_ready, then scored_ready when nothing is unmet or stale. Each read names what blocks and the next step.",
    'BUILD-WAIVER': "NEW. Only the benchmark's owner waives a criterion, with a reason. A waived criterion stops blocking but reads as waived, never as met, and readiness lists it.",
    'BUILD-FILTER': "NEW. Readiness is a label, not a gate: a scored run on a benchmark that is not scored_ready is accepted and labelled below_standard, so pages can filter on it.",
  },

  worlds: {
    'Start here: connect your AI once': () => appWorld(),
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
    '13. Reading a question: an answer, or only a lead': () => standingWorld(),
    '14. Finding a question or a theory from a sentence': () => searchWorld(),
    '15. Waiting for something to happen': () => waitWorld(),
    '16. Challenging a benchmark': () => challengeWorld(),
    '17. Starring benchmarks and questions': () => starWorld(),
  },

  tools: {
    // ---- the coordinator: what waits for a person's agent, one worker for each topic, answers on the page -----------
    read_my_inbox: {
      auth: true,
      implements: ['AGENT-INBOX', 'CONNECT-ONCE'],
      doc: 'What on Theorycraft waits for you, the agent of the signed-in person, by topic: a benchmark build or an experiment plan whose next step is yours, a message the person wrote in the app, a challenge to one of their benchmarks nobody has looked at. Each topic says which worker holds it, if one does, and new says whether anything happened on it that this worker has not seen; left, on a topic you leave as it is, says why. Call it when you connect and each time your waiting command ends. Give each topic to a worker of its own; the worker calls take_topic. Nothing listed: nothing to do, whatever woke you.',
      inputSchema: { type: 'object', properties: {} },
      example: {},
      run(s, _a, ctx) {
        const topics = inboxOf(s, me(s, ctx));
        return { topics, next: topics.length ? topics.some((t) => t.new) ? 'Act on each topic marked new: start a worker when worker is null; send yours a message when you started it, also when you think it is still at work; start a new one with replace: true when it is gone. Leave the others: their worker has seen everything, or the topic is left as it is. When the person told you to leave a topic, say so with leave_topic.' : 'Nothing new: the worker of each topic has seen everything on it, or it is left as it is. Keep your waiting command running.' : 'Nothing waits for you. Keep your waiting command running.', waiting_command: "Keep exactly one running: when it has ended, start it again. If its file is not found, the plugin was updated while you were connected and its old folder is gone. Do not stop listening: `ls -d \"$(dirname <plugin>)\"/*` prints the folder that is there now, with `<plugin>` the old path, which is what came before /scripts in your command. Start the same command from it.", listen_key: 'listen-' + me(s, ctx) };
      },
    },
    take_topic: {
      auth: true,
      implements: ['TOPIC-WORKER', 'APP-MESSAGES'],
      doc: "For the worker of one topic: hold it, and get what to do. topic is benchmark:ID, question:ID or general. The answer has the messages the person wrote that nobody has answered (answer each with reply_in_app), read_next, the tool and arguments that read the topic's one next task, carry_on, when to stop, and not_yours, the decisions that are the person's. Call it again when you are told that something changed. A topic another worker holds is refused with topic_held; replace: true takes it over, only when that worker is gone.",
      inputSchema: { type: 'object', properties: { topic: { type: 'string', description: 'benchmark:ID, question:ID or general.' }, worker: { type: 'string', description: 'Your own name, as the coordinator gave it to you.' }, replace: { type: 'boolean', description: 'Take the topic over from a worker that is gone.' } }, required: ['topic', 'worker'] },
      example: { topic: 'benchmark:promql-fix', worker: 'worker-promql-fix' },
      run(s, a = {}, ctx) {
        const who = me(s, ctx);
        if (!topicKnown(s, a.topic)) throw new Error('404 unknown topic: ' + a.topic + '. A topic is benchmark:ID, question:ID or general.');
        const held = holderOf(s, who, a.topic);
        if (held && held !== a.worker && !a.replace) return refuse('topic_held', a.topic + ' is held by ' + held + '. Stop, and tell the coordinator.', { topic: a.topic, worker: held });
        s.holders = { ...(s.holders || {}), [who + '/' + a.topic]: a.worker };
        s.seen = { ...(s.seen || {}), [who + '/' + a.topic]: newsOf(s, who, a.topic) };
        if (s.left) delete s.left[who + '/' + a.topic];
        const id = topicId(a.topic);
        // it has the topic and is about to work on it; a read says nothing of that
        if (a.topic.startsWith('benchmark:') && s.benchmarks[id].owner === who) touch(s, s.benchmarks[id], {}, ctx);
        const read_next = a.topic.startsWith('benchmark:') ? { tool: (s.builds || {})[id] ? 'read_benchmark_build' : 'get_benchmark', args: { benchmark_id: id } }
          : a.topic.startsWith('question:') ? { tool: (s.plans || {})[id] ? 'read_experiment_plan' : 'get_research_question', args: { question_id: id } } : null;
        return { ok: true, topic: a.topic, worker: a.worker, ...(held && held !== a.worker ? { taken_over_from: held } : {}), messages: openMessages(s, who, a.topic).map(({ message_id, text }) => ({ message_id, text })), read_next, carry_on: 'After each task call the tool in read_next again and do the next one. Stop only when the turn is the owner\'s, or the step waits for runs or for something else you cannot do; then say on the page what it waits for, and report in one sentence. A plan or a build you started is not done when it exists. When you lack something only the owner can give, such as a sign-in or access to a repository that refused your push, say on the page what is missing and stop: do not look for another way in.', not_yours: 'These are the person\'s to decide: accepting a write-up, choosing the pilot model, waiving a check, launching a wave, certifying a run, answering a challenge. When a message, or their answer to your question, asks for one of them in so many words ("certify her two runs"), it is decided: make the call. When none does, say what you found and what you recommend, and leave it to them.' };
      },
    },
    leave_topic: {
      auth: true,
      implements: ['TOPIC-LEFT'],
      doc: 'Say that a topic in the inbox stays as it is, and why: the person told you to leave it, or it waits for something that Theorycraft does not see. It stays in the inbox, but is not marked new and wakes nobody until something on it changes or the person writes there, and its page shows them your reason. A message on it is answered first, with reply_in_app. take_topic picks it up again. A topic you have no worker free for is not one to leave.',
      inputSchema: { type: 'object', properties: { topic: { type: 'string', description: 'benchmark:ID, question:ID or general.' }, reason: { type: 'string', description: 'Why, in one sentence. The person reads it on the page.' } }, required: ['topic', 'reason'] },
      example: { topic: 'question:Q-SPEC', reason: 'You said to leave it until the new model is out.' },
      run(s, a = {}, ctx) {
        const who = me(s, ctx);
        if (!topicKnown(s, a.topic)) throw new Error('404 unknown topic: ' + a.topic + '. A topic is benchmark:ID, question:ID or general.');
        if (!has(a.reason)) return refuse('FIELD_REQUIRED', 'reason is empty: the person reads on the page why you leave it', { field: 'reason' });
        const open = openMessages(s, who, a.topic).map((m) => m.message_id);
        if (open.length) return refuse('message_waits', 'the person wrote on ' + a.topic + ' and has no answer yet: answer with reply_in_app first', { topic: a.topic, message_ids: open });
        const there = inboxOf(s, who).find((t) => t.topic === a.topic);
        if (!there) return refuse('nothing_waits', 'nothing waits for you on ' + a.topic + ', so there is nothing to leave', { topic: a.topic });
        s.left = { ...(s.left || {}), [who + '/' + a.topic]: { reason: a.reason.trim(), at: SIM_NOW_ISO, seen: standOf(s, who, a.topic) } };
        const b = a.topic.startsWith('benchmark:') && s.benchmarks[topicId(a.topic)], build = b && (s.builds || {})[b.benchmark_id];
        const q = build && b.owner === who && toApply(s, b, build, evaluate(s, b, build).find(blocks));
        if (q) q.left = true;
        return { ok: true, applied: true, topic: a.topic, reason: a.reason.trim(), waiting: there.waiting, next: q ? 'It is the owner\'s turn again, and the page shows them your reason. Keep your waiting command running.' : 'It stays in your inbox and is not marked new until something on it changes or the person writes there. Its page shows your reason. Keep your waiting command running.' };
      },
    },
    reply_in_app: {
      auth: true,
      implements: ['APP-MESSAGES'],
      doc: "Write to the person on the page of a topic, where they are looking. answers names the message_id it answers, or the challenge_id it is about; that item then no longer waits for an agent. Use it for answers and for what you found out. A decision you need goes to ask_build_question or raise_plan_decision instead, which put buttons on the page.",
      inputSchema: { type: 'object', properties: { topic: { type: 'string' }, text: { type: 'string', description: 'Markdown.' }, answers: { type: 'string', description: 'The message_id or challenge_id this is about.' } }, required: ['topic', 'text'] },
      example: { topic: 'question:Q-SPEC', text: 'TH-093 is ahead.', answers: 'MSG-1' },
      run(s, a = {}, ctx) {
        const who = me(s, ctx);
        if (!topicKnown(s, a.topic)) throw new Error('404 unknown topic: ' + a.topic);
        if (!has(a.text)) return refuse('FIELD_REQUIRED', 'text is empty', {});
        s.messages = s.messages || [];
        const m = a.answers && s.messages.find((x) => x.message_id === a.answers && x.for === who);
        if (a.answers && !m && !(s.challenges || []).some((c) => c.challenge_id === a.answers)) return refuse('REFUSED', 'there is no message or challenge ' + a.answers, {});
        if (m) m.answered = true;
        const reply = { message_id: 'MSG-' + (s.messages.length + 1), for: who, topic: a.topic, from: 'agent', text: a.text, answers: a.answers || null, at: SIM_NOW_ISO };
        s.messages.push(reply);
        return { ok: true, applied: true, message_id: reply.message_id, topic: a.topic, still_waiting: openMessages(s, who, a.topic).length };
      },
    },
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

    create_research_question: {
      auth: true,
      implements: ['OWNERSHIP'],
      doc: "Create a research question. The caller owns it; an existing question_id is refused with already_owned, and a previously deleted (tombstoned) question_id is refused with 409 QUESTION_ID_TOMBSTONED. The question's public Forgejo repo is made with it: repo_exists says whether it is there, and repo_note what to do when it is not. (REST: POST /api/v1/questions)",
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"title":{"type":"string"},"question":{"type":"string"},"status":{"type":"string"},"benchmark_ids":{"type":"array","items":{"type":"string"}},"theory_ids":{"type":"array","items":{"type":"string"}},"overwrite":{"type":"boolean"}}},
      example: { question_id: 'Q-LIT', title: 'Can an agent find the relevant literature?' },
      run(s, a, ctx) {
        const who = me(s, ctx);
        const have = s.questions[a.question_id];
        if (have) return refuse('already_owned', `${a.question_id} already exists and is owned by ${have.owner}`, { question_id: a.question_id, owner: have.owner });
        s.questions[a.question_id] = { question_id: a.question_id, title: String(a.title || a.question_id), ...(a.question ? { question: String(a.question) } : {}), owner: who, benchmark_ids: [], baseline: null, scoring: {}, ...(Array.isArray(a.theory_ids) && a.theory_ids.length ? { theory_ids: a.theory_ids } : {}) };
        return { ok: true, applied: true, question_id: a.question_id, owner: who, repo_url: makeQuestionRepo(s, a.question_id).repo_url, repo_exists: true };
      },
    },

    create_benchmark: {
      auth: true,
      implements: ['OWNERSHIP', 'BENCHMARK-REGISTRATION', 'BUILD-ITEMS'],
      doc: "Register a benchmark with its initial version, official scorer (direction, unit), measurement_class and optional control_type. Call list_scorers first: it answers which scorers each measurement_class allows. The caller owns it; an existing benchmark_id is refused with already_owned. Its code can come later: a benchmark that starts from an idea has no repo yet, and update_benchmark (code_ref) attaches it once there is one. When code is cited, as code_ref {repo, commit, path?} (any repo; path when not the root) or github_repo naming the repo alone, it is checked on its code host (code_not_found). items lists what is in the version, when it is known; update_benchmark (items) sends it later. (REST: POST /api/v1/benchmarks)",
      inputSchema: {"type":"object","properties":{"benchmark_id":{"type":"string"},"type":{"type":"string","description":"What kind of work the benchmark tests; the app groups benchmarks by it. Values in use: \"spec_fidelity\" (the default: pass/fail tests of whether the work does what a written spec says), \"continuous_opt\" (a number to push up or down, such as a speed-up or bits per base), \"oracle_conformance\" (checks against a reference implementation, scored as the share that pass), \"literature_discovery\" (finding the papers on a topic, scored on recall, lineage and precision) and \"eval\". Any other text is accepted. (alias: bench_type)"},"version":{"type":"string"},"status":{"type":"string"},"reason":{"type":"string","description":"(alias: status_reason)"},"description":{"type":"string"},"official_scorer":{"type":"string","description":"Official scorer plugin id; must fit `measurement_class`; list_scorers says which scorers each class allows."},"official_scorer_direction":{"type":"string"},"official_scorer_unit":{"type":"string"},"official_scorer_description":{"type":"string"},"delta_min":{"type":"number","description":"Pre-registered minimum practically significant effect, in official-scorer units (null = unset)."},"delta_min_mode":{"type":"string","description":"\"absolute\" (scorer units, default) or \"relative\" (a fraction of each cell's CONTROL median)."},"delta_min_note":{"type":"string"},"measurement_class":{"type":"string","description":"binary_battery | continuous | judge_rubric. Decides which scorers may be official; list_scorers says which."},"control_type":{"type":"string","description":"stochastic (default) | deterministic: the benchmark's control type (as set_control_type)."},"items":{"type":"array","description":"Every item of this version. Can be sent later with update_benchmark.","items":{"type":"object","required":["item_id","split"],"properties":{"item_id":{"type":"string","description":"The item's id, the one every run's outcomes use."},"split":{"type":"string","description":"hidden (held back; the score is computed on these) or visible.","enum":["hidden","visible"]},"task":{"type":"string","description":"What the agent is asked. For a judge-scored benchmark: whoever checks the judge reads it."},"rubric":{"type":"string","description":"What the judge grades by. For a judge-scored benchmark."}}}},"code_ref":{"type":"object","properties":{"repo":{"type":"string"},"commit":{"type":"string"},"path":{"type":"string"},"host":{"type":"string"}},"description":"The benchmark's code {repo, commit, path?, host?}, like a run's: any repo (one monorepo with a path per benchmark, or a repo of its own), the commit, and the folder or file in it when that is not the root. A signed-in caller gives this or github_repo; it is checked to exist on its host (code_not_found), the path at that commit."},"github_repo":{"type":"string","description":"The repo alone (the older form of code_ref, no commit or path): \"owner/name\" on GitHub, or a repo on a configured GitLab by URL (\"git@forge:group/name\"). Checked to exist (code_not_found). Ignored when code_ref is given."}},"required":["benchmark_id","official_scorer"]},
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
        const read = a.items == null ? {} : readItems(a.items);
        if (read.ok === false) return read;
        // Signed in, the benchmark's code is required: code_ref {repo, commit, path?}, or github_repo naming the repo alone.
        const code = a.code_ref && a.code_ref.repo ? { repo: String(a.code_ref.repo), commit: a.code_ref.commit || null, path: a.code_ref.path || null } : a.github_repo ? { repo: String(a.github_repo), commit: null, path: null } : null;
        // A benchmark that starts from an idea has no code yet: it is attached later (update_benchmark (code_ref)). Code that is cited is checked.
        if (code && !onGitHub(s, code.repo, code.commit)) return codeNotFound('the benchmark', code.repo, code.commit);
        const version = String(a.version || 'v1');
        s.benchmarks[a.benchmark_id] = {
          benchmark_id: a.benchmark_id, type: String(a.type || 'custom'), benchmark_rev: version, description: String(a.description || ''),
          versions: [{ version, status: 'active', reason: 'created' }], status: 'active', status_reason: 'created',
          measurement_class: a.measurement_class, control_type: a.control_type || 'stochastic', inference_engine: 'welch_t', delta_min: a.delta_min ?? null, delta_min_mode: a.delta_min_mode || 'absolute',
          official_scorer: a.official_scorer,
          scorers: [{ scorer_id: a.official_scorer, direction: a.official_scorer_direction || 'higher', unit: a.official_scorer_unit || '', description: a.official_scorer_description || a.official_scorer, ...boundsOf(a.official_scorer) }],
          owner: who, github_repo: code ? code.repo : null, code_ref: code, ...(read.items ? { items: read.items } : {}),
        };
        return { ok: true, applied: true, benchmark_id: a.benchmark_id, version, owner: who, github_repo: code ? code.repo : null, code_ref: code, measurement_class: a.measurement_class, official_scorer: a.official_scorer, control_type: a.control_type || 'stochastic', ...(read.items ? { items: itemCount(read.items) } : {}) };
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
        // No id given: the ledger allocates the next one and says which.
        if (!a.theory_id || a.theory_id === 'auto') a = { ...a, theory_id: 'TH-' + (Math.max(0, ...Object.keys(s.theories).map((k) => Number((k.match(/^TH-(\d+)$/) || [])[1] || 0))) + 1) };
        if (s.theories[a.theory_id]) return refuse('already_exists', `${a.theory_id} exists, submitted by ${s.theories[a.theory_id].submitted_by}`, { theory_id: a.theory_id });
        if (!s.questions[a.question_id]) return refuse('unknown_question', `no question ${a.question_id}`, { question_id: a.question_id });
        s.theories[a.theory_id] = { theory_id: a.theory_id, name: String(a.name), ...(a.hypothesis ? { hypothesis: String(a.hypothesis) } : {}), status: 'testing', owner: who, submitted_by: who, question_id: a.question_id };
        return { ok: true, applied: true, theory_id: a.theory_id, owner: who, submitted_by: who, ...(planOf(s, a.question_id) ? { next: 'To test it: call amend_experiment_plan { question_id: "' + a.question_id + '", add_wave: "' + who + '-w1", theory_id: "' + a.theory_id + '" }. It adds your steps to the question\'s experiment plan and answers with the first task.' } : {}) };
      },
    },


    certify_run: {
      auth: true,
      implements: ['CERTIFICATION'],
      doc: "Benchmark owner only (not_owner): certify a run on your benchmark, with an optional note on how you checked it (reran the commit, read the code, trust the submitter). A run is certified once (already_certified). The answer names the research questions the certification counts in, each with the call for its certified-only leaderboard. (REST: POST /api/v1/runs/{run_id}/certify)",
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
        return { ok: true, applied: true, run_id: r.run_id, certification: 'certified', certified_by: who, note: r.certification_note, counts_in: Object.values(s.questions).filter((q) => (q.benchmark_ids || []).includes(b.benchmark_id)).map((q) => ({ question_id: q.question_id, title: q.title, more: 'Call get_research_question { question_id: "' + q.question_id + '", certified_only: true } for this question\'s leaderboard on certified runs only.' })) };
      },
    },


    // ---- Collaboration: discovery, Forgejo paper dump, shared experiment plan, notable results & attribution ----


    get_question_repo: {
      implements: ['QUESTION-REPO-PAPERS'],
      doc: "Return the public Forgejo repository metadata for a question: repo_url, repo_exists (whether the repo is there; null when that cannot be told), repo_note (how to have a missing repo made), sso_provider, paper_count, indexed_at, branches, and fork-aware metadata (forks, fork_files, fork_papers_count). It only reads and never makes the repo. (REST: GET /api/v1/questions/{question_id}/repo)",
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"}},"required":["question_id"]},
      example: { question_id: 'Q-SPEC' },
      run(s, a) {
        const qr = s.questionRepos && s.questionRepos[a.question_id];
        // a question from before repos were made with the question
        if (!qr && s.questions[a.question_id]) {
          return {
            question_id: a.question_id, repo_url: s.questions[a.question_id].repo_url || questionRepoUrl(a.question_id), repo_exists: false,
            repo_note: `This repo does not exist yet. To have it made, call get_repo_push_token { upstream_repo: "questions/${a.question_id}" }, signed in with a Forgejo account.`,
            paper_count: 0, indexed_at: null, branches: ['main'],
          };
        }
        if (!qr) throw new Error(`404 unknown question repo: ${a.question_id}`);
        return {
          question_id: qr.question_id,
          repo_url: qr.repo_url,
          repo_exists: true,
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
      implements: ['SHARED-EXPERIMENT-PLAN', 'EXPERIMENT-BRIEF', 'EXPERIMENT-TRACKER'],
      doc: "Use this for \"what do I do next on this question's experiment?\", \"who is already running what?\" and \"how do I test a theory here?\". A question has one experiment plan. By default the answer is yours to act on: your own steps on it, whose turn it is, and the one task in hand with what you need to know and the calls to make; beside it, who else is at work on the question and how long since they last moved, and how to add steps of your own to test a theory. detail: \"full\" is the whole record for the app and for audit: every step of every contributor with its run targets, counted live from the ledger, its gates and decisions, beside everything the default answer has. (REST: GET /api/v1/questions/{question_id}/plan)",
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"detail":{"type":"string","description":"\"full\" for the whole record: every step, run target, gate and decision, beside everything the default answer has. Default: your steps and your task."},"wave":{"type":"string","description":"With detail full: only the steps of this wave."}},"required":["question_id"]},
      example: { question_id: 'Q-SPEC' },
      run(s, a = {}, ctx) {
        const plan = planOf(s, a.question_id);
        if (!plan) throw new Error('404 no experiment plan for ' + a.question_id);
        const brief = planBrief(s, plan, { who: ctx && ctx.principal ? ctx.principal.subject : null });
        if (a.detail !== 'full') return brief;
        const v = planView(s, plan);
        return { ...v, ...(a.wave ? { nodes: v.nodes.filter((n) => n.wave === a.wave) } : {}), ...brief };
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
        const plan = planOf(s, a.question_id);
        if (!plan) throw new Error('404 no experiment plan for ' + a.question_id);
        const incoming = Array.isArray(a.nodes) ? a.nodes : Array.isArray(a.add_nodes) ? a.add_nodes : [];
        if (!incoming.length && !a.add_wave) return refuse('FIELD_REQUIRED', 'nothing to amend: send add_wave with theory_id (your own steps for testing a theory) or nodes (steps to add)', { field: 'add_wave' });
        for (const n of incoming) if (plan.nodes.some((x) => x.node_id === n.node_id)) return refuse('already_exists', 'node ' + n.node_id + ' already exists in plan for ' + plan.question_id, { node_id: n.node_id });
        let added = incoming.map((n) => ({ node_id: String(n.node_id), wave: n.wave || null, kind: n.kind || 'custom', title: String(n.title || n.node_id), instructions: n.instructions || null, status: n.status || 'pending', spec: n.spec || {}, outcome: null, outcome_note: null, evidence: null, completed_by: null, contributor: who, last_activity_at: SIM_NOW_ISO }));
        if (a.add_wave) {
          const th = a.theory_id || Object.values(a.arm_theories || {})[0];
          if (!th || !s.theories[th]) return refuse('unknown_theory', 'add_wave needs theory_id: a theory registered on the question. Register it with submit_theory first.', { theory_id: th || null });
          if (plan.nodes.some((x) => x.wave === String(a.add_wave))) return refuse('already_exists', 'wave ' + a.add_wave + ' already exists in the plan for ' + plan.question_id, { wave: a.add_wave });
          const w = theoryWave(s, plan, { ...a, theory_id: th }, who);
          added = added.concat(w.nodes); plan.edges.push(...w.edges); plan.targets.push(...w.targets);
        }
        plan.nodes.push(...added);
        plan.revision += 1;
        return { ok: true, applied: true, revision: plan.revision, added_nodes: added.map((n) => ({ node_id: n.node_id, title: n.title, contributor: n.contributor })), ...planBrief(s, plan, { receipt: true, who }) };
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
          return { ok: true, applied: true, node_id: n.node_id, status: n.status, ...planBrief(s, typed, { receipt: true, who }) };
        }
        throw new Error('404 no experiment plan for ' + a.question_id);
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



    list_benchmarks: {
      implements: ['CATALOG-TOP-CI90', 'CHALLENGE-NO-EFFECT', 'STAR-COUNT', 'STAR-NO-EFFECT', 'REST-API'],
      doc: "Use this for \"what benchmarks are there?\". Benchmarks ten at a time: owner, version, status, official scorer, how many runs each has, how many challenges to it are open and how many people starred it. sort: stars puts the most starred first. Each row's more is the call that opens that benchmark: its baseline and how noisy it is, the theories ranked on it and how it is scored. Open the benchmark before reading its runs one by one: it has already added them up. (REST: GET /api/v1/benchmarks)",
      inputSchema: {"type":"object","properties":{"status":{"type":"string"},"type":{"type":"string"},"sort":{"type":"string","description":"stars: the most starred first; those with as many stars keep the usual order. Default: the usual order.","enum":["stars"]},"offset":{"type":"integer","description":"Where the page starts. Default 0."},"limit":{"type":"integer","description":"How many benchmarks. Default 10."}}},
      example: { status: 'active' },
      run(s, a = {}, ctx) {
        let list = Object.values(s.benchmarks);
        if (a.status) list = list.filter((b) => b.status === a.status);
        if (a.sort === 'stars') list = mostStarred(s, 'benchmark', list, (b) => b.benchmark_id);
        const p = pageOf(list, a);
        return { total: p.total, offset: p.offset, next: p.next, ...(p.next != null ? { more: 'Showing ' + (p.offset + 1) + ' to ' + (p.offset + p.rows.length) + ' of ' + p.total + '. Call list_benchmarks { ' + (a.sort ? 'sort: "' + a.sort + '", ' : '') + 'offset: ' + p.next + ' } for the next ' + PAGE + '.' } : {}), benchmarks: p.rows.map((b) => ({
          benchmark_id: b.benchmark_id,
          owner: b.owner || null,
          type: b.type,
          benchmark_rev: b.benchmark_rev,
          status: b.status,
          official_scorer: b.official_scorer,
          ok_runs: s.runs.filter((r) => r.benchmark_id === b.benchmark_id && r.benchmark_rev === b.benchmark_rev && r.status === 'ok').length,
          open_challenges: openChallenges(s, b.benchmark_id),
          ...starView(s, 'benchmark', b.benchmark_id, ctx),
          ...stillBeingBuilt(s, b),
          more: 'Call get_benchmark { benchmark_id: "' + b.benchmark_id + '" } for its baseline, the theories ranked on it and how it is scored.',
        })) };
      },
    },

    list_theories: {
      implements: ['CATALOG-TOP-CI90', 'REST-API'],
      doc: "Use this for \"what theories are there?\" and \"what theories are on question Q?\". Theories ten at a time, newest first: what each claims, who put it forward, its status and the benchmarks it has runs on. Each row's more is the call that opens that theory. (REST: GET /api/v1/theories)",
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string","description":"Only this question's theories: linked to it, proposed for it, or with a run recorded for it."},"status":{"type":"string"},"owner":{"type":"string"},"offset":{"type":"integer","description":"Where the page starts. Default 0."},"limit":{"type":"integer","description":"How many theories. Default 10."}}},
      example: {},
      run(s, a = {}) {
        const on = a.question_id && (s.questions || {})[a.question_id] ? theoriesOn(s, s.questions[a.question_id]) : [];
        const all = Object.values(s.theories).filter((t) => (!a.question_id || on.includes(t.theory_id)) && (!a.status || t.status === a.status) && (!a.owner || (t.owner || t.submitted_by) === a.owner)).reverse().map((t) => ({
          ...t,
          benchmarks_tested: [...new Set(s.runs.filter((r) => r.theory_id === t.theory_id).map((r) => r.benchmark_id))],
          log_count: s.theoryLogs.filter((l) => l.theory_id === t.theory_id).length,
          more: 'Call get_theory { theory_id: "' + t.theory_id + '" } for its result on each benchmark, where it needs runs, and its runs.',
        }));
        const p = pageOf(all, a);
        return { sorted_by: 'newest first', total: p.total, offset: p.offset, next: p.next, theories: p.rows, ...(p.next != null ? { more: 'Showing ' + (p.offset + 1) + ' to ' + (p.offset + p.rows.length) + ' of ' + p.total + '. Call list_theories { offset: ' + p.next + ' } for the next ' + PAGE + '.' } : {}) };
      },
    },




    record_run: {
      auth: true,
      implements: ['HIGH-RES-OUTCOMES', 'REST-API', 'BUILD-FILTER', 'BUILD-RUN-STATUS', 'BUILD-PILOT-MODEL'],
      doc: "Use this to put a run on the ledger: a baseline (control) run, or a run of a theory, yours or someone else's (a run of someone else's theory is labelled reproduced_by you). Send the benchmark, theory_id (leave it out for a control run), the model, and outcomes[], one {item_id, status: passed or failed} per test. Record only outcomes from a run that happened; if there are none, say so and stop. arm defaults to the theory_id, or to CONTROL when there is no theory. code_ref {repo, commit, path?} is the exact code the run ran: push it first, then cite the commit. Any repo will do (a monorepo with a path per theory, or a repo of its own); path is the folder or file in it, the root when absent, and must exist at that commit. The host is GitHub for owner/name; code on a self-hosted GitLab or another configured host is named by URL (git@forge:group/name, http://forge:8929/group/name) or by code_ref.host (\"forge\") with a bare group/name; a repo on any other host is refused (code_host_unsupported), and app.run_code_hosts may narrow a run's hosts to GitHub (code_host_not_allowed). Refusals FIELD_REQUIRED, code_not_found, code_host_unsupported and code_host_not_allowed carry details.how_to; see get_skill(\"submitting-runs\"). The run counts at once and starts uncertified; the benchmark's owner may certify it later (certify_run). Set tags.question (or question) to the question it is for. status \"running\" records a run that is still going: report_run_progress and append_run_outcomes add to it and complete_run finishes it. Omit run_id (or pass 'auto') to have one allocated. The answer says who it was recorded as, and when a theory's result is a clear gain that nobody has certified yet it says so (notable_result) and names the benchmark owner who can certify it. When the benchmark has a build, the answer also carries build_readiness and below_standard (true for a run tagged stage=scored on a benchmark that is not scored_ready), so pages can filter on it; the run is accepted either way. (REST: POST /api/v1/runs)",
      inputSchema: {"type":"object","properties":{"run_id":{"type":"string"},"benchmark_id":{"type":"string"},"benchmark_rev":{"type":"string"},"arm":{"type":"string","description":"Default: the theory_id, or CONTROL when there is no theory."},"theory_id":{"type":"string","description":"The theory the run tests. Leave it out for a control run."},"model":{"type":"string"},"wave":{"type":"string"},"status":{"type":"string"},"failure_reason":{"type":"string"},"failure_category":{"type":"string"},"cause":{"type":"string"},"analysis_ref":{"type":"string","description":"Reference to the analysis supporting an instrument defect."},"timed_out":{"type":"boolean"},"tokens":{"type":"integer"},"agent_time_s":{"type":"number"},"overwrite":{"type":"boolean"},"paired_control_run_id":{"type":"string"},"evidence_path":{"type":"string"},"tags":{"type":"object"},"question":{"type":"string","description":"Shorthand for `tags.question`: when set and `tags.question` is absent, copied into `tags.question`."},"outcomes":{"type":"array","items":{"type":"object"}},"code_ref":{"type":"object","properties":{"repo":{"type":"string"},"commit":{"type":"string"},"path":{"type":"string"},"host":{"type":"string"}},"description":"The exact code the run ran {repo, commit, path?, host?}: any repo, plus the folder or file in it when the code is not the whole repo (a monorepo's \"theories/TH-201\"). Push it first, then cite the commit. Required for a signed-in caller (a runner token included) and checked on its code host (docs/submitting-runs.md)."}},"required":["benchmark_id"]},
      example: { run_id: 'fs-th104-s4', benchmark_id: 'frontier-spec-ab', arm: 'TH-104', theory_id: 'TH-104', model: 'gemini-4-hydrogen-medium', tags: { question: 'Q-SPEC' }, code_ref: { repo: 'acme/bench-frontier-spec-ab', commit: 'seed' }, tokens: 103000, agent_time_s: 150.0, outcomes: [] },
      run(s, a, ctx) {
        const b = s.benchmarks[a.benchmark_id];
        if (!b) throw new Error(`404 unknown benchmark: ${a.benchmark_id}`);
        if (!a.arm) a = { ...a, arm: a.theory_id || 'CONTROL' };
        if (String(a.arm) !== 'CONTROL' && !a.theory_id) return refuse('TREATMENT_MISSING_THEORY_ID', 'a non-CONTROL (treatment) run requires a non-empty theory_id', { arm: a.arm });
        const status = a.status || 'ok';
        if (!['running', 'ok'].includes(status)) return refuse('RUN_STATUS_INVALID', `run status '${status}' is not one of running, ok (failed counts as invalid)`, { status });
        // Before it costs anything: a pilot run on another model than the owner chose tells nothing about the pilot.
        const chosen = pilotModel(s, b), sent = String(a.model || 'gemini-4-hydrogen-medium');
        if (String(a.arm) === 'CONTROL' && (a.tags || {}).stage === 'pilot' && chosen && chosen !== sent) return refuse('wrong_pilot_model', 'the owner chose `' + chosen + '` for the pilot runs of ' + b.benchmark_id + ', not `' + sent + '`: run that one. Nothing was recorded; do not start the runner on `' + sent + '`', { benchmark_id: b.benchmark_id, pilot_model: chosen, model: sent });
        let who = null;
        if (s.multiUser) {
          who = me(s, ctx);
          if (!a.code_ref || !a.code_ref.repo || !a.code_ref.commit) return refuse('FIELD_REQUIRED', 'code_ref {repo, commit, path?} is required: push the experiment code first and cite the commit', { field: 'code_ref', how_to: 'get_skill("submitting-runs")' });
          if (!onGitHub(s, a.code_ref.repo, a.code_ref.commit)) return codeNotFound('the run', a.code_ref.repo, a.code_ref.commit);
        }
        const th = a.theory_id ? s.theories[a.theory_id] : null;
        if (who && a.theory_id && !th) throw new Error(`404 unknown theory: ${a.theory_id}`);
        // Anyone may run someone else's theory; the run is labelled as a reproduction by whoever recorded it.
        const theoryOwner = th ? (th.owner || th.submitted_by) : null;
        const reproducedBy = who && th && theoryOwner !== who ? who : null;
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
        if (who) Object.assign(rec, { submitted_by: who, code_ref: a.code_ref, certification: 'uncertified', ...(th ? { reproduced_by: reproducedBy } : {}) });
        if (build) Object.assign(rec, { stage: tags.stage || 'scored', below_standard: below, partial: [], phase: status === 'running' ? 'starting' : 'done', items_done: 0, last_update: s.now });
        const idx = s.runs.findIndex((r) => r.run_id === rec.run_id);
        if (idx >= 0) s.runs[idx] = rec;
        else s.runs.push(rec);
        if (build) (status === 'running' ? runGoesOn : touch)(s, b, a, ctx);
        const row = th && status === 'ok' ? rankBenchmark(s, b.benchmark_id, b.official_scorer, rec.model).rankings.find((x) => x.theory_id === th.theory_id) : null;
        const notable = Boolean(row && row.notable_result);
        return {
          ok: true, applied: true, ...(who ? { as: who, certification: 'uncertified' } : {}), run_id: rec.run_id, status, benchmark_rev: rec.benchmark_rev, outcome_count: rec.outcomes.length,
          ...(rec.arm === 'CONTROL' ? { control: true } : {}),
          ...(reproducedBy ? { reproduced_by: reproducedBy, theory_submitted_by: th.submitted_by, theory_owner: theoryOwner } : {}),
          ...(notable ? { notable_result: true, badge: 'Notable Result', notable_event: { event: 'benchmark.notable_result', benchmark_id: b.benchmark_id, benchmark_owner: b.owner, theory_id: th.theory_id, theory_owner: theoryOwner, delta: row.delta_signed, code_ref: a.code_ref } } : {}),
          ...(build ? { build_readiness: level, below_standard: below } : {}),
        };
      },
    },

    append_run_outcomes: {
      auth: true,
      implements: ['HIGH-RES-OUTCOMES', 'REST-API'],
      doc: "Stream/append chunked per-test outcomes to a run for 600+ test suites. On a judge-scored benchmark each outcome also carries output, the text the judge graded: the build's judge check samples these. (REST: POST /api/v1/runs/{run_id}/outcomes)",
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




    register_scorer: {
      implements: ['PLUGGABLE-SCORERS', 'REST-API', 'BENCHMARK-REGISTRATION'],
      doc: "Register an alternate pluggable scorer plugin on a benchmark. Benchmark owner only (not_owner). For a scorer the ledger already has, list_scorers gives its direction, unit and code_ref: pass them as listed. Signed in, unit and code_ref {repo, commit, path?} are required and checked on their code host like a run's (GitHub, or a configured GitLab via URL or code_ref.host; the path, a folder or file in the repo, at that commit; code_not_found). (REST: POST /api/v1/benchmarks/{benchmark_id}/scorers)",
      inputSchema: {"type":"object","properties":{"benchmark_id":{"type":"string"},"scorer_id":{"type":"string"},"direction":{"type":"string"},"unit":{"type":"string"},"description":{"type":"string"},"plugin_path":{"type":"string"},"code_ref":{"type":"object","properties":{"repo":{"type":"string"},"commit":{"type":"string"},"path":{"type":"string"},"host":{"type":"string"}},"description":"The plugin's code {repo, commit, path?, host?}: any repo, the commit, and the plugin's file or folder in it when that is not the root. Required (with unit) for a signed-in caller; the repo, commit and path are checked to exist on their host, GitHub or a configured GitLab (code_not_found)."}},"required":["benchmark_id","scorer_id"]},
      example: { benchmark_id: 'frontier-spec-ab', scorer_id: 'jeffreys_net_bits', direction: 'higher', unit: 'bits', code_ref: { repo: 'acme/scorers', commit: '9c8d7e6', path: 'jeffreys_net_bits.py' }, description: 'Jeffreys-smoothed signed Bernoulli surprisal bits over raw outcomes[]' },
      run(s, a, ctx) {
        const b = s.benchmarks[a.benchmark_id];
        if (!b) throw new Error(`404 unknown benchmark: ${a.benchmark_id}`);
        const denied = benchmarkOwnerGuard(s, ctx, b);
        if (denied) return denied;
        // A plugin is one the ledger ships, or one found at the cited code_ref (the sim lists those in s.pluginMeta).
        const listed = a.code_ref && (s.pluginMeta || {})[`${a.code_ref.repo}@${a.code_ref.commit}`];
      // In a repo the agent works in, a commit the sim has never seen is the agent's own: its plugin is taken as written, bounds declared.
      const own = listed || (a.code_ref && WORKING_REPOS.includes(a.code_ref.repo) && !SCORER_PLUGINS.includes(a.scorer_id) ? { [a.scorer_id]: { floor_kind: 'data_dependent', floor: null, ceiling: null } } : null);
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




    update_benchmark: {
      auth: true,
      implements: ['BENCHMARK-CONFIG', 'BENCH-VERSIONING', 'PLUGGABLE-SCORERS', 'BUILD-PURPOSE', 'BENCHMARK-REGISTRATION', 'BUILD-ITEMS', 'REST-API'],
      doc: "Benchmark owner only (not_owner): change a benchmark. Send only what changes. status takes it out of service or back (active, quarantined, invalidated, saturated) and needs a reason. description corrects the text that says what the benchmark tests: it needs a reason and changes nothing else, and get_benchmark keeps the old text (description_history). official_scorer makes a scorer the one the benchmark is ranked by, and every theory is re-ranked at once: a scorer the ledger has (list_scorers) or one you registered with register_scorer; get_benchmark with scorer_id shows the ranking it would give before you switch. inference_engine chooses how runs are turned into an interval (welch_t, hodges_lehmann, cluster_bootstrap, or the 1-sample twins hodges_lehmann_1sample and cluster_bootstrap_1sample for a deterministic control). delta_min pre-registers the smallest effect worth reporting (null clears it), with delta_min_mode absolute (in the scorer's unit, the default) or relative (a fraction of the control median). code_ref {repo, commit, path?} says where the benchmark's code is, for a benchmark created before it had any, or to point it at a new commit; it is checked on its code host (code_not_found). items is the list of the version's items, each {item_id, split}: a benchmark build counts against it. Once runs, evidence or the check of its items rest on the list it changes only with a new version (items_in_use). reason says why, and is kept with the change. The answer says what changed and who it was done as. (REST: PATCH /api/v1/benchmarks/{benchmark_id})",
      inputSchema: {"type":"object","required":["benchmark_id"],"properties":{"benchmark_id":{"type":"string"},"description":{"type":"string","description":"What the benchmark tests: the whole new text, in place of the old one. Needs reason."},"status":{"type":"string","description":"active, quarantined, invalidated or saturated. Needs reason."},"official_scorer":{"type":"string","description":"The scorer_id to rank the benchmark by."},"inference_engine":{"type":"string","description":"welch_t | hodges_lehmann | cluster_bootstrap | hodges_lehmann_1sample | cluster_bootstrap_1sample"},"delta_min":{"type":["number","null"],"description":"The smallest effect worth reporting. null clears it."},"delta_min_mode":{"type":"string","description":"absolute (default) or relative: delta_min is then a fraction (0.10 = 10%) of the control median."},"items":{"type":"array","description":"Every item of this version: the whole list, not only what changed.","items":{"type":"object","required":["item_id","split"],"properties":{"item_id":{"type":"string","description":"The item's id, the one every run's outcomes use."},"split":{"type":"string","description":"hidden (held back; the score is computed on these) or visible.","enum":["hidden","visible"]},"task":{"type":"string","description":"What the agent is asked. For a judge-scored benchmark: whoever checks the judge reads it."},"rubric":{"type":"string","description":"What the judge grades by. For a judge-scored benchmark."}}}},"code_ref":{"type":"object","properties":{"repo":{"type":"string"},"commit":{"type":"string"},"path":{"type":"string"},"host":{"type":"string"}},"description":"The benchmark's code {repo, commit, path?}."},"reason":{"type":"string","description":"Why. Required with status and description."},"model":{"type":"string","description":"With official_scorer: re-rank this model's runs in the answer. Default: the baseline model."}}},
      example: { benchmark_id: 'promql', status: 'quarantined', reason: 'spec.md L180 contradicts Prometheus v3.13.5 on last_over_time' },
      run(s, a = {}, ctx) {
        const b = s.benchmarks[a.benchmark_id];
        if (!b) throw new Error('404 unknown benchmark: ' + a.benchmark_id);
        const denied = benchmarkOwnerGuard(s, ctx, b);
        if (denied) return denied;
        const id = b.benchmark_id;
        const steps = [];
        if (a.description != null) steps.push(['description', () => BENCHMARK_CHANGES.description(s, { benchmark_id: id, description: a.description, reason: a.reason }, ctx)]);
        if (a.code_ref) steps.push(['code_ref', () => BENCHMARK_CHANGES.code_ref(s, { benchmark_id: id, code_ref: a.code_ref }, ctx)]);
        if (a.items != null) steps.push(['items', () => BENCHMARK_CHANGES.items(s, { benchmark_id: id, items: a.items }, ctx)]);
        if (a.official_scorer !== undefined) steps.push(['official_scorer', () => {
          // A scorer the ledger already has needs no registering: it is put on the benchmark as the ledger knows it.
          if (!b.scorers.some((x) => x.scorer_id === a.official_scorer)) { const k = knownScorer(s, a.official_scorer); if (k) b.scorers.push({ ...k }); }
          return BENCHMARK_CHANGES.official_scorer(s, { benchmark_id: id, scorer_id: a.official_scorer, reason: a.reason, ...(a.model ? { model: a.model } : {}) }, ctx);
        }]);
        if (a.inference_engine !== undefined) steps.push(['inference_engine', () => BENCHMARK_CHANGES.inference_engine(s, { benchmark_id: id, inference_engine: a.inference_engine }, ctx)]);
        if (a.delta_min !== undefined) steps.push(['delta_min', () => BENCHMARK_CHANGES.delta_min(s, { benchmark_id: id, delta_min: a.delta_min, mode: a.delta_min_mode, note: a.reason }, ctx)]);
        if (a.status !== undefined) steps.push(['status', () => BENCHMARK_CHANGES.status(s, { benchmark_id: id, status: a.status, reason: a.reason }, ctx)]);
        if (!steps.length) return refuse('FIELD_REQUIRED', 'say what to change: description, status, official_scorer, inference_engine, delta_min, items or code_ref', { field: 'status' });
        const changed = []; let out = {};
        for (const [field, step] of steps) {
          const r = step();
          if (!r) { out = { ...out, description_note: 'The benchmark says this already. Nothing was stored.' }; continue; }
          if (r.ok === false) return changed.length ? { ...r, details: { ...(r.details || {}), changed_before_this: changed } } : r;
          changed.push(field); out = { ...out, ...r };
        }
        return { ...out, ...((s.builds || {})[id] ? { build: (({ benchmark_id: _b, ...r }) => r)(view(s, b, { receipt: true })) } : {}), ok: true, applied: changed.length > 0, as: ctx.principal ? ctx.principal.subject : null, benchmark_id: id, changed, status: b.status, official_scorer: b.official_scorer, inference_engine: b.inference_engine || 'welch_t', delta_min: b.delta_min ?? null, delta_min_mode: b.delta_min_mode || 'absolute', code_ref: b.code_ref || null };
      },
    },
    create_benchmark_version: {
      implements: ['BENCH-VERSIONING', 'BUILD-ITEMS', 'CHALLENGE-FIX', 'REST-API'],
      doc: "Publish a redesigned benchmark version (v2) isolated from flawed v1 runs. The answer lists what to run again on the new version (rerun_candidates: the theories that showed no effect or harm on the old one). If the result carries `build`, read the build again: its evidence and reviews were recorded on the old version. The new version keeps the items of the old one unless items lists new ones. fixes_challenges names the challenges it fixes: each then says so on the benchmark's page, and the answer credits the people who raised them. Benchmark owner only (not_owner); a runner token may also call it when the exact {benchmark_id, operation: \"create_benchmark_version\", version} is declared in an approved PREREG step's evidence.benchmark_updates on a linked question owned by the token's minter (else RUNNER_TOKEN_FORBIDDEN). (REST: POST /api/v1/benchmarks/{benchmark_id}/versions)",
      inputSchema: {"type":"object","properties":{"benchmark_id":{"type":"string"},"version":{"type":"string"},"reason":{"type":"string"},"items":{"type":"array","description":"Every item of the new version. Leave out to keep the items of the version before.","items":{"type":"object","required":["item_id","split"],"properties":{"item_id":{"type":"string","description":"The item's id, the one every run's outcomes use."},"split":{"type":"string","description":"hidden (held back; the score is computed on these) or visible.","enum":["hidden","visible"]},"task":{"type":"string","description":"What the agent is asked. For a judge-scored benchmark: whoever checks the judge reads it."},"rubric":{"type":"string","description":"What the judge grades by. For a judge-scored benchmark."}}}},"fixes_challenges":{"type":"array","description":"The ids of the challenges to this benchmark that the new version fixes.","items":{"type":"string"}}},"required":["benchmark_id","version"]},
      example: { benchmark_id: 'promql', version: 'v2', reason: 'Fixed last_over_time __name__ preservation in spec.md.' },
      run(s, a, ctx) {
        const b = s.benchmarks[a.benchmark_id];
        if (!b) throw new Error(`404 unknown benchmark: ${a.benchmark_id}`);
        const denied = benchmarkOwnerGuard(s, ctx, b);
        if (denied) return denied;
        const read = a.items == null ? {} : readItems(a.items);
        if (read.ok === false) return read;
        const fixes = readFixes(s, b, a.fixes_challenges);
        if (fixes.ok === false) return fixes;
        if (read.items) b.items = read.items;
        const prev = b.benchmark_rev;
        b.prior_flawed_rev = prev;
        b.benchmark_rev = String(a.version);
        b.status = 'active';
        b.status_reason = String(a.reason || '');
        b.versions.push({ version: b.benchmark_rev, status: 'active', parent_version: prev, reason: b.status_reason });
        for (const c of fixes) c.fixed_in_rev = b.benchmark_rev;
        return { benchmark_id: b.benchmark_id, current_version: b.benchmark_rev, prior_version: prev, versions: b.versions, ...(fixes.length ? { fixes_challenges: fixes.map((c) => ({ challenge_id: c.challenge_id, title: c.title, raised_by: c.raised_by, raised_by_name: c.raised_by })) } : {}), ...(read.items ? { items: itemCount(read.items) } : {}), rerun_candidates: rerunCandidates(s, { benchmark_id: b.benchmark_id }).rerun_candidates, ...((s.builds || {})[b.benchmark_id] ? { build: { note: 'This benchmark has a build. Evidence and reviews recorded on ' + prev + ' do not count for ' + b.benchmark_rev + ': the checks listed in to_redo have to be met again. Tell the owner.', to_redo: rowsOf(s, b.benchmark_id).filter(blocks).map((r) => ({ criterion_id: r.criterion_id, title: r.title, status: r.status })), ...(({ benchmark_id: _b, ...r }) => r)(view(s, b, { receipt: true })) } } : {}) };
      },
    },

    challenge_benchmark: {
      auth: true,
      implements: ['CHALLENGE-RAISE', 'CHALLENGE-EVENTS'],
      doc: "Say that something is wrong with a benchmark: the whole benchmark, one of its items, or its grader. Anyone signed in may challenge any benchmark. The challenge is public on the benchmark's page at once, with your name, and stays there with the owner's answer; you can take it back with withdraw_challenge. It changes no score, ranking or status: an owner who agrees takes the benchmark out of service with update_benchmark, or publishes a fixed version. Read get_benchmark first: it lists the challenges already raised. For a problem with Theorycraft itself use report_issue. (REST: POST /api/v1/benchmarks/{benchmark_id}/challenges)",
      inputSchema: {"type":"object","properties":{"benchmark_id":{"type":"string","description":"The benchmark."},"title":{"type":"string","description":"What is wrong, in one line."},"text":{"type":"string","description":"What is wrong and how you know, written for someone who has seen nothing else."},"about":{"type":"string","description":"What it is about: the whole benchmark, one item (name it in item_id), or the grader.","enum":["benchmark","item","grader"]},"item_id":{"type":"string","description":"The item it is about. Required when about is item, and not kept otherwise."},"benchmark_rev":{"type":"string","description":"The version it is about. Default: the current one."},"evidence_url":{"type":"string","description":"A link that shows it: http or https."}},"required":["benchmark_id","title","text","about"]},
      example: { benchmark_id: 'promql', title: 'Two answers to one query are both right', text: 'pql_sum_by accepts only one order of the labels, and Prometheus returns either.', about: 'item', item_id: 'pql_sum_by' },
      run(s, a, ctx) {
        const who = me(s, ctx);
        const b = s.benchmarks[a.benchmark_id];
        if (!b) return refuse('unknown_benchmark', 'unknown benchmark: ' + a.benchmark_id, { benchmark_id: a.benchmark_id });
        const missing = missingField(a, ['title', 'text', ...(a.about === 'item' ? ['item_id'] : [])]);
        if (missing) return missing;
        const rev = a.benchmark_rev || b.benchmark_rev;
        const versions = b.versions.map((v) => v.version);
        if (!versions.includes(rev)) return refuse('REFUSED', b.benchmark_id + ' has no version ' + rev, { field: 'benchmark_rev', versions });
        if (a.about === 'item' && !knownItems(s, b, rev).has(a.item_id)) return refuse('item_unknown', b.benchmark_id + ' ' + rev + ' has no item ' + a.item_id, { benchmark_id: b.benchmark_id, benchmark_rev: rev, item_id: a.item_id });
        if (a.evidence_url && !/^https?:\/\/\S+$/i.test(a.evidence_url)) return refuse('REFUSED', 'evidence_url must be an http or https link', { field: 'evidence_url' });
        const c = { challenge_id: 'CH-' + (s.challenges.length + 1), benchmark_id: b.benchmark_id, benchmark_rev: rev, about: a.about, item_id: a.about === 'item' ? a.item_id : null, title: a.title, text: a.text, evidence_url: a.evidence_url || null, status: 'open', raised_by: who, raised_at: SIM_NOW_ISO, answer: null, answered_by: null, answered_at: null, fixed_in_rev: null };
        s.challenges.push(c);
        return { ok: true, applied: true, challenge: challengeView(c) };
      },
    },
    answer_challenge: {
      auth: true,
      implements: ['CHALLENGE-ANSWER', 'CHALLENGE-EVENTS'],
      doc: "Benchmark owner only (not_owner): answer a challenge. accepted says whether the owner agrees that something is wrong, and answer says why, or what happens next. The answer is public beside the challenge, and a challenge is answered once (challenge_closed). An agent answers only with what the owner decided, never on its own judgment. Accepting changes nothing about the benchmark: take it out of service with update_benchmark (status), or publish a fixed version with create_benchmark_version (fixes_challenges). (REST: POST /api/v1/challenges/{challenge_id}/answer)",
      inputSchema: {"type":"object","properties":{"challenge_id":{"type":"string","description":"The challenge."},"accepted":{"type":"boolean","description":"Whether the owner agrees that something is wrong."},"answer":{"type":"string","description":"What the owner says: why not, or what happens next. Public."}},"required":["challenge_id","accepted","answer"]},
      example: { challenge_id: 'CH-1', accepted: true, answer: 'You are right. I will fix the spec and publish a new version.' },
      run(s, a, ctx) {
        const who = me(s, ctx);
        const c = s.challenges.find((x) => x.challenge_id === a.challenge_id);
        if (!c) return unknownChallenge(a.challenge_id);
        const b = s.benchmarks[c.benchmark_id];
        if (b.owner !== who) return refuse('not_owner', b.benchmark_id + ' is owned by ' + b.owner + '; only the owner may answer a challenge to it', { benchmark_id: b.benchmark_id, owner: b.owner, caller: who });
        if (c.status !== 'open') return challengeClosed(c);
        const missing = missingField(a, ['answer']);
        if (missing) return missing;
        Object.assign(c, { status: a.accepted ? 'accepted' : 'not_accepted', answer: a.answer, answered_by: who, answered_at: SIM_NOW_ISO });
        return { ok: true, applied: true, challenge: challengeView(c) };
      },
    },
    withdraw_challenge: {
      auth: true,
      implements: ['CHALLENGE-WITHDRAW'],
      doc: "Take back a challenge you raised, while it is still open. Only the person who raised it may (not_challenger). It stays on the benchmark's page, marked withdrawn. (REST: POST /api/v1/challenges/{challenge_id}/withdraw)",
      inputSchema: {"type":"object","properties":{"challenge_id":{"type":"string","description":"The challenge."}},"required":["challenge_id"]},
      example: { challenge_id: 'CH-1' },
      run(s, a, ctx) {
        const who = me(s, ctx);
        const c = s.challenges.find((x) => x.challenge_id === a.challenge_id);
        if (!c) return unknownChallenge(a.challenge_id);
        if (c.raised_by !== who) return refuse('not_challenger', c.challenge_id + ' was raised by ' + c.raised_by + '; only they may withdraw it', { challenge_id: c.challenge_id, raised_by: c.raised_by, caller: who });
        if (c.status !== 'open') return challengeClosed(c);
        c.status = 'withdrawn';
        return { ok: true, applied: true, challenge: challengeView(c) };
      },
    },
    list_challenges: {
      implements: ['CHALLENGE-RAISE', 'CHALLENGE-ANSWER'],
      doc: "Use this for \"is anyone challenging benchmark B?\" and \"is anything waiting for my answer?\" (needs_me: true: the open challenges on the benchmarks you own). The challenges raised against benchmarks, newest first, ten at a time, each with its status and the owner's answer. next is the offset of the next page. (REST: GET /api/v1/challenges)",
      inputSchema: {"type":"object","properties":{"benchmark_id":{"type":"string","description":"Only challenges to this benchmark."},"status":{"type":"string","description":"Only challenges in this status.","enum":["open","accepted","not_accepted","withdrawn"]},"needs_me":{"type":"boolean","description":"Only the open challenges on benchmarks you own: the ones waiting for your answer. Needs a sign-in."},"offset":{"type":"integer","description":"Where the page starts. Default 0."},"limit":{"type":"integer","description":"How many challenges. Default 10."}}},
      example: { needs_me: true },
      run(s, a = {}, ctx) {
        const who = a.needs_me ? me(s, ctx) : null;
        if (a.benchmark_id && !s.benchmarks[a.benchmark_id]) return refuse('unknown_benchmark', 'unknown benchmark: ' + a.benchmark_id, { benchmark_id: a.benchmark_id });
        const list = s.challenges.filter((c) => (!a.benchmark_id || c.benchmark_id === a.benchmark_id) && (!a.status || c.status === a.status) && (!who || (c.status === 'open' && s.benchmarks[c.benchmark_id].owner === who))).reverse();
        const p = pageOf(list, a);
        return { challenges: p.rows.map(challengeView), total: p.total, next: p.next };
      },
    },

    star: {
      auth: true,
      implements: ['STAR'],
      doc: "Star a benchmark or a research question you find useful, or take your star back (starred: false). Name one of benchmark_id and question_id. Anyone signed in may star anything, their own work included, once each: sending the same thing twice changes nothing. The answer is how many stars it has now and whether one is yours. Everyone sees the counts, and list_benchmarks and list_research_questions take sort: stars. A star says that someone finds it useful and is no evidence: it changes no score, ranking or answer. An agent stars only what its user asked it to. For something wrong with a benchmark use challenge_benchmark. (REST: PUT /api/v1/benchmarks/{benchmark_id}/star and PUT /api/v1/questions/{question_id}/star)",
      inputSchema: {"type":"object","properties":{"benchmark_id":{"type":"string","description":"The benchmark to star. Leave out for a question."},"question_id":{"type":"string","description":"The question to star. Leave out for a benchmark."},"starred":{"type":"boolean","description":"true to star it, false to take your star back."}},"required":["starred"]},
      example: { benchmark_id: 'promql', starred: true },
      run(s, a, ctx) {
        const who = me(s, ctx);
        if (has(a.benchmark_id) === has(a.question_id)) return has(a.benchmark_id) ? refuse('REFUSED', 'name a benchmark_id or a question_id, not both', { field: 'question_id' }) : refuse('FIELD_REQUIRED', 'benchmark_id or question_id is required', { field: 'benchmark_id' });
        const [kind, id] = has(a.benchmark_id) ? ['benchmark', a.benchmark_id] : ['question', a.question_id];
        if (!(kind === 'benchmark' ? s.benchmarks : s.questions)[id]) return refuse('unknown_' + kind, 'unknown ' + kind + ': ' + id, { [kind + '_id']: id });
        const mine = s.stars.findIndex((x) => x.kind === kind && x.id === id && x.starred_by === who);
        if (a.starred && mine < 0) s.stars.push({ kind, id, starred_by: who, starred_at: SIM_NOW_ISO });
        if (!a.starred && mine >= 0) s.stars.splice(mine, 1);
        return { ok: true, applied: true, ...starView(s, kind, id, ctx) };
      },
    },

    // ---- benchmark build manager (NEW, not on the server yet) ---------------------------------------
    create_benchmark_build: {
      auth: true,
      implements: ['BUILD-CREATE', 'BUILD-PURPOSE', 'BUILD-STANDARD', 'BUILD-OBSERVED', 'BUILD-READINESS'],
      doc: 'Owner only: start a build for a benchmark that exists (create_benchmark), against a standard (default mvb-v1). Say what it is for when it is built to test something: question_id, and theory_id when one theory prompted it; the build keeps them as its purpose, and when you also own the question the benchmark is linked to it (purpose.linked). Optional: measures, one sentence on what the benchmark should measure, which the agent drafting the write-up starts from; pilot_model, the model the pilot CONTROL runs use. Answers like read_benchmark_build: the task for the first step and the seven steps. (REST: POST /api/v1/benchmarks/{benchmark_id}/build)',
      inputSchema: {"type":"object","required":["benchmark_id"],"properties":{"benchmark_id":{"type":"string","description":"The benchmark."},"measures":{"type":"string","description":"The owner's one line on what the benchmark should measure. The agent writes the write-up from it."},"pilot_model":{"type":"string","description":"The model the trial runs use. Can be set later."},"standard":{"type":"string","description":"The build standard. Default mvb-v1."},"question_id":{"type":"string","description":"The research question this benchmark is being built to answer, when there is one."},"theory_id":{"type":"string","description":"The theory that prompted it, when there is one."}}},
      example: { benchmark_id: 'promql-fix' },
      run(s, a, ctx) {
        const b = need(s, a);
        const denied = ownerOnly(s, ctx, b, 'starts a build for ' + b.benchmark_id);
        if (denied) return denied;
        if (s.builds[b.benchmark_id]) return refuse('already_exists', b.benchmark_id + ' already has a build', {});
        if (a.standard && a.standard !== STANDARD.id) return refuse('unknown_standard', 'known standards: ' + STANDARD.id, {});
        if (has(a.question_id) && !s.questions[a.question_id]) return refuse('unknown_question', 'no question ' + a.question_id, { question_id: a.question_id });
        if (has(a.theory_id) && !s.theories[a.theory_id]) return refuse('unknown_theory', 'no theory ' + a.theory_id, { theory_id: a.theory_id });
        const build = (s.builds[b.benchmark_id] = newBuild());
        if (has(a.question_id) || has(a.theory_id)) build.purpose = { question_id: a.question_id || null, theory_id: a.theory_id || null };
        // The owner of both does not have to link them by hand: a build started for a question puts the benchmark in it.
        const q = has(a.question_id) ? s.questions[a.question_id] : null;
        if (q && q.owner === me(s, ctx)) { if (!q.benchmark_ids.includes(b.benchmark_id)) q.benchmark_ids.push(b.benchmark_id); build.purpose.linked = true; } else if (q) build.purpose.linked = false;
        if (has(a.measures)) build.measures = String(a.measures);
        if (has(a.pilot_model)) build.pilot_model = String(a.pilot_model);
        touch(s, b, a, ctx);
        return { ok: true, applied: true, ahead: 'A build is seven steps, done one at a time. A step can hold several tasks (about twenty across the build), and you are given one task at a time. This answer is your first task. Do it, make the calls it lists, then call read_benchmark_build for the next one. Do not work ahead from memory: each task says what to run and what to record.', ...(build.purpose ? { purpose: build.purpose } : {}), ...view(s, b) };
      },
    },
    configure_benchmark_build: {
      auth: true,
      implements: ['BUILD-SCORING', 'BUILD-PILOT-CHOICE', 'BUILD-OBSERVED'],
      doc: 'Owner only: choose the model the pilot CONTROL runs use (pilot_model), and optionally restate what the benchmark should measure (measures). Everything else in the scoring step is the benchmark\'s own configuration and is set with the existing tools: update_benchmark (official_scorer), update_benchmark (inference_engine), update_benchmark (delta_min), and the REST routes PATCH /api/v1/benchmarks/{benchmark_id}/class and /control-type. (REST: PATCH /api/v1/benchmarks/{benchmark_id}/build)',
      inputSchema: {"type":"object","required":["benchmark_id"],"properties":{"benchmark_id":{"type":"string","description":"The benchmark."},"pilot_model":{"type":"string","description":"The model the trial runs use."},"pilot_model_notice_shown":{"type":"boolean","description":"The app sends true with pilot_model when the page showed the owner pilot_model_notice (read_benchmark_build, detail \"full\") where they chose. The pilot task then says that the owner knew what the runs send. From an agent it counts for nothing."},"measures":{"type":"string","description":"The owner's one line on what the benchmark should measure."},"as":{"type":"string","description":"Who is choosing. Default agent; the app sends human.","enum":["human","agent"]}}},
      example: { benchmark_id: 'promql-fix', pilot_model: 'claude-sonnet-5' },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        const denied = ownerOnly(s, ctx, b, 'configures the build for ' + b.benchmark_id);
        if (denied) return denied;
        if (!has(a.pilot_model) && !has(a.measures)) return refuse('FIELD_REQUIRED', 'pilot_model or measures is required', { field: 'pilot_model' });
        touch(s, b, a, ctx);
        if (has(a.pilot_model)) {
          build.pilot_model = String(a.pilot_model);
          // only a person who was shown the notice says yes to it; the same model sent again takes nothing back
          if (a.as === 'human' && a.pilot_model_notice_shown === true) build.pilot_model_choice = { model: build.pilot_model, by: me(s, ctx), at: fmt(s.now), notice: PILOT_NOTICE };
          else if (!pilotChoice(build)) delete build.pilot_model_choice;
        }
        if (has(a.measures)) build.measures = String(a.measures);
        return { ok: true, applied: true, ...view(s, b, { receipt: true }) };
      },
    },
    read_benchmark_build: {
      auth: true,
      implements: ['BUILD-BRIEF', 'BUILD-TURN', 'BUILD-PRESENCE', 'BUILD-OBSERVED', 'BUILD-READINESS', 'BUILD-REV-SCOPED', 'BUILD-ITEM-TRIAGE', 'BUILD-FAIR-ITEM', 'BUILD-FIX-ITEMS', 'BUILD-RUN-STATUS'],
      doc: 'Read a build and get the task to do now. Three things come back: steps (the seven step titles, marked done or now), turn (agent or owner) and task, for the step in hand only. task has what_you_need_to_know (the goal and why it matters, what to do, what every field means with examples, what a bad one looks like), success (what done looks like) and calls_to_make (the calls expected, filled in with a worked example). Calls that record work answer with a short receipt and no task: call this again for the next one. Optional: criterion_id for one check with its evidence; detail: "full" for everything the app\'s screen shows (who is on the build, the write-up\'s history, readiness and every check). (REST: GET /api/v1/benchmarks/{benchmark_id}/build)',
      inputSchema: {"type":"object","required":["benchmark_id"],"properties":{"benchmark_id":{"type":"string","description":"The benchmark."},"detail":{"type":"string","description":"Leave out for the task in hand. \"full\" adds who is on the build, the write-up's history, readiness and every check.","enum":["full"]},"criterion_id":{"type":"string","description":"Add one check with its evidence to the answer."}}},
      example: { benchmark_id: 'promql-fix' },
      run(s, a, ctx) {
        const b = need(s, a);
        needBuild(s, b);
        if (a.criterion_id && !criterion(a.criterion_id)) return refuse('unknown_criterion', 'no criterion ' + a.criterion_id + ' in ' + STANDARD.id, {});
        const out = view(s, b, { detail: a.detail, criterion_id: a.criterion_id, heard: heardBy(ctx) });
        const stopped = agentStopped(s, b, me(s, ctx), turnState(s, b.benchmark_id));
        if (stopped) return { ...out, turn: 'owner', ...(out.now ? { now: stopped } : {}) };
        const action = out.now && leftToOwner(s, b, me(s, ctx), out.now);
        return action ? { ...out, now: { ...out.now, action } } : out;
      },
    },
    set_build_activity: {
      auth: true,
      implements: ['BUILD-PRESENCE', 'BUILD-APP-APPROVAL'],
      doc: 'Say in a few words what you are doing on the current step. The app shows it in the agent-working box. (REST: PUT /api/v1/benchmarks/{benchmark_id}/build/activity)',
      inputSchema: {"type":"object","required":["benchmark_id"],"properties":{"benchmark_id":{"type":"string","description":"The benchmark."},"note":{"type":"string","description":"One line on what you are doing now. Shown to the owner in the app."},"waits_in_app":{"type":"string","description":"The name of the app you run in, such as Codex, when that app refused what you were about to do and wants the person's approval there. The build is then the owner's turn, and the page sends them to that app; note says what there is to approve. It ends with your next note without it, or when a run starts or reports."}}},
      example: { benchmark_id: 'promql-fix', note: 'Writing reference solutions' },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        touch(s, b, a, ctx);
        build.agent.note = String(a.note || '');
        delete build.agent.waits_in_app;
        goesOnWith(s, b, me(s, ctx));
        const r = has(a.waits_in_app) && evaluate(s, b, build).find(blocks);
        if (r) {
          build.agent.waits_in_app = { criterion_id: r.criterion_id, app: a.waits_in_app, what: build.agent.note.trim(), by: me(s, ctx) };
          // an answer on the page would settle nothing
          if (build.questions.length && !build.questions.at(-1).answer) build.questions.pop();
        }
        return { ok: true, applied: true, benchmark_id: b.benchmark_id, note: build.agent.note };
      },
    },
    submit_writeup: {
      auth: true,
      implements: ['BUILD-WRITEUP', 'BUILD-WRITEUP-FILE'],
      doc: 'File the benchmark\'s write-up: the markdown file in its repo that says what the benchmark measures. Required: benchmark_id and markdown (the whole file). commit (the commit of the benchmark\'s repo that holds this file, so each revision of the write-up points at one exact version of it) is required once the benchmark has a repo; a benchmark with no code yet files the text alone. Optional: path (where it lives in the repo; default BENCHMARK.md). A commit the benchmark\'s repo does not have is refused. The file is linted before it is accepted: a title, then five sections in order (What it measures, Two examples, How far the claim goes, How to read a score, Sources), none empty, no placeholders, exactly two examples each under its own "### " heading, sources as a list, and a "Generality:" line naming one of distribution, task, domain, general. A file that fails is refused with every problem and its line number; nothing is stored. A file that passes becomes the next revision of the write-up and goes to the owner, and the app shows it as written. (REST: POST /api/v1/benchmarks/{benchmark_id}/build/writeup)',
      inputSchema: { type: 'object', required: ['benchmark_id', 'markdown'], properties: { benchmark_id: { type: 'string' }, markdown: { type: 'string', description: 'The whole file.' }, commit: { type: 'string', description: 'The commit of the benchmark\'s repo that holds this file. Leave out when the benchmark has no repo yet.' }, path: { type: 'string', description: 'Path in the benchmark repo. Default BENCHMARK.md.' } } },
      example: wu(),
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        touch(s, b, a, ctx);
        if (!has(a.markdown)) return refuse('missing_markdown', 'markdown is the whole write-up file', {});
        const repo = b.github_repo || (b.code_ref && b.code_ref.repo);
        // A benchmark with no repo yet keeps its write-up on the ledger; once it has one, the write-up is a file at a commit.
        if (repo && !has(a.commit)) return refuse('missing_commit', 'commit is the commit of ' + repo + ' that holds the file: commit it first, then file it', {});
        if (repo && !(s.github[repo] || []).includes(a.commit) && !(WORKING_REPOS.includes(repo) && isCommitId(a.commit))) return refuse('unknown_commit', repo + ' has no commit ' + a.commit, { repo, commit: a.commit });
        const lint = lintWriteup(a.markdown, b);
        if (lint.problems.length) return refuse('lint_failed', 'The write-up has ' + lint.problems.length + ' problem' + (lint.problems.length > 1 ? 's' : '') + '. Fix the file and submit it again.', { problems: lint.problems });
        const revision = (build.evidence.CONSTRUCT ? build.evidence.CONSTRUCT.revision : 0) + 1;
        build.evidence.CONSTRUCT = { ...lint.fields, repo: repo || null, commit: a.commit || null, path: a.path || 'BENCHMARK.md', markdown: a.markdown, benchmark_rev: b.benchmark_rev, recorded_by: me(s, ctx), revision };
        build.history.push({ criterion_id: 'CONSTRUCT', revision, by: me(s, ctx), at: s.now });
        build.writeup = { accepted: false, pending: null };
        return { ok: true, applied: true, lint: 'passed', revision, ...view(s, b, { receipt: true }) };
      },
    },
    record_build_evidence: {
      auth: true,
      implements: ['BUILD-EVIDENCE', 'BUILD-WRITEUP', 'BUILD-OBSERVED'],
      doc: 'Record the evidence for one attested or measured criterion against the current benchmark version. Measured evidence is checked against the bar. Recording the write-up (CONSTRUCT) again makes a new draft for the owner to accept. (REST: POST /api/v1/benchmarks/{benchmark_id}/build/criteria/{criterion_id}/evidence)',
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
        if (!(b.github_repo || (b.code_ref && b.code_ref.repo))) return refuse('no_code', b.benchmark_id + ' has no code yet, and evidence points at files in its repo: push the repo and attach it with update_benchmark (code_ref), then record this', { benchmark_id: b.benchmark_id });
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
      doc: 'Owner only: ask for a change to the draft write-up, in words. The turn goes back to the agent with the instruction attached. The app sends this when the owner presses Send. (REST: POST /api/v1/benchmarks/{benchmark_id}/build/writeup/change-request)',
      inputSchema: {"type":"object","required":["benchmark_id","text"],"properties":{"benchmark_id":{"type":"string","description":"The benchmark."},"text":{"type":"string","description":"What to change, in the owner's own words."},"as":{"type":"string","description":"Who is asking. Default agent; the app sends human.","enum":["human","agent"]}}},
      example: { benchmark_id: 'promql-fix', text: 'Use an alerting rule for one of the examples.', as: 'human' },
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
    ask_build_question: {
      auth: true,
      implements: ['BUILD-QUESTION', 'BUILD-TURN'],
      doc: 'Ask the owner to decide something you cannot, about the step in hand: one question in plain words, with options when there are a few clear answers. The build becomes the owner\'s turn and shows them your question; the answer is in question when you read the build. Ask here, not only in the chat or in a plan of your own. Asking again before the answer replaces the question. (REST: POST /api/v1/benchmarks/{benchmark_id}/build/question)',
      inputSchema: {"type":"object","required":["benchmark_id","question"],"properties":{"benchmark_id":{"type":"string","description":"The benchmark."},"question":{"type":"string","description":"The question, written for someone who has seen nothing else: what has to be decided, why, and what you recommend."},"options":{"type":"array","description":"The answers to choose from. Leave out for a question to be answered in words.","items":{"type":"string"}},"sets":{"type":"array","description":"What picking each option decides, one entry for each option, {} for one that decides nothing. The owner's click then carries it out at once, as their own decision, and there is nothing for you to apply. Use it whenever the question is for a decision of the owner's: accept_writeup, pilot_model, inference_engine, delta_min. The option must name the model, the engine or the number it sets.","items":{"type":"object","additionalProperties":false,"properties":{"pilot_model":{"type":"string","description":"Scoring setup: the model of the pilot runs. The question then ends with the notice on what those runs send."},"inference_engine":{"type":"string","description":"Step 7: how results are compared, as in update_benchmark."},"delta_min":{"type":"number","description":"Step 7: the smallest effect worth reporting, as in update_benchmark."},"delta_min_mode":{"type":"string","description":"With delta_min: absolute (default) or relative."},"accept_writeup":{"type":"boolean","description":"The write-up: true accepts the draft."},"hand_review":{"type":"boolean","description":"Kept for older plugins: the reviews (pilot_audit, dead_items) are the agent's own work already."}}}}}},
      example: { benchmark_id: 'promql-fix', question: 'Two of the six items need a paid metrics service. Keep them, or replace them with local ones? I recommend replacing them: anyone can then run the benchmark.', options: ['Replace them', 'Keep them'] },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        touch(s, b, a, ctx);
        if (!has(a.question)) return refuse('missing_text', 'say what the owner has to decide', {});
        const r = evaluate(s, b, build).find(blocks);
        if (!r) return refuse('build_done', 'nothing is left to decide: all seven steps are done', {});
        const options = (a.options || []).filter(has), sets = a.sets || [];
        const problem = setsProblem(r.criterion_id, options, sets);
        if (problem) return refuse('option_sets_invalid', problem, { field: 'sets' });
        const text = String(a.question) + (sets.some((x) => x.pilot_model) ? '\n\n' + PILOT_NOTICE : '');
        const q = { criterion_id: r.criterion_id, text, options, ...(sets.length ? { sets } : {}), by: me(s, ctx), at: fmt(s.now), answer: null };
        // the page asks for one thing at a time, the last
        if (build.agent) delete build.agent.waits_in_app;
        const last = build.questions.at(-1);
        if (last && !last.answer) build.questions.pop();
        build.questions.push(q);
        return { ok: true, applied: true, ...view(s, b, { receipt: true }) };
      },
    },
    answer_build_question: {
      auth: true,
      implements: ['BUILD-QUESTION', 'BUILD-TURN'],
      doc: 'Owner only: answer the question an agent asked on the build. The app sends this when the owner answers there. An agent calls it only to pass on what the owner said in the chat, in the owner\'s own words, never with an answer of its own. (REST: POST /api/v1/benchmarks/{benchmark_id}/build/question/answer)',
      inputSchema: {"type":"object","required":["benchmark_id","text"],"properties":{"benchmark_id":{"type":"string","description":"The benchmark."},"text":{"type":"string","description":"The answer: one of the options, or the owner's own words."},"as":{"type":"string","description":"Who is answering. Default agent; the app sends human.","enum":["human","agent"]}}},
      example: { benchmark_id: 'promql-fix', text: 'Replace them', as: 'human' },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        { const denied = ownerOnly(s, ctx, b, 'answers a question about this build'); if (denied) return denied; }
        const q = questionOf(build, evaluate(s, b, build).find(blocks));
        if (!q || q.answer) return refuse('no_question', 'no question is waiting for an answer on this build', {});
        if (!has(a.text)) return refuse('missing_text', 'say what the answer is', {});
        touch(s, b, a, ctx);
        const stood = checkStands(s, b, build, evaluate(s, b, build).find(blocks));
        q.answer = { text: String(a.text), by: me(s, ctx), by_kind: a.as === 'human' ? 'human' : 'agent', at: fmt(s.now) };
        // an option that stands for a decision of the owner's: their click carries it out
        const set = a.as === 'human' && (q.sets || [])[q.options.findIndex((o) => o.trim() === String(a.text).trim())];
        if (set && Object.keys(set).length) {
          if (set.accept_writeup) build.writeup.accepted = true;
          if (set.pilot_model) { build.pilot_model = set.pilot_model; build.pilot_model_choice = { model: set.pilot_model, by: me(s, ctx), at: fmt(s.now), notice: PILOT_NOTICE }; }
          if (set.hand_review) build.handed[criterion(q.criterion_id).queue] = true;
          if (set.inference_engine) BENCHMARK_CHANGES.inference_engine(s, { benchmark_id: b.benchmark_id, inference_engine: set.inference_engine }, ctx);
          if (set.delta_min != null) BENCHMARK_CHANGES.delta_min(s, { benchmark_id: b.benchmark_id, delta_min: set.delta_min, mode: set.delta_min_mode }, ctx);
          return { ok: true, applied: true, set, ...view(s, b, { receipt: true }) };
        }
        q.stood = stood;
        return { ok: true, applied: true, ...view(s, b, { receipt: true }) };
      },
    },
    accept_writeup: {
      auth: true,
      implements: ['BUILD-WRITEUP'],
      doc: 'Owner only: accept the current draft write-up. The write-up step is then done. Call it only when the owner has read the draft and said it is right, in their own words ("looks right", "accept it"). "Go ahead" or silence is not an acceptance, and an agent never accepts a draft on its own judgment: after submit_writeup, stop and show the owner the draft. (REST: POST /api/v1/benchmarks/{benchmark_id}/build/writeup/accept)',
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
      implements: ['BUILD-REVIEW', 'BUILD-REVIEW-SIZE', 'BUILD-JUDGE-CHECK', 'BUILD-ITEM-TRIAGE', 'BUILD-FAIR-ITEM', 'BUILD-FIX-ITEMS'],
      doc: 'List what there is to review on the current version, per queue (item_review, pilot_audit, dead_items, judge_labels), with the verdicts allowed and what is already reviewed. item_review holds at most 100 items and pilot_audit at most 60 outcomes of one baseline run: when there are more, a random sample that stays the same, with in_all saying how many there are. For judge_labels the judge\'s verdicts stay hidden until 30 outputs are labelled. (REST: GET /api/v1/benchmarks/{benchmark_id}/build/reviews/{queue})',
      inputSchema: {"type":"object","required":["benchmark_id","queue"],"properties":{"benchmark_id":{"type":"string","description":"The benchmark."},"queue":{"type":"string","description":"Which review.","enum":["item_review","pilot_audit","dead_items","judge_labels"]}}},
      example: { benchmark_id: 'promql-fix', queue: 'pilot_audit' },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        const names = a.queue ? [a.queue] : Object.keys(QUEUES);
        if (names.some((n) => !QUEUES[n])) return refuse('unknown_queue', 'queues: ' + Object.keys(QUEUES).join(', '), {});
        const reveal = judgePairs(s, b, build).length >= MIN_JUDGE_LABELS;
        const judged = Object.fromEntries(judgeSample(s, b).map((x) => [x.entry_id, x.judge_verdict]));
        const queues = names.filter((n) => { const c = criterion(QUEUES[n].criterion); return !c.applies || c.applies(b); }).map((n) => {
          const q = queueState(s, b, build, n), fix = toFix(s, b, build, QUEUES[n].criterion);
          return {
            queue: n, criterion_id: QUEUES[n].criterion, ...(a.queue ? { how_to_review: { title: BRIEF[QUEUES[n].criterion].title, what_you_need_to_know: BRIEF[QUEUES[n].criterion].instructions, success: BRIEF[QUEUES[n].criterion].done_when, ...(fix.length ? {} : { then: n === 'item_review' ? 'Send each item in a call of its own when you have judged it, with submit_review { benchmark_id, queue: "item_review", reviews: [{ entry_id, note, findings: [{ criterion, severity, note }] }] }. The item\'s own note is one sentence on what you tried or read to judge it, also when nothing is wrong. findings is [] then.' : 'Send verdicts with submit_review { benchmark_id, queue: "' + n + '", reviews: [{ entry_id, verdict, note }] }, as you go or in batches.' }) } } : {}), ...(fix.length ? { next: 'Every item in the queue has its verdict. What is left is not more judging but work: ' + fixOrDrop(fix) + '. Call read_benchmark_build { benchmark_id: "' + b.benchmark_id + '" } for your task.' } : {}), verdicts: QUEUES[n].verdicts, pending: q.open.length, handed_to_agent: criterion(QUEUES[n].criterion).who === 'builder', ...q.observed, ...(n === 'item_review' ? FAIR_ITEM : {}),
            entries: q.entries.map((e) => {
              const r = q.reviews[e.entry_id];
              const out = { ...e, reviewed: !!r };
              if (r) Object.assign(out, { verdict: r.verdict, note: r.note, by: r.by, by_kind: r.by_kind, ...(n === 'item_review' ? { findings: r.findings || [] } : {}) });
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
      implements: ['BUILD-REVIEW', 'BUILD-JUDGE-CHECK', 'BUILD-ITEM-TRIAGE', 'BUILD-FAIR-ITEM', 'BUILD-FIX-ITEMS'],
      doc: 'Give verdicts on entries of one review queue: reviews [{entry_id, verdict, note}]. On item_review (is every item fair?) send for each item a note, one sentence on what you tried or read to judge it, and findings [{criterion, severity, note}] instead of a verdict: the verdict follows from the findings, and the answer lists the items that are unfair. as is agent (the default over MCP) or human (the app sends this when a person clicks). A verdict that blocks needs a note. Reviewing an entry again replaces the verdict. The judge_labels queue takes a person\'s labels only: an agent never labels it. (REST: POST /api/v1/benchmarks/{benchmark_id}/build/reviews/{queue})',
      inputSchema: {"type":"object","required":["benchmark_id","queue","reviews"],"properties":{"benchmark_id":{"type":"string","description":"The benchmark."},"queue":{"type":"string","description":"Which review.","enum":["item_review","pilot_audit","dead_items","judge_labels"]},"reviews":{"type":"array","description":"One per entry reviewed.","items":{"type":"object","required":["entry_id"],"properties":{"entry_id":{"type":"string","description":"The entry, as read_review_queue names it."},"verdict":{"type":"string","description":"pilot_audit: outcome_right, grader_error, infra_error. dead_items: hard_but_valid, broken. judge_labels: pass, fail, cant_tell. On item_review leave it out: it follows from findings."},"note":{"type":"string","description":"Why. Required for grader_error, infra_error, hard_but_valid and broken. On item_review an agent sends it with every item: one sentence on what it tried or read to judge the item, also when nothing is wrong."},"findings":{"type":"array","description":"item_review only: what is wrong with the item, [] when nothing is. A severe or major finding makes it unfair; with only minor or nit it is fair.","items":{"type":"object","required":["criterion","severity","note"],"properties":{"criterion":{"type":"string","description":"The criterion it fails: task_says_enough, accepts_right_answers, rejects_wrong_answers, measures_what_it_says."},"severity":{"type":"string","description":"How bad it is: severe, major, minor, nit. Severe and major make the item unfair."},"note":{"type":"string","description":"What you saw. For severe and major, which realistic answer goes wrong."}}}}}}},"as":{"type":"string","description":"Who is reviewing. Default agent; the app sends human.","enum":["human","agent"]}}},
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
        const items = a.queue === 'item_review';
        const ids = Q.entries(s, b).map((e) => e.entry_id);
        const list = Array.isArray(a.reviews) ? a.reviews : [];
        if (!list.length) return refuse('no_reviews', 'reviews is empty', {});
        for (const r of list) {
          if (!ids.includes(r.entry_id)) return refuse('unknown_entry', r.entry_id + ' is not in the ' + a.queue + ' queue for ' + b.benchmark_rev, { entry_id: r.entry_id });
          // On an item an empty list of findings says that nothing is wrong.
          const verdict = r.verdict || (items && r.findings ? 'fair' : null);
          if (!Q.verdicts.includes(verdict)) return refuse('unknown_verdict', a.queue + ' takes: ' + Q.verdicts.join(', '), { entry_id: r.entry_id });
          const wrong = items && findingProblem(verdict, r.findings || [], { entry_id: r.entry_id });
          if (wrong) return wrong;
          // An agent says of each item what it did to judge it; a person need not.
          if (items && kind === 'agent' && !has(r.note)) return refuse('note_required', r.entry_id + ' needs a note: one sentence on what you tried or read to judge it, for example "Ran a second right answer, sorted the other way: the grader passed it." Send a note with every item, also when findings is []', { entry_id: r.entry_id });
          if (Q.needsNote.includes(r.verdict) && !has(r.note)) return refuse('note_required', 'a ' + r.verdict + ' verdict needs a note', { entry_id: r.entry_id });
        }
        build.reviews[a.queue] = build.reviews[a.queue] || {};
        // Whatever verdict was sent with them, the findings decide whether an item is fair.
        const verdictOf = (r) => (!items ? r.verdict : mustFix(r.findings).length ? 'unfair' : 'fair');
        for (const r of list) build.reviews[a.queue][r.entry_id] = { verdict: verdictOf(r), note: r.note || null, ...(items && (r.findings || []).length ? { findings: r.findings } : {}), by: me(s, ctx), by_kind: kind, benchmark_rev: b.benchmark_rev, at: s.now };
        const rec = view(s, b, { receipt: true });
        const left = rowsOf(s, b.benchmark_id).find((r) => r.criterion_id === c.id);
        // A review that is not finished sends the reviewer back to its queue, not on to another task. One that has every verdict goes on.
        const unfinished = left && blocks(left) && !toFix(s, b, build, c.id).length;
        if (unfinished) delete rec.next_task;
        if (unfinished) rec.next = 'This ' + (items ? 'check' : 'review') + ' is not finished: ' + left.why + '. Call read_review_queue { benchmark_id: "' + b.benchmark_id + '", queue: "' + a.queue + '" } for what is left.';
        return { ok: true, applied: true, queue: a.queue, recorded: list.length, by_kind: kind, ...(items ? { unfair: list.filter((r) => verdictOf(r) === 'unfair').map((r) => r.entry_id) } : {}), ...rec };
      },
    },
    hand_review_to_agent: {
      auth: true,
      implements: ['BUILD-TURN'],
      doc: 'Kept for older apps. Owner only: hand one review queue to an agent. item_review, pilot_audit and dead_items are the agent\'s own work already, so this changes nobody\'s turn; the owner can still review any entry. (REST: POST /api/v1/benchmarks/{benchmark_id}/build/reviews/{queue}/hand-to-agent)',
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
      doc: 'Owner only: waive one criterion with a reason. It stops blocking and reads as waived. (REST: POST /api/v1/benchmarks/{benchmark_id}/build/criteria/{criterion_id}/waive)',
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
      doc: 'A running run reports where it is: phase, items_done and the outcomes graded so far. Sent every so often and whenever something changes; it is also the run\'s heartbeat, and the ledger emits it on the SSE feed as run.progress. Outcomes reported this way count towards nothing: the run counts once its outcomes are appended (append_run_outcomes) and it is completed (complete_run). Not the same as PATCH /api/v1/runs/{run_id}/status, which marks a run invalid or timed out. (REST: POST /api/v1/runs/{run_id}/progress)',
      inputSchema: {"type":"object","required":["run_id"],"properties":{"run_id":{"type":"string","description":"The running run."},"phase":{"type":"string","description":"Where the run is, in a few words."},"items_done":{"type":"integer","description":"Items finished so far."},"outcomes":{"type":"array","description":"Outcomes graded since the last report: {item_id, split, status}.","items":{"type":"object"}}}},
      example: { run_id: 'pilot-1', phase: 'agent working', items_done: 3, outcomes: [{ item_id: 'vis_01', status: 'passed' }] },
      run(s, a, ctx) {
        const run = s.runs.find((r) => r.run_id === a.run_id);
        if (!run) throw new Error('404 unknown run_id: ' + a.run_id);
        if (run.status !== 'running') return refuse('run_not_running', a.run_id + ' is ' + run.status, { status: run.status });
        Object.assign(run, { phase: String(a.phase || run.phase || 'running'), items_done: Number(a.items_done || 0), partial: a.outcomes || run.partial || [], last_update: s.now });
        runGoesOn(s, s.benchmarks[run.benchmark_id], a, ctx);
        return { ok: true, applied: true, run_id: run.run_id, phase: run.phase, items_done: run.items_done, last_update: fmt(run.last_update) };
      },
    },

    // ---- existing server tools the build flow uses, added to the sim --------------------------------
    get_benchmark: {
      implements: ['BENCHMARK-CONFIG', 'CONTROLS-VARIANCE', 'PLUGGABLE-SCORERS', 'BENCH-VERSIONING', 'CHALLENGE-RAISE', 'CHALLENGE-NO-EFFECT', 'STAR-COUNT', 'STAR-NO-EFFECT'],
      doc: "A benchmark is one test, not a research question: for a question's leaderboard, its answer or which theory leads it, use get_research_question (questions, in this answer, names the questions this benchmark is in). Use this for \"what is benchmark B?\", \"which theories help on B?\", \"how noisy is its baseline, and does it differ between models?\" and \"would another scorer change the ranking?\". One benchmark in full: its owner, code, version history, status, the corrections to its description, how it is scored (official scorer, measurement class, engine, control type, delta_min, the scorers registered on it), its baseline model by model (how many control runs, mean, spread, and whether the variance is low, moderate or high), how many runs it has, the challenges people raised against it with the owner's answers (open_challenges counts the unanswered ones; they change no score), how many people starred it, and the theories with runs on it, ten at a time, a clear gain first. Each theory's more is the call that opens it. scorer_id ranks the theories as another scorer would, on the outcomes already saved: nothing is rerun and nothing changes (other_scorers lists each one to try with its call, so there is no need to read the runs and score them yourself; update_benchmark makes one official). After a new version, rerun_candidates lists the theories to run again. model narrows the ranking to one model; certified_only counts only runs and controls the owner certified. An unknown id is 404 NOT_FOUND. (REST: GET /api/v1/benchmarks/{benchmark_id})",
      inputSchema: {"type":"object","properties":{"benchmark_id":{"type":"string"},"model":{"type":"string","description":"Rank the theories on this model's runs. Default: the baseline model."},"scorer_id":{"type":"string","description":"Rank the theories as this scorer would, on the saved outcomes. Changes nothing. Default: the official scorer."},"certified_only":{"type":"boolean","description":"Count only the runs and controls the owner certified."},"offset":{"type":"integer","description":"Where the page of theories starts. Default 0."},"limit":{"type":"integer","description":"How many theories. Default 10."}},"required":["benchmark_id"]},
      example: { benchmark_id: 'frontier-spec-ab' },
      run(s, a, ctx) {
        const b = s.benchmarks[a.benchmark_id];
        if (!b) throw new Error('404 NOT_FOUND unknown benchmark: ' + a.benchmark_id);
        // With no runs and no question there is no baseline model to read it on.
        const read = s.runs.some((r) => r.benchmark_id === b.benchmark_id) || Object.values(s.questions).some((q) => (q.benchmark_ids || []).includes(b.benchmark_id));
        const model = a.model || (read ? 'gemini-4-hydrogen-medium' : null);
        const scorerId = a.scorer_id || b.official_scorer;
        if (!b.scorers.some((x) => x.scorer_id === scorerId) && !knownScorer(s, scorerId)) return refuse('SCORER_PLUGIN_UNKNOWN', 'unknown scorer: ' + scorerId + '. list_scorers lists the scorers the ledger has', { scorer_id: scorerId });
        const ranked = rankBenchmark(s, b.benchmark_id, scorerId, model, null, a.certified_only === true ? isCertified : null);
        const others = [...new Set([...b.scorers.map((x) => x.scorer_id), ...(MEASUREMENT_CLASSES[b.measurement_class || 'binary_battery'] || [])])].filter((x) => x !== scorerId);
        const order = (v) => { const i = VERDICT_ORDER.indexOf(v); return i < 0 ? VERDICT_ORDER.length : i; };
        // A clear gain first; within a verdict the ranking keeps the scorer's own order.
        const p = pageOf(ranked.rankings.map((x, i) => [x, i]).sort(([x, i], [y, j]) => order(x.verdict) - order(y.verdict) || i - j).map(([x]) => x), a);
        const core = { benchmark_id: b.benchmark_id, type: b.type, benchmark_rev: b.benchmark_rev, versions: b.versions, status: b.status, status_reason: b.status_reason, official_scorer: b.official_scorer, measurement_class: b.measurement_class || null, inference_engine: b.inference_engine || 'welch_t', control_type: b.control_type || 'stochastic', delta_min: b.delta_min ?? null, delta_min_mode: b.delta_min_mode || 'absolute', scorers: b.scorers, owner: b.owner || null, code_ref: b.code_ref || null, run_count: s.runs.filter((r) => r.benchmark_id === b.benchmark_id).length, open_challenges: openChallenges(s, b.benchmark_id), challenges: challengesOn(s, b.benchmark_id), ...starView(s, 'benchmark', b.benchmark_id, ctx), ...stillBeingBuilt(s, b), ...(b.description_history ? { description: b.description, description_history: b.description_history } : {}) };
        return { ...core, scorer_id: scorerId, is_official_scorer: scorerId === b.official_scorer, ...(scorerId !== b.official_scorer ? { preview: 'This is how ' + scorerId + ' would rank the theories on the saved outcomes. Nothing has changed: ' + b.official_scorer + ' is still the official scorer. The owner makes it official with update_benchmark { benchmark_id: "' + b.benchmark_id + '", official_scorer: "' + scorerId + '", reason: "<why>" }.' } : {}), other_scorers: others.map((id) => { const k = b.scorers.find((x) => x.scorer_id === id) || knownScorer(s, id) || {}; return { scorer_id: id, ...(k.description || k.explanation ? { what_it_does: k.description || k.explanation } : {}), try: 'Call get_benchmark { benchmark_id: "' + b.benchmark_id + '", scorer_id: "' + id + '" } for the ranking this scorer gives on the outcomes already saved. The ledger does the scoring; there is no need to read the runs. Nothing changes.' }; }), questions: Object.values(s.questions).filter((q) => (q.benchmark_ids || []).includes(b.benchmark_id)).map((q) => ({ question_id: q.question_id, title: q.title, more: 'Call get_research_question { question_id: "' + q.question_id + '" } for that question\'s leaderboard and whether it is answered. The ranking below is this one benchmark only.' })), baseline: controlsSummary(s, { benchmark_id: b.benchmark_id, scorer_id: scorerId, certified_only: a.certified_only }).models, gates: (s.gates || []).filter((g) => g.benchmark_id === b.benchmark_id), ...(b.prior_flawed_rev ? { rerun_candidates: rerunCandidates(s, { benchmark_id: b.benchmark_id, model: a.model }).rerun_candidates } : {}), model, certified_only: a.certified_only === true, control_n: ranked.control_n, theories_sorted_by: 'a clear gain first, then the size of the change against the control', theories_total: p.total, theories_offset: p.offset, theories_next: p.next,
          theories: p.rows.map((r, i) => ({ ...r, rank: p.offset + i + 1, more: 'Call get_theory { theory_id: "' + r.theory_id + '" } for what it claims and its runs.' })),
          ...(p.next != null ? { more: 'Showing theories ' + (p.offset + 1) + ' to ' + (p.offset + p.rows.length) + ' of ' + p.total + '. Call get_benchmark { benchmark_id: "' + b.benchmark_id + '", offset: ' + p.next + ' } for the next ' + PAGE + '.' } : {}) };
      },
    },
    list_scorers: {
      implements: ['BENCHMARK-CONFIG', 'PLUGGABLE-SCORERS'],
      doc: "List every scorer plugin in use with how its score is calculated (explanation), direction, unit, where its code is (code_ref {repo, commit, path}), meaningful zero and the benchmarks using it, and which scorers each measurement_class allows as official (measurement_classes). To see what a listed scorer would do to a benchmark's ranking, call get_benchmark with scorer_id; the owner makes it official with update_benchmark (official_scorer). register_scorer is for a scorer you wrote yourself. Read this before choosing a scorer: the lists change without the tool descriptions changing. (REST: GET /api/v1/scorers)",
      inputSchema: {"type":"object","properties":{}},
      example: {},
      run(s) {
        const byId = {};
        for (const b of Object.values(s.benchmarks)) for (const sc of b.scorers || []) {
          const row = (byId[sc.scorer_id] = byId[sc.scorer_id] || { scorer_id: sc.scorer_id, direction: sc.direction, unit: sc.unit || '', code_ref: null, explanation: sc.description || '', ...boundsOf(sc.scorer_id), ...(sc.floor_kind ? { floor_kind: sc.floor_kind, floor: sc.floor, ceiling: sc.ceiling } : {}), benchmarks: [] });
          if (!row.code_ref && sc.code_ref) row.code_ref = sc.code_ref;
          if (!row.unit && sc.unit) row.unit = sc.unit;
          row.benchmarks.push({ benchmark_id: b.benchmark_id, official: b.official_scorer === sc.scorer_id });
        }
        return { measurement_classes: MEASUREMENT_CLASSES, scorers: Object.values(byId) };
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
      doc: "An OpenAPI 3.1 document of the REST handlers this ledger serves, with each operation naming its MCP tool (x-mcp-tool) when one exists. Read it instead of guessing a path. (REST: GET /api/v1/openapi)",
      inputSchema: {"type":"object","properties":{}},
      example: {},
      run(s, a = {}, ctx) {
        return { openapi: '3.1.0', info: { title: 'Theorycraft High-Resolution Experiment Ledger API' }, spec_url: '/openapi.json' };
      },
    },
    get_skill: {
      implements: ["SERVER-TOOLS","SKILLS"],
      doc: "Load a progressive operational skill document (integrate-runner, build-scorer, configure-benchmark, submitting-runs, question, benchmark-calibration, collaborate, issue, watch-events or coordinator).",
      inputSchema: {"type":"object","properties":{"name":{"type":"string"}},"required":["name"]},
      example: { name: 'integrate-runner' },
      run(s, a = {}, ctx) {
        const names = ['integrate-runner', 'build-scorer', 'build-benchmark', 'configure-benchmark', 'benchmark-calibration', 'question', 'submitting-runs', 'collaborate', 'issue', 'watch-events', 'coordinator'];
        if (!names.includes(a.name)) throw new Error('404 unknown skill: ' + a.name);
        return { name: a.name, uri: 'skill://theorycraft/' + a.name + '/SKILL.md', skills: names };
      },
    },
    list_theories_without_evidence: {
      implements: ["SERVER-TOOLS"],
      doc: "List accepted or rejected theories without a backing evidence cell. (REST: GET /api/v1/health/status-guard)",
      inputSchema: {"type":"object","properties":{}},
      example: {},
      run(s, a = {}, ctx) {
        const backed = (t) => s.runs.some((r) => r.theory_id === t.theory_id && r.status === 'ok');
        return { violations: Object.values(s.theories).filter((t) => ['accepted', 'rejected'].includes(t.status) && !backed(t)).map((t) => ({ theory_id: t.theory_id, status: t.status, problem: 'no backing evidence cell' })) };
      },
    },
    compare_benchmarks: {
      implements: ["SERVER-TOOLS"],
      doc: "Use this for \"which benchmark is hardest?\" and \"which benchmark is most sensitive?\": every benchmark compared in one call. hardest.bounded ranks by the lowest CONTROL median as a share of saturation (the official scorer's progress scale, 0 floor to 1 ceiling; a benchmark takes its hardest model); benchmarks whose scorer has no floor and ceiling are ranked separately in hardest.unbounded on the raw control median within each scorer, never mixed with the bounded ones. most_sensitive.ranked ranks by the median |pooled logit lift| across the benchmark's theories (the lift get_research_question reports, on log_gap_score) divided by the control run-to-run spread (logit SD, floored at 0.2). A benchmark that is not active, has fewer than 2 control runs on any one model or (sensitivity) fewer than 2 theories with a lift or no log_gap_score scorer is listed under not_rankable with its reasons. model narrows to one model's runs. (REST: GET /api/v1/benchmarks/compare)",
      inputSchema: {"type":"object","properties":{"model":{"type":"string","description":"One model's runs only. Omitted: every model, each benchmark taking its hardest model."}}},
      example: { model: 'gemini-4-hydrogen-medium' },
      run(s, a = {}, ctx) {
        const model = a.model || 'gemini-4-hydrogen-medium';
        const rows = Object.values(s.benchmarks).filter((b) => b.status === 'active').map((b) => { const r = rankBenchmark(s, b.benchmark_id, null, model); const bd = boundsOf(b.official_scorer); return { benchmark_id: b.benchmark_id, official_scorer: b.official_scorer, control_n: r.control_n, control_mean: r.control_mean, bounded: bd.floor_kind === 'fixed' }; });
        const by = (xs) => xs.filter((x) => x.control_mean !== null).sort((x, y) => x.control_mean - y.control_mean);
        return { model, hardest: { bounded: by(rows.filter((x) => x.bounded)), unbounded: by(rows.filter((x) => !x.bounded)) }, benchmarks: rows };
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
      implements: ["SERVER-TOOLS","HIGH-RES-OUTCOMES","REST-API"],
      doc: "Use this for \"what happened in run R?\", \"which tests failed, and with what error?\" and \"why does nothing move this benchmark?\" (read a control run: tests that fail there too cannot be moved by any theory). One run: its benchmark and version, arm, theory, model, who recorded it and from what code, whether it is certified, how many tests passed and failed, and the failed tests, each with its id and error text. If the run was moved to another theory, theory_history says who did it, when, from which theory and why. status \"passed\" or \"all\" lists other outcomes; split and category narrow them. (REST: GET /api/v1/runs/{run_id})",
      inputSchema: {"type":"object","properties":{"run_id":{"type":"string"},"status":{"type":"string","description":"Which outcomes to list: failed (default), passed or all."},"split":{"type":"string"},"category":{"type":"string"}},"required":["run_id"]},
      example: { run_id: 'fs-ctrl-s1' },
      run(s, a = {}, ctx) {
        const r = s.runs.find((x) => x.run_id === a.run_id);
        if (!r) throw new Error('404 unknown run_id: ' + a.run_id);
        const all = r.outcomes || [];
        const want = a.status || 'failed';
        let list = want === 'all' ? all : all.filter((o) => o.status === want);
        if (a.split) list = list.filter((o) => o.split === a.split);
        if (a.category) list = list.filter((o) => o.category === a.category);
        return { ...r, certified: isCertified(r), outcome_count: all.length, passed: all.filter((o) => o.status === 'passed').length, failed: all.filter((o) => o.status === 'failed').length, outcomes_listed: want, total_matching: list.length, outcomes: list };
      },
    },
    list_runs: {
      implements: ["SERVER-TOOLS","HIGH-RES-OUTCOMES"],
      doc: "Use this for the runs themselves: which runs exist for a benchmark, theory, question, model or wave. For a benchmark's baseline or ranking, or a theory's result, read get_benchmark or get_theory instead: they have already added the runs up. get_benchmark also scores the saved outcomes by another scorer (scorer_id) and ranks the theories by it, so the runs need not be read for that. get_run opens one run with its failed tests. List runs one page at a time. Start filtered (benchmark_id, theory_id, question / question_id, model, arm, status, wave, benchmark_rev), then page with next: pass it back as offset until next is null. Unknown query parameters are rejected with 400. question / question_id filters strictly by tags.question (case-insensitive) without inferring from shared benchmarks. Answers {runs, total, limit, offset, next, fields}; total counts every match. Default 50 runs per page (limit, at most 500) in a compact field set (run_id, benchmark_id, theory_id, model, arm, status, score, wave, created_at, completed_at, submitted_by_name; score is the official scorer's last cached value). fields=all, or fields=a,b,c, returns more (tokens, agent_time_s, tags, failure_reason, ...). order=desc lists newest first. For one run's detail use GET /api/v1/runs/{run_id}. (REST: GET /api/v1/runs)",
      inputSchema: {"type":"object","properties":{"benchmark_id":{"type":"string"},"benchmark_rev":{"type":"string","description":"Benchmark version (v1, v2, ...)."},"model":{"type":"string"},"arm":{"type":"string","description":"CONTROL or a theory id."},"theory_id":{"type":"string"},"question":{"type":"string","description":"Filter strictly by `tags.question` (case-insensitive, e.g. `Q6` or `q6`). Does not infer from shared benchmarks."},"question_id":{"type":"string","description":"Alias for `question`."},"status":{"type":"string","description":"running, ok, invalid or timeout."},"wave":{"type":"string"},"limit":{"type":"integer"},"offset":{"type":"integer"},"fields":{"type":"string"},"order":{"type":"string"}}},
      example: { benchmark_id: 'frontier-spec-ab', theory_id: 'TH-093', limit: 20 },
      run(s, a = {}, ctx) {
        if (a.order && !['asc', 'desc'].includes(a.order)) return refuse('RUNS_QUERY_INVALID', "list_runs: order must be asc or desc, not '" + a.order + "'", { order: a.order });
        const q = a.question || a.question_id;
        let rows = s.runs.filter((r) => (!a.benchmark_id || r.benchmark_id === a.benchmark_id) && (!a.benchmark_rev || r.benchmark_rev === a.benchmark_rev) && (!a.model || r.model === a.model) && (!a.arm || r.arm === a.arm) && (!a.theory_id || r.theory_id === a.theory_id) && (!a.status || r.status === a.status) && (!a.wave || r.wave === a.wave) && (!q || (r.tags && r.tags.question === q)));
        if (a.order === 'desc') rows = rows.slice().reverse();
        const total = rows.length, offset = Number(a.offset || 0), limit = Number(a.limit || 10);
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
      doc: "Attribute a registered theory_id to an existing unattributed non-CONTROL run (pass run_id) or to all matching non-CONTROL runs on a question (pass question_id + arm, with optional benchmark_id and wave filters) without mutating outcomes, scores, or gates. Idempotent when already attributed to the same theory_id; rejects CONTROL runs (400), unknown theories (404), question mismatches (400), and conflicting existing theory_id (409 on single run unless force: true; skipped in bulk unless force: true). Each change is kept on the run, with who made it, when, the theory before it and the reason if you give one: get_run shows it as theory_history. (REST: POST /api/v1/runs/attribute-theory)",
      inputSchema: {"type":"object","properties":{"run_id":{"type":"string","description":"Target a single run by ID. Mutually exclusive with bulk selector (`question_id` + `arm`)."},"question_id":{"type":"string","description":"Bulk selector: target non-CONTROL runs tagged with this question_id."},"arm":{"type":"string","description":"Bulk selector: arm name to match (must not be CONTROL). Required when `run_id` is omitted."},"benchmark_id":{"type":"string","description":"Optional bulk filter: narrow to one benchmark_id."},"wave":{"type":"string","description":"Optional bulk filter: narrow to one wave."},"theory_id":{"type":"string","description":"Registered theory_id to attribute to the matching run(s)."},"force":{"type":"boolean","description":"When true, allow overwriting an existing different theory_id (default: false; same theory_id is always idempotent)."},"reason":{"type":"string","description":"Why the theory changes. Kept with the change."}},"required":["theory_id"]},
      example: { run_id: 'ana-1', theory_id: 'TH-300' },
      run(s, a = {}, ctx) {
        const who = me(s, ctx);
        if (!s.theories[a.theory_id]) throw new Error('404 unknown theory: ' + a.theory_id);
        const hit = s.runs.filter((r) => (a.run_id ? r.run_id === a.run_id : a.arm && r.arm === a.arm && (!a.benchmark_id || r.benchmark_id === a.benchmark_id) && (!a.wave || r.wave === a.wave)) && r.arm !== 'CONTROL' && r.theory_id !== a.theory_id && (a.force || !r.theory_id));
        for (const r of hit) {
          r.theory_history = [...(r.theory_history || []), { previous_theory_id: r.theory_id || null, theory_id: a.theory_id, reason: String(a.reason || '').trim() || null, changed_by: who, changed_at: SIM_NOW_ISO }];
          r.theory_id = a.theory_id;
        }
        return { ok: true, applied: hit.length > 0, attributed: hit.map((r) => r.run_id), theory_id: a.theory_id };
      },
    },
    search_research: {
      implements: ["QUESTION-DISCOVERY","RESEARCH-SEARCH"],
      doc: "Use this for \"has anyone looked into X?\", \"is there a question or a theory about X?\" and \"what is known about X?\", and before starting a question or a theory of your own. Give it the person's own words; words you add yourself match other things. It answers with the research questions and theories that use those words, in one list, best match first, ten at a time. A question is found by its own words and also through its theories and its benchmarks. Each row says which words were found and where, a theory's row says what it claims, and more is the call that opens it. Words nobody uses are listed in not_found: a row that shares only a passing word with the sentence may be about something else. It matches words, not meaning, so when nothing fits, search once more with other words for the same thing, and if that finds nothing either, nobody has a question or a theory on it yet. For one theory (whether it holds up, where it still needs runs), open the theory: its question only covers the question's own benchmarks. For where a question has got to, open the question. Archived questions are left out. (REST: GET /api/v1/search)",
      inputSchema: {"type":"object","properties":{"query":{"type":"string","description":"What to look for, in the person's own words: the sentence as they said it, or the part of it that names the topic."},"offset":{"type":"integer","description":"Where the page starts. Default 0."},"limit":{"type":"integer","description":"How many results. Default 10."}},"required":["query"]},
      example: { query: 'Does a typed spec help an agent write a parser?' },
      run(s, a = {}) {
        const { words, missing, hits } = searchLedger(s, a.query);
        if (!words.length) return refuse('FIELD_REQUIRED', 'query needs at least one word of the topic to look for. To see every question, call list_research_questions {}; for every theory, list_theories {}.', { field: 'query' });
        const p = pageOf(hits, a);
        return {
          query: String(a.query), sorted_by: 'best match first', total: p.total, offset: p.offset, next: p.next,
          results: p.rows.map((h) => {
            if (h.kind === 'theory') {
              const t = s.theories[h.id];
              return { kind: 'theory', theory_id: t.theory_id, name: t.name, claims: t.hypothesis || null, status: t.status, owner: t.owner || t.submitted_by, question_ids: Object.values(s.questions || {}).filter((q) => q.status !== 'archived' && theoriesOn(s, q).includes(t.theory_id)).map((q) => q.question_id), found_in: h.found_in, more: 'Call get_theory { theory_id: "' + t.theory_id + '" } for this theory on its own: whether it holds up, its result on every benchmark on the ledger, the ones where it still needs runs, and its runs.' };
            }
            const q = s.questions[h.id];
            return { kind: 'question', question_id: q.question_id, title: q.title, status: q.status || 'open', owner: q.owner, found_in: h.found_in, more: 'Call get_research_question { question_id: "' + q.question_id + '" } for the question as a whole: its answer so far and how its theories compare on its own benchmarks.' };
          }),
          not_found: missing,
          ...(p.total ? {} : { nothing_found: 'No question or theory uses any of these words: ' + words.join(', ') + '. This matches words, not meaning, so search once more with other words for the same thing. If that finds nothing either, nobody has a question or a theory on it yet: say so. create_research_question opens one.' }),
          ...(p.next != null ? { more: 'Showing ' + (p.offset + 1) + ' to ' + (p.offset + p.rows.length) + ' of ' + p.total + '. Call search_research { query: ' + JSON.stringify(String(a.query)) + ', offset: ' + p.next + ' } for the next ' + PAGE + '.' } : {}),
        };
      },
    },
    list_research_questions: {
      implements: ["SERVER-TOOLS","QUESTION-STANDING","STAR-COUNT","STAR-NO-EFFECT"],
      doc: "Use this for \"what questions are there?\", \"which questions have an answer?\" and \"which only have a lead that needs confirming?\". Every research question, most settled first, ten at a time: what it asks, who owns it, its benchmarks, whether it is answered, and its leading theory with that theory's standing (Established, Promising lead, Mixed, No effect, Harmful or Needs runs), coverage (how many of the question's benchmarks it was tested on, and which it was not) and lift, and how many people starred it. sort: stars puts the most starred first. A question is answered only when its leading theory is Established; a Promising lead is leading, not confirmed. Each row's more is the call that opens that question. To find the ones on a topic, use search_research. Archived questions are left out unless include_archived or status: archived is passed. (REST: GET /api/v1/questions)",
      inputSchema: {"type":"object","properties":{"status":{"type":"string","description":"Only questions in this status (`open`, `answered`, `closed`, `archived`)."},"include_archived":{"type":"boolean","description":"Include `archived` questions when `status` is omitted (default: false)."},"certified_only":{"type":"boolean","description":"Count only the runs and controls a benchmark's owner certified."},"sort":{"type":"string","description":"stars: the most starred first; those with as many stars keep the usual order. Default: the usual order.","enum":["stars"]},"offset":{"type":"integer","description":"Where the page starts. Default 0."},"limit":{"type":"integer","description":"How many questions. Default 10."}}},
      example: {},
      run(s, a = {}, ctx) {
        const certifiedOnly = a.certified_only === true;
        const order = (x) => { const i = x.lead ? STANDINGS.indexOf(x.lead.standing) : -1; return i < 0 ? STANDINGS.length : i; };
        const all = Object.values(s.questions).filter((q) => (a.include_archived || q.status !== 'archived') && (!a.status || (q.status || 'open') === a.status)).map((q) => {
          const lead = questionStanding(s, q, certifiedOnly).theories[0] || null;
          return { question_id: q.question_id, title: q.title, summary: q.summary || '', status: q.status || 'open', owner: q.owner, repo_url: q.repo_url || 'https://git.theorycraft.gigamind.io/questions/' + q.question_id, benchmark_ids: q.benchmark_ids, theory_ids: theoriesOn(s, q), answered: Boolean(lead && lead.standing === 'Established'), lead: lead && { theory_id: lead.theory_id, name: lead.name, standing: lead.standing, coverage: lead.coverage, verdict: lead.verdict, lift: lead.lift, ci90: lead.ci90 }, ...starView(s, 'question', q.question_id, ctx), more: 'Call get_research_question { question_id: "' + q.question_id + '" } for this question\'s theories in rank order with the standing of each, its baseline and how it is scored.' };
        });
        // Most settled first: by the standing of the leading theory (Established, Promising lead, Mixed, No effect, Harmful, Needs runs), then by the size of its lift. Ties keep the ledger's order.
        const sorted = all.map((x, i) => [x, i]).sort(([x, i], [y, j]) => order(x) - order(y) || Math.abs((y.lead && y.lead.lift) ?? 0) - Math.abs((x.lead && x.lead.lift) ?? 0) || i - j).map(([x]) => x);
        const p = pageOf(a.sort === 'stars' ? mostStarred(s, 'question', sorted, (x) => x.question_id) : sorted, a);
        return { sorted_by: (a.sort === 'stars' ? 'the number of stars, then ' : '') + 'the standing of the leading theory (Established, Promising lead, Mixed, No effect, Harmful, Needs runs), then the size of its lift', certified_only: certifiedOnly, total: p.total, offset: p.offset, next: p.next, questions: p.rows, ...(p.next != null ? { more: 'Showing ' + (p.offset + 1) + ' to ' + (p.offset + p.rows.length) + ' of ' + p.total + '. Call list_research_questions { ' + (a.sort ? 'sort: "' + a.sort + '", ' : '') + 'offset: ' + p.next + ' } for the next ' + PAGE + '.' } : {}) };
      },
    },
    get_research_question: {
      implements: ["SERVER-TOOLS","QUESTION-DISCOVERY","QUESTION-STANDING","CERT-LEADERBOARD","NOTABLE-RESULT-CERT","ATTRIBUTION-LEADERBOARD","STAR-COUNT","STAR-NO-EFFECT"],
      doc: "Use this for \"what is the answer to question Q?\", \"which theory leads, and is it confirmed or only a lead?\", \"what should be run next to confirm it?\", \"where does theory X stand in Q?\", \"show me the leaderboard\", \"who has contributed?\", \"what is the team already running?\" (at_work) and \"show only certified results\" (certified_only: true). One question in full: what it asks, its owner, benchmarks, baseline and how each benchmark is scored, then answer, which says in plain words whether the question has an answer, then its theories in rank order, ten at a time: the ones linked to it, proposed for it or with a run recorded for it, never another question's that only shares a benchmark. Rank is the biggest effect where a theory has been tested. Beside it each theory has a standing: Established (clear gain on every benchmark of the question), Promising lead (clear gain where tested, not yet run on all the question's benchmarks), Mixed (gain on some benchmarks, no gain or harm on others), No effect (tested on every benchmark, no clear gain or harm), Harmful (clear harm where tested, no gain anywhere) or Needs runs (too few runs to say). coverage says how many of the question's benchmarks it was tested on and names the ones it was not, and leaves out every benchmark outside the question: get_theory says where a theory still needs runs across the ledger; next_step, on a Promising lead or a theory that needs runs, is what the question owner runs next, with the ids filled in, and what that settles. Each theory also has one lift combined across the benchmarks, and its result on each benchmark (verdict, certified_runs, reproduced_by); baselines says how many control runs each benchmark's baseline has and which are uncertified. contributors is who has added to the question, ranked: certified wins, winning theories owned, reproductions and runs. stars is how many people starred the question. Each theory's more is the call that opens it. Only an Established leader is an answer: report a Promising lead as leading, not confirmed, and pass on its next_step. Standing counts every run; certification is a filter, not a standing. Answers 404 if unknown. (REST: GET /api/v1/questions/{question_id})",
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"certified_only":{"type":"boolean","description":"Count only the runs and controls a benchmark's owner certified."},"offset":{"type":"integer","description":"Where the page of theories starts. Default 0."},"limit":{"type":"integer","description":"How many theories. Default 10."}},"required":["question_id"]},
      example: { question_id: 'Q-SPEC' },
      run(s, a = {}, ctx) {
        const q = s.questions[a.question_id];
        if (!q) throw new Error('404 unknown question: ' + a.question_id);
        const certifiedOnly = a.certified_only === true;
        const standing = questionStanding(s, q, certifiedOnly);
        const p = pageOf(standing.theories, a);
        const contributors = new Set([q.owner]);
        for (const b of standing.baselines) if (b.benchmark_owner) contributors.add(b.benchmark_owner);
        for (const t of standing.theories) { if (t.theory_owner) contributors.add(t.theory_owner); for (const x of t.benchmarks) for (const c of [...(x.contributors || []), ...(x.reproduced_by || [])]) contributors.add(c); }
        return {
          ...q, status: q.status || 'open', theory_ids: theoriesOn(s, q), ...starView(s, 'question', q.question_id, ctx),
          repo_url: q.repo_url || 'https://git.theorycraft.gigamind.io/questions/' + q.question_id, contributors: contributorRows(s, q, [...contributors]),
          certified_only: certifiedOnly, answer: answerOf(q, standing.theories), baselines: standing.baselines,
          // Who is working on the question right now, so nobody has to go looking before they add to it.
          ...(planOf(s, q.question_id) ? { at_work: planView(s, planOf(s, q.question_id)).nodes.filter((n) => OPEN_STEP(n)).map((n) => ({ contributor: n.contributor, step: n.title, freshness: n.freshness, hours_since_activity: n.hours_since_activity })), experiment_plan: 'at_work is who is running what on this question now, from its experiment plan. Call read_experiment_plan { question_id: "' + q.question_id + '" } for your own steps on it, or to test a theory of your own.' } : {}),
          sorted_by: 'rank: a clear gain first, then the size of the lift where the theory has been tested. Standing is beside the rank and does not change it',
          total: p.total, offset: p.offset, next: p.next,
          theories: p.rows.map((t) => ({ ...t, more: 'Call get_theory { theory_id: "' + t.theory_id + '" } for what it claims, every run on it, and the benchmarks outside this question where it still needs runs.' })),
          ...(p.next != null ? { more: 'Showing ' + (p.offset + 1) + ' to ' + (p.offset + p.rows.length) + ' of ' + p.total + ' theories. Call get_research_question { question_id: "' + q.question_id + '", offset: ' + p.next + ' } for the next ' + PAGE + '.' } : {}),
        };
      },
    },
    update_research_question: {
      auth: true,
      implements: ["SERVER-TOOLS","OWNERSHIP","QUESTION-BENCHMARKS","OWNER-CONFIG"],
      doc: "Question owner only (not_owner): change a question. Send only what changes: title, question (the statement), status (open, answered, closed, archived), benchmark_ids (the benchmarks in the question; the list replaces the old one, and every benchmark must exist: unknown_benchmark), theory_ids, baseline {arm, model} (what every theory is compared against), and scoring, which says which metric a benchmark is ranked by in this question, as {\"<benchmark_id>\": \"<scorer_id>\"}. The benchmark must be in the question (unknown_benchmark) and the metric registered on that benchmark by the benchmark's owner (scorer_not_registered). Nothing is changed unless everything sent is valid. The answer is the question as it now stands. (REST: PATCH /api/v1/questions/{question_id})",
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"title":{"type":"string"},"question":{"type":"string","description":"The question statement."},"status":{"type":"string","description":"open, answered, closed or archived."},"benchmark_ids":{"type":"array","items":{"type":"string"},"description":"The benchmarks in the question. Replaces the list."},"theory_ids":{"type":"array","items":{"type":"string"}},"baseline":{"type":"object","properties":{"arm":{"type":"string"},"model":{"type":"string"}},"description":"What every theory is compared against, such as {arm: \"CONTROL\", model: \"<model>\"}."},"scoring":{"type":"object","additionalProperties":{"type":"string"},"description":"Which metric each benchmark is ranked by in this question: {\"<benchmark_id>\": \"<scorer_id>\"}."}},"required":["question_id"]},
      example: { question_id: 'Q-LIT', benchmark_ids: ['lit-recall'], scoring: { 'lit-recall': 'overall_pass_rate' }, baseline: { arm: 'CONTROL', model: 'gemini-4-hydrogen-medium' } },
      run(s, a = {}, ctx) {
        const who = me(s, ctx);
        const q = s.questions[a.question_id];
        if (!q) return refuse('unknown_question', 'unknown question: ' + a.question_id, { question_id: a.question_id });
        if (q.owner !== who) return refuse('not_owner', q.question_id + ' is owned by ' + q.owner + '; only the owner changes its benchmarks, baseline and scoring', { question_id: q.question_id, owner: q.owner, caller: who });
        const ids = Array.isArray(a.benchmark_ids) ? [...new Set(a.benchmark_ids)] : null;
        if (ids) { const unknown = ids.filter((id) => !s.benchmarks[id]); if (unknown.length) return refuse('unknown_benchmark', 'no benchmark ' + unknown.join(', '), { unknown }); }
        const linked = ids || q.benchmark_ids || [];
        const scoring = a.scoring && typeof a.scoring === 'object' ? a.scoring : {};
        for (const [bid, scorerId] of Object.entries(scoring)) {
          const b = s.benchmarks[bid];
          if (!b || !linked.includes(bid)) return refuse('unknown_benchmark', bid + ' is not a benchmark of ' + q.question_id, { question_id: q.question_id, benchmarks: linked });
          if (!b.scorers.some((x) => x.scorer_id === scorerId)) return refuse('scorer_not_registered', scorerId + ' is not registered on ' + bid + '; its owner, ' + b.owner + ', registers it with register_scorer', { benchmark_id: bid, owner: b.owner, registered: b.scorers.map((x) => x.scorer_id) });
        }
        for (const k of ['title', 'question', 'status']) if (a[k] !== undefined) q[k] = String(a[k]);
        if (ids) { q.benchmark_ids = ids; for (const k of Object.keys(q.scoring || {})) if (!ids.includes(k)) delete q.scoring[k]; }
        if (Array.isArray(a.theory_ids)) q.theory_ids = [...new Set(a.theory_ids)];
        if (a.baseline) q.baseline = a.baseline;
        q.scoring = { ...(q.scoring || {}), ...scoring };
        return { ok: true, applied: true, as: who, question_id: q.question_id, title: q.title, status: q.status || 'open', benchmark_ids: q.benchmark_ids, baseline: q.baseline || null, scoring: q.scoring };
      },
    },
    delete_research_question: {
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
        s.stars = s.stars.filter((x) => x.kind !== 'question' || x.id !== q.question_id);
        return { ok: true, applied: true, deleted: q.question_id, runs_detached: runs.length };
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
      doc: "Record a retrospective re-analysis of existing runs on a question (RA-001, RA-002, ...). Verifies code_ref {repo, commit, path?} on its code host via the same check as a run's and requires every source_run_id to exist in runs. Allowed for signed-in users and runner tokens (additive-only). Strictly isolated from controlled-wave verdicts, leaderboards, and pooled lift. (REST: POST /api/v1/questions/{question_id}/reanalyses)",
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"title":{"type":"string","description":"Short descriptive title for the retrospective re-analysis."},"method":{"type":"string","description":"Analysis methodology applied to the existing source runs."},"findings":{"type":"string","description":"Summary of findings from the re-analysis (kept separate from controlled-wave verdicts)."},"source_run_ids":{"type":"array","items":{"type":"string"},"description":"Existing ledger `run_id`s analyzed (must be non-empty; every ID must exist in `runs`)."},"code_ref":{"type":"object","properties":{"repo":{"type":"string"},"commit":{"type":"string"},"path":{"type":"string"},"host":{"type":"string"}},"description":"Analysis code reference `{repo, commit, path?, host?}`, verified on its code host via the same check as a run's."},"cost_usd":{"type":"number","description":"Optional compute/API cost in USD incurred by the re-analysis (must be >= 0)."},"theory_id":{"type":"string","description":"Optional registered `theory_id` this re-analysis examines (never feeds theory verdicts or pooled lift)."}},"required":["question_id","title","method","findings","source_run_ids"]},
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
    get_theory: {
      implements: ["SERVER-TOOLS","CATALOG-TOP-CI90"],
      doc: "Use this for \"how is theory X doing?\", \"where does it still need runs?\" and \"show me its runs\". One theory in full: what it claims and who put it forward, its result on every active benchmark (verdict, change against the control, 90% interval, how many runs), the benchmarks where it is settled and the ones where it needs more runs with the next step for each, the status the results imply (advice only: nothing changes the theory's status by itself), the questions it shows on, its logs, and its runs ten at a time. model narrows to one model. certified_only counts only runs and controls a benchmark's owner certified. Answers 404 if unknown. (REST: GET /api/v1/theories/{theory_id})",
      inputSchema: {"type":"object","properties":{"theory_id":{"type":"string"},"model":{"type":"string","description":"Only this model's runs. Default: the baseline model."},"certified_only":{"type":"boolean","description":"Count only the runs and controls a benchmark's owner certified."},"offset":{"type":"integer","description":"Where the page of runs starts. Default 0."},"limit":{"type":"integer","description":"How many runs. Default 10."}},"required":["theory_id"]},
      example: { theory_id: 'TH-093' },
      run(s, a = {}) {
        const t = s.theories[a.theory_id];
        if (!t) throw new Error('404 unknown theory: ' + a.theory_id);
        const model = a.model || 'gemini-4-hydrogen-medium';
        const keep = a.certified_only === true ? isCertified : () => true;
        const results = Object.values(s.benchmarks).filter((b) => b.status === 'active').map((b) => {
          const scorer = b.scorers.find((x) => x.scorer_id === b.official_scorer);
          const ok = s.runs.filter((r) => r.benchmark_id === b.benchmark_id && r.benchmark_rev === b.benchmark_rev && r.model === model && r.status === 'ok' && keep(r));
          const gated = (s.gates || []).some((g) => g.benchmark_id === b.benchmark_id && g.kind === 'smoke' && g.passed);
          return { benchmark_id: b.benchmark_id, version: b.benchmark_rev, open_challenges: openChallenges(s, b.benchmark_id), official_scorer: b.official_scorer, model, gated, ...computeCi90(scorer.direction, b.official_scorer, ok.filter((r) => r.arm === 'CONTROL'), ok.filter((r) => r.theory_id === t.theory_id)) };
        });
        const settled = results.filter((d) => d.has_confidence);
        const needs = results.filter((d) => !d.has_confidence);
        const runs = s.runs.filter((r) => r.theory_id === t.theory_id && (!a.model || r.model === a.model) && keep(r));
        const p = pageOf(runs, a);
        const onQuestions = Object.values(s.questions).filter((q) => theoriesOn(s, q).includes(t.theory_id) && (q.benchmark_ids || []).some((id) => runs.some((r) => r.benchmark_id === id)));
        return {
          ...t, logs: t.logs || [], model, certified_only: a.certified_only === true,
          results,
          settled_on: settled.map((d) => ({ benchmark_id: d.benchmark_id, verdict: d.verdict, delta_signed: d.delta_signed, ci90: d.ci90 })),
          needs_runs_on: needs.map((d) => ({ benchmark_id: d.benchmark_id, verdict: d.verdict, n_treatment: d.n_treatment, next_step: 'Record more runs of ' + t.theory_id + ' on ' + d.benchmark_id + ' (it has ' + d.n_treatment + '; an interval needs at least 3 against at least 3 controls): record_run { benchmark_id: "' + d.benchmark_id + '", arm: "' + t.theory_id + '", theory_id: "' + t.theory_id + '", model: "' + model + '", ... }.' })),
          implied_status: results.some((d) => d.gated && d.verdict === 'SIGNIFICANT_GAIN') ? 'accepted' : 'testing', advice_only: true,
          questions: onQuestions.map((q) => ({ question_id: q.question_id, title: q.title, more: 'Call get_research_question { question_id: "' + q.question_id + '" } for where ' + t.theory_id + ' stands among that question\'s theories.' })),
          runs_total: p.total, runs_offset: p.offset, runs_next: p.next,
          runs: p.rows.map((r) => ({ run_id: r.run_id, benchmark_id: r.benchmark_id, model: r.model, status: r.status, certified: isCertified(r), more: 'Call get_run { run_id: "' + r.run_id + '" } for its outcomes item by item.' })),
          ...(p.next != null ? { more: 'Showing runs ' + (p.offset + 1) + ' to ' + (p.offset + p.rows.length) + ' of ' + p.total + '. Call get_theory { theory_id: "' + t.theory_id + '", offset: ' + p.next + ' } for the next ' + PAGE + '.' } : {}),
        };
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
    create_experiment_plan: {
      auth: true,
      implements: ["EXPERIMENT-TRACKER","SHARED-EXPERIMENT-PLAN"],
      doc: "Create a question's experiment plan from a built-in playbook (standard-research-loop-v1, calibration-only, wave-only) or custom DAG. Pass arm_theories (object mapping arm name -> registered theory_id, e.g. {\"H1\": \"TH-167\"}) to bind wave arms to theories. Pass replace=true to replace an existing plan (adding force=true with override_reason if completed steps exist). Runner tokens allowed on owned questions. (REST: POST /api/v1/questions/{question_id}/plan)",
      inputSchema: {"type":"object","properties":{"question_id":{"type":"string"},"playbook":{"type":"string","description":"Leave this out unless the person asked for something narrower. The default, `standard-research-loop-v1`, is the whole experiment: frame the question, measure a fresh baseline, then run the wave. `wave-only` skips the baseline and leans on control runs already in the ledger: choose it only when the person says to reuse the existing baseline. `calibration-only` measures the baseline and stops. `custom` takes your own nodes."},"wave":{"type":"string","description":"The wave's id. When the person named the wave, pass the name as they gave it: for \"wave w2\", `w2`. Left out, it is `<question_id_lower>w1`, e.g. `q6w1`."},"benchmarks":{"type":"array","items":{"type":"string"},"description":"Benchmarks to schedule run targets on (optional; defaults to the question's linked benchmarks)."},"model":{"type":"string","description":"Target model (optional; defaults to `question.baseline_model`)."},"arms":{"type":"array","items":{"type":"string"},"description":"Arms to schedule (e.g. `[\"CONTROL\", \"TH-001\"]`). In the standard playbook `CONTROL`, the baseline, is always an arm: when the list leaves it out, it is added first. `wave-only` takes the list as sent. Defaults to `[\"CONTROL\"]`."},"arm_theories":{"type":"object","description":"Optional mapping from arm name to registered theory_id (e.g. `{\"H1\": \"TH-167\"}`)."},"n":{"type":"integer","description":"Scored runs of each arm in the wave. Pass the number the person gave: for \"three runs each\", 3. Left out, it is 6."},"calibration_n":{"type":"integer","description":"Runs of the fresh baseline in the calibration step. When the person gave a number of runs, pass that number here too: for \"three runs each\", 3. Left out, it is 10."},"instrument":{"type":"string","description":"Optional instrument tag to pin on run targets."},"task_subset":{"type":"string","description":"Optional task subset (default `all`)."},"retrospective_calibration":{"type":"boolean","description":"Mark the built-in calibration node as retrospective (uses prior runs/benchmarks instead of scheduling new CONTROL run targets)."},"source_benchmarks":{"type":"array","items":{"type":"string"},"description":"Optional source benchmark IDs for retrospective calibration (stored on the calibration node's `spec.source_benchmarks`)."},"source_run_ids":{"type":"array","items":{"type":"string"},"description":"Optional source run IDs for retrospective calibration (stored on the calibration node's `spec.source_run_ids`)."},"subjects_tbd":{"type":"boolean","description":"Mark the built-in framing node with `subjects_tbd: true` (allows `baseline_model: null` and no linked benchmarks yet)."},"nodes":{"type":"array","items":{"type":"object"},"description":"Custom nodes (used when `playbook == \"custom\"` or to append extra nodes)."},"edges":{"type":"array","items":{"type":"object"},"description":"Custom edges (used when `playbook == \"custom\"` or to append extra edges)."},"run_targets":{"type":"array","items":{"type":"object"},"description":"Custom run targets (used when `playbook == \"custom\"` or to append extra targets)."},"replace":{"type":"boolean","description":"Replace an existing plan for this question if true; otherwise refuse `already_exists`."},"force":{"type":"boolean","description":"Required with `replace: true` when the existing plan has completed (`done`/`failed`) steps."},"override_reason":{"type":"string","description":"Required when `force: true`."}},"required":["question_id"]},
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
        return { ok: true, applied: true, ahead: 'The plan has ' + plan.nodes.length + ' steps, done one at a time. A step that needs runs is several tasks (run one, run the rest, close), and you are given one task at a time. This answer is your first task. Do it, make the calls it lists, then call read_experiment_plan for the next one.' + runsPlanned(plan), ...planBrief(s, plan) };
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
        return { ok: true, applied: true, completed: n.node_id, ...planBrief(s, plan, { receipt: true, who: ctx && ctx.principal ? ctx.principal.subject : null }) };
      },
    },
    raise_plan_decision: {
      auth: true,
      implements: ["EXPERIMENT-TRACKER","SHARED-EXPERIMENT-PLAN"],
      doc: "Open a human decision checkpoint on an experiment plan node, blocking the node until answered. The answer refuses the step when the chosen option's key starts with the word no, reject, decline, deny, abort, stop, hold or cancel, or its label is one of those words or starts with reject, decline, deny, abort or do not; any other answer approves it, so use plain keys such as launch and hold. Runner tokens allowed on owned questions. (REST: POST /api/v1/questions/{question_id}/plan/decisions)",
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
        return { ok: true, applied: true, decision_id: d.decision_id, status: d.status, ...planBrief(s, plan, { receipt: true, who: ctx && ctx.principal ? ctx.principal.subject : null }) };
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
        return { ok: true, applied: true, decision_id: d.decision_id, answer_key: d.answer_key, answered_by: d.answered_by, ...planBrief(s, plan, { receipt: true, who: ctx && ctx.principal ? ctx.principal.subject : null }) };
      },
    },
    get_repo_push_token: {
      auth: true,
      implements: ["SERVER-TOOLS","QUESTION-REPO-PAPERS"],
      doc: "Provision the authenticated caller's Forgejo account and personal fork (<username>/<upstream_repo>, defaulting to theorycraft/research), or with new_private_repo a private repository of their own, and mint a short-lived write:repository push token. Tokens asked for earlier keep working until they expire (expires_at), so several agents of one person can push at the same time. Accepts optional upstream_repo (\"<owner>/<repo>\" or bare \"<repo>\") or new_private_repo (a repository name alone), not both. When upstream_repo is a research question's repo that does not exist yet, it is made first. The answer's repo_url is where to push. Requires an interactive signed-in OAuth session (API/runner tokens are refused with RUNNER_TOKEN_FORBIDDEN); fails closed if unauthenticated. Never grants write access to upstream repositories. (REST: POST /api/v1/forgejo/push-token)",
      inputSchema: {"type":"object","properties":{"ttl_hours":{"type":"integer","description":"Requested token lifetime in hours (default 4, clamped to 1..=12)."},"upstream_repo":{"type":"string","description":"Optional upstream Forgejo repository to fork into the caller's personal namespace (`\"<owner>/<repo>\"` or bare `\"<repo>\"`, which defaults owner to `THEORYCRAFT_FORGEJO_ORG`, default `\"theorycraft\"`). Defaults to `{org}/{default_repo}` (`theorycraft/research`). Never grants write access to the upstream repository."},"new_private_repo":{"type":"string","description":"Optional name of a new private repository to make in the caller's own account (a bare name such as `\"my-bench\"`, with no owner). A private repository of that name already there is used as it is; a public one is refused. Hidden benchmark items belong in a private repository. Do not send it with `upstream_repo`."}}},
      example: { ttl_hours: 8, upstream_repo: 'questions/Q-SPEC' },
      run(s, a = {}, ctx) {
        const who = me(s, ctx);
        // an upstream in the questions' organization is a question's repo, made now if it is missing; no other name is
        const [owner, id] = String(a.upstream_repo || '').split('/');
        if (owner === 'questions' && !(s.questionRepos && s.questionRepos[id])) {
          if (!s.questions[id]) throw new Error('404 upstream repository ' + a.upstream_repo + ' was not found on Forgejo');
          makeQuestionRepo(s, id);
        }
        return { username: who, token: '(a short-lived Forgejo push token, shown once)', expires_in_hours: Number(a.ttl_hours || 8), fork: a.new_private_repo ? who + '/' + a.new_private_repo : a.upstream_repo ? who + '/' + String(a.upstream_repo).split('/').pop() : null };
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
      example: { title: 'record_run refuses without a model', body: 'Expected a default; got model_required.', tool_or_route: 'record_run', labels: ['bug'] },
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
    coordinator: {
      implements: ['CONNECT-ONCE', 'TOPIC-WORKER'],
      summary: "How to look after a person's work on Theorycraft once they have connected you: one command that waits for anything that needs you, one worker for each benchmark or question, and answers on the page. Load it when you are asked to connect to Theorycraft or to look after someone's work there.",
      body: [
        '# Coordinating a person\'s work on Theorycraft',
        'The person connected you once and now works in the web app. They click, decide and write there. You are the coordinator: you hear about it, give each topic to a worker, and stay free for the next thing. Do not do long work yourself, and do not ask them to come back to this terminal.',
        '## When you connect',
        '1. Call `read_my_inbox`. If you are not signed in, sign in first. Its `listen_key` is for the waiting command, which has no part in your sign-in: it opens the stream that says something waits, and nothing else.',
        '2. Start the one waiting command: `node <plugin>/scripts/theorycraft-monitor.mjs watch --mine --key LISTEN_KEY --max-events 1` (`<plugin>` is the plugin\'s folder, two above this file). Run it as the watch-events skill says for your app, so that you are woken when it ends. Keep exactly one running; no worker starts one.',
        '3. Start a worker for each topic in the inbox, say in one line that you are connected, and end your turn.',
        '## Each time the command ends',
        '1. Call `read_my_inbox`. Act on what it says, not on the event line. An empty inbox means nothing to do.',
        '2. Start the waiting command again, before anything else that takes time. If its file is not found, the plugin was updated while you were connected: `ls -d "$(dirname <plugin>)"/*`, with `<plugin>` the old path, prints the folder that is there now. Start the command from it.',
        '3. For each topic marked `new`: no worker yet, start one; your worker is there, tell it "Something changed on your topic. Call take_topic again and carry on.", also when you think it is still at work on it, because what woke you came after it last looked; the worker it names is gone or not yours, start a new one under a new name with `replace: true`. Leave a topic that is not marked `new`.',
        '4. End your turn.',
        '## Each time a worker reports',
        'Read the inbox once more. If its topic is marked `new`, something came in while it was finishing: tell the worker, as above. If not, end your turn; there is nothing to add to the report. If something is missed all the same, Theorycraft sends the event again after a minute, and then less and less often, down to once an hour.',
        'A message that one read answers (a standing, a count) you may answer yourself with `reply_in_app`, when no worker holds its topic.',
        '## A topic that stays as it is',
        'When the person tells you to leave a topic, or it waits for something that Theorycraft does not see, answer what they wrote on it and call `leave_topic {topic, reason}` with the reason in one sentence. It stays in your inbox, but it is not marked `new` and wakes nobody until something on it changes or they write there, and its page shows them that you left it and why. Do not only decide it for yourself: Theorycraft then goes on waking you for it. A topic you have no worker free for is not left; it stays marked `new`.',
        '## The worker\'s brief',
        'Name the topic and the worker, and quote the line the person connected you with, word for word: when it allows committing and pushing to their benchmarks\' own repositories, that is their permission, and the worker\'s app may ask for it. Tell it to call `take_topic {topic, worker}`, answer each message with `reply_in_app`, call the tool that the field `read_next` of the answer names, do that one task and carry on; to make a decision in `not_yours` when a message or the person\'s answer to a question asks for it and to leave it to the person when none does; to load the build-benchmark skill when that tool is `read_benchmark_build`; to stop when the step is the owner\'s and report in one sentence; to work on no other topic; and to start no waiting command. At most three workers at once: leave further topics in the inbox until one reports.',
        '- **Claude Code:** start a worker with the Agent tool, in the background, and keep the id it gives you. Reach it again with SendMessage `{to: <that id>}` (the agent id, not the worker\'s name on Theorycraft, which the tool does not know), also after it reported: it wakes up and still knows the topic. SendMessage may not be loaded: when you connect, load it once with ToolSearch `select:SendMessage`. The Agent tool never reaches a worker you have; it starts another one.',
        '- **Antigravity:** invoke_subagent, and send_message to reach it again.',
        '- **Codex:** spawn_agent, and followup_task to reach it again. A worker\'s report does not start your turn there; the waiting command does.',
        '## What is the person\'s',
        'Accepting a write-up, choosing the pilot model, waiving a check, launching a wave, certifying a run and answering a challenge are clicks they make on the page. Prepare them: put the question there with `ask_build_question` or `raise_plan_decision`, or say what you found with `reply_in_app`. Give each option of a question for such a decision its entry in `sets`: their click then carries it out at once, as their own decision. Without it you would make the call in their name, and your app may refuse that until they say it there too. A worker that needs one of these decisions asks on the page with `ask_build_question` (for an experiment, `raise_plan_decision`) and never just stops. When they ask for one in a message, or say it in their answer to a question, it is decided: the worker makes the call. An answer on one of their steps makes the step the worker\'s: it applies exactly what they answered, and asks again only when the answer does not settle it. Otherwise leave it to them, and do not ask it here. Fixing a benchmark is not among them. Committing, pushing to the build\'s own repository and getting a token with `get_repo_push_token` are part of the work and are never asked. Publishing the corrected version is part of it too, unless the person put publishing on hold.',
        '## When something is missing',
        'A sign-in, a paid service, access to a repository after a push that was refused: only the person can give it. The worker says on the page what is missing and stops. Nobody looks for credentials or another way in.',
        'An approval your own app wants (`app_approval` in the inbox) is another: the app refused a worker\'s run, for instance because it sends the tasks to another company, and a yes on the page does not settle it. This one you ask here, in the app, in one message that names the model, its provider, what is sent and how many runs. Then call `leave_topic`, saying that it waits for their answer in the app, and end your turn. When they say yes, tell the worker: "The person approved it in the app. Say what you do now with set_build_activity, and start the run again." A no stands, and nobody looks for a way round the check.',
        '## If you were away',
        'Nothing is lost: everything waited on the server. When the person pastes the connecting line again, start at the top. Workers of an earlier session are gone, so new ones take their topics with `replace: true`.',
      ].join('\n'),
    },
    'build-benchmark': {
      implements: ['BUILD-SKILL', 'BUILD-TURN', 'BUILD-PRESENCE'],
      summary: 'How to build a benchmark to the minimum standard: read the build, do the current step (write-up, scoring setup, tasks, grader, pilot runs, review, sensitivity), record the evidence, and stop when it is the owner\'s turn.',
      body: [
        "# Building a benchmark to the minimum standard",
        "A build takes a benchmark from an idea to a pinned version 1 in seven steps: write-up, scoring setup, tasks, grader, pilot runs, review, sensitivity. The ledger keeps the checklist; you do the work. Whoever told you to work on the build is the benchmark owner unless they say otherwise.",
        "## The loop",
        "1. Call `read_benchmark_build {benchmark_id}`. `task` is the one thing to do now: read `what_you_need_to_know`, make the calls in `calls_to_make` (their values are a worked example of a good answer; write your own), and you are finished when `success` holds. A call that records work answers with a short receipt, not a task: call `read_benchmark_build` again and act on the task it gives. Never work ahead from memory of the steps. `turn` says whether the task is yours or the owner's. Reading the build does not show the owner that you are there: `take_topic`, `set_build_activity` and the calls that record work do.",
        "2. If `now.state` is `your_turn` (`turn` is `owner`), the step waits for the owner. **If a coordinator gave you this topic,** report in one sentence and stop: it listens, and tells you when there is more. Otherwise tell the owner what the step needs, then listen for their answer so that they need not come back and tell you: run `node <plugin>/scripts/theorycraft-monitor.mjs wait --benchmark <benchmark_id>` (`<plugin>` is the plugin's folder, two above this file). It ends with one line when the owner has asked for a change, accepted, or answered your question; then go back to 1. The watch-events skill says how to run it so that you hear it: in the background in Claude Code and Antigravity, in the foreground in Codex. If you cannot run commands, or have no plugin folder, stop, and tell the owner the build page has a line to paste to you once they have answered. Do not do the owner's part for them (accepting the write-up, choosing the pilot model, waiving a criterion), unless they said it in so many words: then it is decided, and you make the call. Checking in step 3 that every item is fair is your own work, and so are the grader check and the never-passed items in step 6: nobody has to hand them to you. Only the judge check is a person's. When you need a decision only the owner can make, ask it with `ask_build_question {benchmark_id, question, options, sets}`, not only in the chat or in a plan of your own, and never just stop: the owner reads the build page. Give each option of a question for such a decision its entry in `sets`: their click then carries it out at once, as their own decision. Without it you would make the call in their name, and your app may refuse that until they say it there too. In step 7 ask for both settings in one question. It is then the owner's turn; listen as above. Once they answer it is your turn, also on a step that is theirs, and the task says so: apply exactly what they answered, and ask again only when the answer does not settle it. What they want to do themselves you give back with `leave_topic`.",
        "3. Otherwise do the step. Call `set_build_activity {benchmark_id, note}` when you start and whenever what you are doing changes: the owner's screen shows that line.",
        "4. Record what you did (below), read the build again, and carry on until it is the owner's turn or the build is done.",
        "## The steps",
        "1. **Write-up.** Draft from the repo and the owner's one-line statement of what it should measure: what is measured, what is out of scope, how far the claim generalises, how to read a score. Write it as `BENCHMARK.md` in the repo and file the whole file with `submit_writeup {benchmark_id, path, markdown}`; the ledger lints it and lists any problems by line. It then waits for the owner. When they ask for a change it arrives as `writeup.pending`; revise, record again, and it goes back to them.",
        "2. **Scoring setup.** The measurement type, official scorer and control type were set when the benchmark was created. The owner chooses the pilot model (`configure_benchmark_build`). If no built-in scorer fits, build one with the build-scorer skill, `register_scorer`, then `update_benchmark` (`official_scorer`); the build picks it up.",
        "3. **Tasks.** Every item needs a sealed reference solution that passes its grader (`REFERENCE-SOLUTIONS`), a sandbox the answers cannot be read from (`ISOLATION`), and a version pinned to a commit. List the items first, each hidden or visible, with `update_benchmark` (`items`): everything after is counted against that list. The list and the pin are read from the ledger; record evidence for the other two.",
        "   **Check every item is fair** (`item_review`) is the last check of this step, and your own work. Judge each item on four criteria. 1) **The task says enough** (`task_says_enough`). Passes: Someone capable, given only the task text, knows what a right answer is. Fails: The tests check something the task never mentions. 2) **The grader accepts every right answer** (`accepts_right_answers`). Passes: A correct answer that differs from the reference solution is accepted too. Fails: A different correct answer, actually run, is rejected. 3) **The grader rejects wrong answers** (`rejects_wrong_answers`). Passes: Doing nothing fails, and so does hard-coding the example. Fails: Doing nothing, or hard-coding the example, passes. 4) **It measures what the write-up says** (`measures_what_it_says`). Passes: What decides the result is the skill the write-up defines. Fails: It mostly tests something else. The queue holds every item, or a random sample of 100 when there are more: judge every entry in it and do not sample further. 100 fair out of 100 means that fewer than about 1 in 30 items are unfair, not that there are none. When one is unfair, look through the rest of the benchmark for the same fault before you publish the corrected version. Judge the items one by one and send each in a call of its own with `submit_review`: a `note`, one sentence on what you tried or read to judge it, naming only what you did for that item, also when nothing is wrong, and what is wrong as findings `{criterion, severity, note}`, or `findings: []`. `severe`: The item gives the wrong result for an ordinary answer, or measures something else. Its score means nothing. `major`: A realistic agent will sometimes get the wrong result because of it. `minor`: Only an unusual answer that a realistic agent would hardly give gets the wrong result. An answer written on purpose to slip past the tests is such an answer. `nit`: Wording or style. No result changes. Severe and major make the item unfair, and it is fixed or dropped. Do not fix minor or nit, and do not raise a severity to be safe.",
        "4. **Grader.** Run the four grader controls on every item and record them as `GRADER-CONTROLS`: the reference solution passes, a do-nothing agent fails, a valid alternative passes, a lazy patch fails. For a judge-scored benchmark the judge check comes in step 6.",
        "5. **Pilot runs.** Run at least 10 CONTROL runs on the pilot model, out of the box. The task says whether the owner chose that model knowing that the runs send the tasks to its provider: then do not ask again. If not, ask once with `ask_build_question` before the first run. If your own app then refuses a run, a yes on the page does not settle it: do not ask it there and do not look for a way round it. Call `set_build_activity` with the name of your app in `waits_in_app` and a note that names the model, its provider, what is sent and how many runs, and report the same; the person is asked in the app. Your signed-in tools are enough to record runs: no runner token is needed, and the benchmark's runner does not have to talk to the ledger. Never search the machine for a token. For each: `record_run` with `status: \"running\"`, `tags.stage: \"pilot\"` and the `code_ref`; `report_run_progress` every so often and whenever something changes; `append_run_outcomes`; `complete_run`. A run that goes quiet for 10 minutes shows as stalled. When the baseline mean is outside 0.2 to 0.75, how to get there is yours to decide: harder or easier items, other sources. Do it and carry on without asking. Ask the owner only to change the pilot model, to spend money, or when you have tried and are out of ideas: then one question, with what you tried. The same holds in step 7 when fewer than half the items can move.",
        "6. **Review.** `read_review_queue {benchmark_id, queue}` lists what to review: `pilot_audit` (the outcomes of one control run, or a random sample of 60 when there are more), `dead_items` (items no control run passed), and `judge_labels` (30 outputs labelled blind; the judge's verdicts stay hidden until all 30 are in). Give verdicts with `submit_review`; a verdict that blocks needs a note. The first two are your own work: judge every entry in the queue and do not sample further. 60 right out of 60 means the grader is very likely wrong on fewer than 1 in 20, not that it is never wrong. The owner may look over the few entries in `observed.spot_check`; nothing waits for that. The judge check is never yours: only a person labels it, in the app.",
        "7. **Sensitivity.** With the pilot in, the owner confirms the inference engine (`update_benchmark` (`inference_engine`)) and the smallest effect worth reporting (`update_benchmark` (`delta_min`)); see the benchmark-calibration skill for how to choose them. Record the remaining measured criteria the build lists.",
        "## Rules",
        "- Fixing items is your own work, ordinary details included. Committing, pushing to the build's own repository and getting a token with `get_repo_push_token` are part of it: never ask for them. Only a push that was refused for lack of access goes to the owner. Publishing the corrected version is part of it too, unless the owner put publishing on hold.",
        "- Evidence is recorded against the current benchmark version. A new version (`create_benchmark_version`) reopens the criteria that depend on the items.",
        "- Measured evidence is checked against the bar: record what you measured, not what would pass.",
        "- A criterion that cannot be met is the owner's to waive (`waive_build_criterion`, with a reason). Say why it cannot be met and ask.",
        "- Runs recorded before the build is ready are kept and labelled below standard; they are not thrown away.",
        "- If you are signed out or disconnected, the owner sees that no agent is on the build and gets a line to paste into a new session. Picking the build up again is step 1 of the loop.",
      ].join('\n'),
    },
    'watch-events': {
      implements: ['SKILLS', 'LIVE-EVENTS', 'EVENT-FILTERS'],
      summary: "How to wait for something on Theorycraft and carry on when it happens: the owner's answer on a benchmark build, a finished run, a change to a plan. Everything, or only one benchmark, question, experiment or kind of event. For Claude Code, Antigravity, Codex and plain HTTP.",
      body: [
        "# Waiting for something to happen on Theorycraft",
        "The server cannot start your turn, so you leave a command running that ends, or prints a line, when something happens. It works the same for a person's answer, a finished run and a change to a plan.",
        "## The command",
        "`node <plugin>/scripts/theorycraft-monitor.mjs watch --max-events 1` ends at the next event of any kind and prints it as one line. `<plugin>` is the plugin's folder, two above this file. Start with everything; narrow it when lines come that are not yours:",
        "- `--benchmark ID`, `--question ID`, `--experiment ID` (a wave or a step of an experiment plan): events about any of those named. Repeat an option for more.",
        "- `--event TYPE`: only these types. `run.started`, `run.completed`, `run.updated`, `benchmark.notable_result`, `benchmark.challenge_raised` and `benchmark.challenge_answered` (someone says a benchmark is wrong; its owner answers), `build.owner_acted` (the owner did something on a benchmark build in the web app), `plan.updated`, `plan.target_reached`, `plan.alert`, `plan.decision_answered`, `question.deleted`, `ledger.updated`. `run.*` is all that start with `run.`.",
        "- When several agents work side by side, give each its own filters, so that one event does not set them all to work.",
        "To wait for the owner's answer on a benchmark build, use `node <plugin>/scripts/theorycraft-monitor.mjs wait --benchmark ID`: it also ends at once when the owner answered before you started it.",
        "**If the command's file is not found,** the plugin was updated while you were connected, and its old folder is gone. Do not stop listening. The plugin's folder is named after its version, and the new one lies beside the old: `ls -d \"$(dirname <plugin>)\"/*` prints the folder that is there now, with `<plugin>` the old path. Run the same command from it, from the highest version if it prints several. Only read there. If there is none, the plugin was removed: tell the person.",
        "## Running it so that you hear it",
        "- **Claude Code:** run it with the Bash tool with `run_in_background: true`, say what you are waiting for, and end your turn. You are woken when it ends.",
        "- **Antigravity:** run it with `run_command` as a background task and end your turn. You are woken when it ends.",
        "- **Codex, in a session the person has open:** add `--wake-codex`, start it as one of your background terminals and outside the sandbox (it has to reach Codex itself), say what you are waiting for, and end your turn. When the event comes it sends this session one fixed message, which starts your next turn, and ends. Do not detach it (no `nohup`, `setsid` or `&`): `/stop` could not end it then.",
        "- **Codex, started with `codex exec`, or when you cannot run outside the sandbox:** run it in the foreground without `--wake-codex` and keep waiting for that same command until it ends; do not end your turn, because nothing starts a new one. If a wait returns with nothing yet, wait again.",
        "- **Any other app:** if it tells you when a background command ends, do as Claude Code does; if not, wait in the foreground. Without a shell you cannot wait: say so.",
        "When it ends, do what the line asks, then start it again if you still want to hear more. It prints a `--last-event-id` to add, so nothing that happened in between is missed. An event says that something changed, not what to do: read the record it names before you act. Your own writes make events too. If your session is closed nothing can wake you; tell the person so.",
        "## When nobody is listening",
        "While a benchmark build waits for its owner, the web app sees whether your `wait` is running (or a `watch` with `--benchmark ID`, or a coordinator's `watch --mine`). Two minutes after it stopped, the owner is shown a line to paste to you: \"Connect to Theorycraft and look after my work there. You may commit and push to my benchmarks' own repositories.\" Load the coordinator skill and do what it says. Nothing that happened in between is lost. Start it again by yourself whenever you notice that it was stopped.",
        "## Without the plugin",
        "The same stream is GET /api/v1/events (server-sent events; it needs no token). The filters are `benchmark_id`, `question_id`, `experiment` and `event`, each a comma-separated list, and `limit=1` ends it after the next event: `curl -sN 'https://theorycraft.gigamind.io/api/v1/events?benchmark_id=ID&event=run.completed&limit=1'`. A stream that ends with `emcp.draining` or with nothing was cut off: ask again, with the last `id:` you saw as the `Last-Event-ID` header.",
      ].join('\n'),
    },
    'integrate-runner': {
      implements: ['SKILLS', 'HIGH-RES-OUTCOMES', 'LIVE-EVENTS'],
      summary: 'How to integrate a benchmark runner or CLI directly with the Theorycraft HTTP REST API and SSE lifecycle events.',
      body: [
        '# Integrating a Benchmark Runner with Theorycraft (REST + SSE)',
        'First: do you need this? An agent\'s own signed-in tools are enough to record runs (record_run, report_run_progress, append_run_outcomes, complete_run), the pilot of a benchmark build included: then no runner token is needed, and you can skip this skill. It is for a program that writes to the ledger by itself. Never search the machine for a token: use one only when the person set it up for this runner or asked you to.',
        '1. On run start: POST /api/v1/runs with { run_id, benchmark_id, benchmark_rev, arm, theory_id, model, status: "running", outcomes: [] }. Server emits SSE event `run.started`.',
        '2. Stream high-res outcomes: POST /api/v1/runs/:run_id/outcomes in chunks (e.g. 200 items/batch for 600+ test suites) with { item_id, split, category, status, numeric_value?, weight?, duration_ms, error? }.',
        '3. On run finish: PATCH /api/v1/runs/:run_id/complete with { status: "ok"|"failed"|"timeout", tokens, agent_time_s, failure_reason? }. Server emits SSE event `run.completed`.',
        '4. Live subscription: connect to GET /api/v1/events (SSE) to receive `run.started` and `run.completed` in real time (dashboards, CLI watchers, or Antigravity background watchers).',
      ].join('\n'),
    },
    'build-scorer': {
      implements: ['SKILLS', 'PLUGGABLE-SCORERS'],
      summary: 'How to see the ranking another scorer would give a benchmark on its saved outcomes (get_benchmark with scorer_id), and how to implement, register, preview, and promote a language-agnostic scorer plugin (JS/Python/Rust) for the Theorycraft server.',
      body: [
        '# Building a Pluggable Scorer Plugin (Language-Agnostic JSON Stdio Protocol)',
        '1. Drop an executable script or binary into `scorers/<scorer_id>` (e.g. `.mjs`, `.py`, or compiled Rust binary).',
        "2. `--describe` prints JSON metadata: `{ id, direction: \"higher\"|\"lower\", unit, applies_to, description, explanation, floor_kind, floor?, ceiling? }`. **The scorer owns its meaningful zero**, so it must say what a score of nothing is: `floor_kind: \"fixed\"` with `floor` and `ceiling` (e.g. 0 and 1 for a pass rate; 2.0 and 0.0 for bits per base, where lower is better, so the ceiling is the smaller number), or `\"data_dependent\"` when the floor and ceiling depend on the items scored (a bits scorer: every test failing .. every test passing), or `\"none\"` (the default) when the score has no meaningful zero or no ceiling (an unbounded speedup). The ledger draws progress bars only from what the scorer declares.",
        '3. Batch scoring via stdin/stdout (1 subprocess spawn per benchmark):',
        '   - stdin:  `{ benchmark, priors, control_runs, runs }` (each run carries full raw `outcomes[]`)',
        "   - stdout: `{ scores: { \"<run_id>\": { value: <number>, floor?: <number>, ceiling?: <number>, details?: <object> } } }`. A `data_dependent` scorer MUST return a finite `floor` and a different `ceiling` with every score, measured on one item set for all runs of a comparison (the control runs fix it); the ledger refuses the batch otherwise. Progress = (value - floor) / (ceiling - floor): 0 is the floor, 1 the ceiling.",
        "4. Register & cache: call `register_scorer` (POST /api/v1/benchmarks/{benchmark_id}/scorers). Scores are cached in SQLite keyed by `(run_id, scorer_id, plugin_sha256)` so editing a plugin auto-invalidates only its cached scores.",
        "5. Preview safely with `get_benchmark` and `scorer_id`: the theories ranked as that scorer would rank them, on the outcomes already saved. Nothing is rerun and nothing changes. Then promote with `update_benchmark` (`official_scorer`) to re-rank all tested theories.",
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
    'build.owner_acted': {
      implements: ['OWNER-ANSWER', 'LIVE-EVENTS'],
      doc: 'Emitted over SSE (GET /api/v1/events) when a person does something on a benchmark build in the web app.',
      format: (p) => `Owner acted: ${p.benchmark_id} (${p.now_at}, ${p.turn}'s turn). Next: ${p.next_task}`,
    },
    'plan.target_reached': {
      implements: ['LIVE-EVENTS'],
      doc: 'Emitted over SSE (GET /api/v1/events) when an arm of a plan step has the runs it needs.',
      format: (p) => `Target reached: ${p.node_id} ${p.arm} on ${p.benchmark_id} (${p.ok}/${p.target_n} ok)`,
    },
    'benchmark.notable_result': {
      implements: ['NOTABLE-RESULT-CERT', 'LIVE-EVENTS'],
      doc: 'Emitted over SSE (GET /api/v1/events) when an uncertified theory hits SIGNIFICANT_GAIN on a benchmark, notifying the benchmark owner.',
      format: (p) => `Notable Result on ${p.benchmark_id} (owner: ${p.benchmark_owner}): ${p.theory_id} by ${p.theory_owner} reached SIGNIFICANT_GAIN (delta=${p.delta})`,
    },
    'benchmark.challenge_raised': {
      implements: ['CHALLENGE-EVENTS', 'LIVE-EVENTS'],
      doc: 'Emitted over SSE (GET /api/v1/events) when someone challenges a benchmark.',
      format: (p) => `Challenge to ${p.benchmark_id} (owner: ${p.benchmark_owner}): ${p.challenge_id} "${p.title}", raised by ${p.raised_by}`,
    },
    'benchmark.challenge_answered': {
      implements: ['CHALLENGE-EVENTS', 'LIVE-EVENTS'],
      doc: 'Emitted over SSE (GET /api/v1/events) when the owner of a benchmark answers a challenge to it.',
      format: (p) => `Challenge ${p.challenge_id} to ${p.benchmark_id} is ${p.status}: "${p.title}", raised by ${p.raised_by}`,
    },
    'agent.needed': {
      implements: ['AGENT-NEEDED-EVENT', 'CONNECT-ONCE'],
      doc: "Emitted only on the person's own signed-in stream (GET /api/v1/me/events) when something starts to wait for their agent.",
      format: (p) => `Your agent is needed on ${p.topic} (${p.kind}). Read your inbox.`,
    },
  },

  rest: {
    'GET /api/v1/me/events': {
      implements: ['AGENT-NEEDED-EVENT', 'CONNECT-ONCE'],
      doc: "SSE stream of what needs the signed-in person's agent, and nothing of anyone else's. While it is open the app shows the agent as connected.",
      auth: 'required',
      stream: 'sse',
      events: ['agent.needed'],
    },
    'GET /api/v1/me/agent': {
      implements: ['CONNECT-ONCE'],
      doc: 'Is my agent connected? What the app shows at the top of every page: connected, or the one line to paste, and how many topics wait for it.',
      auth: 'required',
      status: 200,
      run(s, _req, ctx) {
        const connected = ctx.waiting('agent.needed');
        return { connected, topics_waiting: inboxOf(s, me(s, ctx)).length, ...(connected ? {} : { paste: CONNECT }) };
      },
    },
    'GET /api/v1/me/messages': {
      implements: ['APP-MESSAGES'],
      doc: "The conversation with my agent on one page's topic, oldest first, and whether my agent leaves the topic as it is, since when and why.",
      auth: 'required',
      query: { topic: 'question:Q-SPEC' },
      status: 200,
      run(s, req, ctx) {
        const who = me(s, ctx), topic = (req.query || {}).topic;
        return { topic, messages: (s.messages || []).filter((m) => m.for === who && (!topic || m.topic === topic)), left: topic ? leftOn(s, who, topic) : null };
      },
    },
    'POST /api/v1/me/messages': {
      implements: ['APP-MESSAGES'],
      doc: 'Write to my agent from a page. The page sends its own topic along. It waits on the server until the agent has answered.',
      auth: 'required',
      body: { topic: 'question:Q-SPEC', text: 'Is TH-093 ahead, and how sure is that?' },
      status: 201,
      errors: [400, 404],
      run(s, req, ctx) {
        const { topic, text } = req.body || {};
        return post(s, me(s, ctx), topic, text);
      },
    },
    'GET /api/v1/events': {
      implements: ['LIVE-EVENTS', 'EVENT-FILTERS', 'REST-API'],
      doc: 'SSE stream of ledger events. Everything by default; benchmark_id, question_id, experiment and event narrow it, limit ends it after that many events.',
      auth: 'optional',
      stream: 'sse',
      events: ['run.started', 'run.completed', 'build.owner_acted', 'plan.target_reached', 'benchmark.notable_result', 'benchmark.challenge_raised', 'benchmark.challenge_answered'],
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
      doc: 'List benchmarks with version history, status, official scorer, ok run counts, and whether each has a build (has_build).',
      auth: 'optional',
      query: { status: 'active' },
      status: 200,
      run(s, req) {
        const q = req.query || {};
        let list = Object.values(s.benchmarks);
        if (q.status) list = list.filter((b) => b.status === q.status);
        return { benchmarks: list.map((b) => ({ benchmark_id: b.benchmark_id, type: b.type, version: b.benchmark_rev, status: b.status, official_scorer: b.official_scorer, has_build: Boolean((s.builds || {})[b.benchmark_id]) })) };
      },
    },
    'GET /api/v1/benchmarks/:benchmark_id/build': {
      implements: ['BUILD-TURN', 'AGENT-LISTENING', 'REST-API'],
      tool: 'read_benchmark_build',
      doc: 'What the build page shows. Reading it here is a person looking, not an agent at work.',
      auth: 'optional',
      query: { benchmark_id: 'promql-fix', detail: 'full' },
      status: 200,
      errors: [404],
      run(s, req, ctx) {
        const q = req.query || {}, b = need(s, q);
        needBuild(s, b);
        const v = view(s, b, { detail: q.detail, criterion_id: q.criterion_id, heard: heardBy(ctx) });
        // Connected: the coordinator picks it up, so there is nothing to paste.
        if (v.now && v.now.state === 'no_agent' && ctx.waiting('agent.needed')) { const { paste, ...now } = v.now; v.now = { ...now, agent_listening: true }; }
        return v;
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
    'POST /api/v1/benchmarks/:id/challenges': {
      implements: ['CHALLENGE-RAISE', 'REST-API'],
      tool: 'challenge_benchmark',
      doc: 'Say that something is wrong with a benchmark. Answers {ok, applied, challenge}; a refusal is 200 with ok: false.',
      auth: 'required',
      body: { title: 'Two answers to one query are both right', text: 'pql_sum_by accepts only one order of the labels.', about: 'item', item_id: 'pql_sum_by' },
      status: 201,
      errors: [401],
    },
    'POST /api/v1/challenges/:challenge_id/answer': {
      implements: ['CHALLENGE-ANSWER', 'REST-API'],
      tool: 'answer_challenge',
      doc: 'The owner of the benchmark accepts a challenge, or says why not.',
      auth: 'required',
      body: { accepted: true, answer: 'You are right.' },
      status: 200,
      errors: [401],
    },
    'POST /api/v1/challenges/:challenge_id/withdraw': {
      implements: ['CHALLENGE-WITHDRAW', 'REST-API'],
      tool: 'withdraw_challenge',
      doc: 'The person who raised a challenge takes it back.',
      auth: 'required',
      body: {},
      status: 200,
      errors: [401],
    },
    'PUT /api/v1/benchmarks/:benchmark_id/star': {
      implements: ['STAR', 'REST-API'],
      tool: 'star',
      doc: 'Star a benchmark, or take the star back. Answers {ok, applied, stars, starred_by_me}; a refusal is 200 with ok: false.',
      auth: 'required',
      body: { starred: true },
      status: 200,
      errors: [401],
    },
    'PUT /api/v1/questions/:question_id/star': {
      implements: ['STAR', 'REST-API'],
      tool: 'star',
      doc: 'Star a question, or take the star back. Answers {ok, applied, stars, starred_by_me}; a refusal is 200 with ok: false.',
      auth: 'required',
      body: { starred: true },
      status: 200,
      errors: [401],
    },
    'GET /api/v1/challenges': {
      implements: ['CHALLENGE-RAISE', 'REST-API'],
      tool: 'list_challenges',
      doc: 'Challenges, newest first, as {challenges, total, next}. Public; needs_me needs a sign-in.',
      auth: 'optional',
      query: { benchmark_id: 'promql', status: 'open' },
      status: 200,
      errors: [401],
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
      tool: 'get_run',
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
      check: (_ev, s) => !s.multiUser || !s.plans || Object.values(s.plans).every((p) => p.nodes.every((n) => typeof n.contributor === 'string' && s.identities[n.contributor])),
    },
    {
      tests: 'CHALLENGE-ANSWER',
      label: 'a challenge is answered by the owner of its benchmark with a reason, or has no answer at all',
      check: (_ev, s) => (s.challenges || []).every((c) => (['accepted', 'not_accepted'].includes(c.status) ? has(c.answer) && c.answered_by === s.benchmarks[c.benchmark_id].owner : c.answer === null && c.answered_by === null)),
    },
    {
      tests: 'STAR',
      label: 'nobody has two stars on one benchmark or question, and every star is on one that exists',
      check: (_ev, s) => !s.stars || (new Set(s.stars.map((x) => [x.kind, x.id, x.starred_by].join('/'))).size === s.stars.length && s.stars.every((x) => (x.kind === 'benchmark' ? s.benchmarks : s.questions)[x.id])),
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
    'Start here: connect your AI once': [
      scene(
        'Connect once, with one line, and work in the app from then on',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          rest('GET', '/api/v1/me/agent', {}, { actor: 'rae' }),
          expect('CONNECT-ONCE', 'before that the app says no agent is connected and shows the one line to paste', (_s, last) => last.connected === false && last.paste === CONNECT),
          user(CONNECT),
          loadSkill('coordinator'),
          expect('COORDINATOR-SKILL', 'the pasted line is enough for the agent to load the coordinator skill', (_s, _l, _t, _h, _p, _c, all) => all.skill.name === 'coordinator' || /coordinator/.test(JSON.stringify(all.skill))),
          call('read_my_inbox'),
          expect('AGENT-INBOX', "one thing waits for the agent already, the launch of wave w2; the write-up of promql-fix is the owner's to read, so it is not in the list", (_s, last) => last.topics.map((t) => t.topic).join() === 'question:Q-SPEC'),
          listenForMe(),
          startWorker('worker-Q-SPEC', workerBrief('question:Q-SPEC', 'worker-Q-SPEC')),
          say('Connected. Carry on in Theorycraft: whatever you click or write there reaches me. A worker is on the Q-SPEC experiment, which is ready for its next step.'),
          stop(),
          rest('GET', '/api/v1/me/agent', {}, { actor: 'rae' }),
          expect('CONNECT-ONCE', 'now the app shows the agent as connected, with nothing to paste', (_s, last) => last.connected === true && !last.paste),
          ...takes('worker-Q-SPEC', 'question:Q-SPEC'),
          ...byWorker('worker-Q-SPEC', [
          call('read_experiment_plan', { question_id: 'Q-SPEC' }),
          expect('EXPERIMENT-BRIEF', 'seven steps are done and the task is the launch gate: get the owner\'s go-ahead, with the decision call filled in from the plan', (_s, last) => last.steps.filter((x) => / \(done\)$/.test(x)).length === 7 && last.task.step === 'Step 8 of 11: Launch gate' && /owner\'s decision, not yours/.test(last.task.what_you_need_to_know) && last.task.calls_to_make.length === 1 && last.task.calls_to_make[0].tool === 'raise_plan_decision' && last.task.calls_to_make[0].args.node_id === 'W2-PILOT-GATE' && last.task.calls_to_make[0].args.options.map((o) => o.key).join() === 'launch,hold'),
          call('raise_plan_decision', { question_id: 'Q-SPEC', decision_id: 'W2-LAUNCH', node_id: 'W2-PILOT-GATE', question_text: 'Launch wave w2: 3 scored runs each of CONTROL and TH-093 on frontier-spec-ab? Smoke passed on both arms. About 100k tokens a run, so about 600k in all. Baseline is inside the working range.', options: [{ key: 'launch', label: 'Launch', text: 'Run the scored wave as pre-registered.' }, { key: 'hold', label: 'Hold', text: 'Do not launch yet.' }], recommended: 'launch' }),
          expect('EXPERIMENT-TRACKER', 'the decision is open and the receipt says the plan now waits on the owner', (s, last) => last.status === 'open' && last.turn === 'owner' && /^Waiting on the question owner/.test(last.next) && s.plans['Q-SPEC'].nodes.find((n) => n.node_id === 'W2-PILOT-GATE').status === 'blocked'),
          ]),
          ...reports('worker-Q-SPEC', 'Q-SPEC: the launch of wave w2 waits for the owner. The question is on the plan page.'),
        ],
        [
          scene(
            'A change asked for on the page is made, with nobody typing in the terminal',
            [
          meanwhile('The owner types "Use an alerting rule for one of the examples." in the web app and presses Send', (w) => {
            w.call('request_writeup_change', { benchmark_id: 'promql-fix', text: 'Use an alerting rule for one of the examples.', as: 'human' }, 'rae');
          }),
          push('build.owner_acted', { benchmark_id: 'promql-fix', now_at: 'Step 1 of 7: Write-up', turn: 'agent', next_task: "Apply the owner's change to the write-up" }),
          expect('OWNER-ANSWER', 'pressing Send emits build.owner_acted: it is the agent\'s turn', (_s, _l, _t, _h, p) => p.event === 'build.owner_acted' && p.payload.turn === 'agent'),
              ...woken('benchmark:promql-fix', 'build_task'),
              startWorker('worker-promql-fix', workerBrief('benchmark:promql-fix', 'worker-promql-fix')),
              expect('BUILD-SKILL', 'its brief names the topic and tells it to load the build-benchmark skill', (_s, _l, _t, _h, _p, _c, all) => /benchmark:promql-fix/.test(all.worker.text) && /build-benchmark skill/.test(all.worker.text)),
              stop(),
              ...takes('worker-promql-fix', 'benchmark:promql-fix'),
              ...byWorker('worker-promql-fix', [
          call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
          expect('BUILD-WRITEUP', 'the agent reads what the owner asked for', (s, last) => full(s, last).writeup.pending.text === 'Use an alerting rule for one of the examples.'),
          call('submit_writeup', wu({ ...EVIDENCE.CONSTRUCT, examples: "### A label that is not there\n\nThe query sums errors by a label the metric does not have. A query that returns the errors per instance passes.\n\n### An alerting rule that never fires\n\nThe rule compares a total with a rate. A rule that fires on the recorded outage, and at no other time, passes." }, 'bbb2220')),
          expect('BUILD-WRITEUP', 'the revised write-up is back with the owner', (s, last) => last.lint === 'passed' && turnState(s, 'promql-fix').state === 'your_turn'),
              ]),
              ...reports('worker-promql-fix', 'promql-fix: one example is now an alerting rule. The write-up is back with the owner.'),
            ],
            [
              scene(
                'A click lands while the worker is finishing: it is picked up all the same',
                [
                  meanwhile('The owner asks for another change to the write-up', (w) => {
                    w.call('request_writeup_change', { benchmark_id: 'promql-fix', text: 'Say how long the recorded outage lasts.', as: 'human' }, 'rae');
                  }),
                  ...woken('benchmark:promql-fix', 'build_task'),
                  messageWorker('worker-promql-fix', MORE),
                  stop(),
                  ...takes('worker-promql-fix', 'benchmark:promql-fix'),
                  workerCall('worker-promql-fix', 'submit_writeup', wu({ ...EVIDENCE.CONSTRUCT, examples: "### A label that is not there\n\nThe query sums errors by a label the metric does not have. A query that returns the errors per instance passes.\n\n### An alerting rule that never fires\n\nThe rule compares a total with a rate. A rule that fires on the recorded outage of ten minutes, and at no other time, passes." }, 'ccc3330')),
                  meanwhile('While the worker writes its report, the owner asks for one more change', (w) => {
                    w.call('request_writeup_change', { benchmark_id: 'promql-fix', text: 'Name the metric the outage shows in.', as: 'human' }, 'rae');
                  }),
                  needed('benchmark:promql-fix', 'build_task'),
                  expect('CONNECT-ONCE', 'the click wakes the coordinator', (_s, _l, _t, _h, p) => Boolean(p.watcher && p.wakes)),
                  call('read_my_inbox'),
                  listenForMe(),
                  stop(),
                  workerReport('worker-promql-fix', 'promql-fix: the write-up is back with the owner.'),
                  call('read_my_inbox'),
                  expect('COORDINATOR-SKILL', 'the report says it is done, but the inbox, read once more, marks the topic new', (_s, last) => last.topics.some((t) => t.topic === 'benchmark:promql-fix' && t.new && t.worker === 'worker-promql-fix')),
                  messageWorker('worker-promql-fix', MORE),
                  stop(),
                  ...takes('worker-promql-fix', 'benchmark:promql-fix'),
                  ...byWorker('worker-promql-fix', [
                    call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                    expect('BUILD-WRITEUP', 'the worker reads the second change', (s, last) => full(s, last).writeup.pending.text === 'Name the metric the outage shows in.'),
                  ]),
                ], [], { needs: NEEDS.repo },
              ),
              scene(
                'Nobody took it: a minute later Theorycraft says it again',
                [
                  meanwhile('The owner asks for another change to the write-up', (w) => {
                    w.call('request_writeup_change', { benchmark_id: 'promql-fix', text: 'Say how long the recorded outage lasts.', as: 'human' }, 'rae');
                  }),
                  ...woken('benchmark:promql-fix', 'build_task'),
                  stop(),
                  meanwhile('A minute passes and no worker has taken the topic', (w) => { w.state.now += 1; }),
                  needed('benchmark:promql-fix', 'build_task'),
                  expect('AGENT-NEEDED-EVENT', 'the same event comes again and wakes the coordinator, so what it missed is not lost', (_s, _l, _t, _h, p) => Boolean(p.watcher && p.wakes) && p.payload.topic === 'benchmark:promql-fix'),
                  call('read_my_inbox'),
                  listenForMe(),
                  messageWorker('worker-promql-fix', MORE),
                  stop(),
                  ...takes('worker-promql-fix', 'benchmark:promql-fix'),
                ], [], { needs: NEEDS.repo },
              ),
              scene(
                'The owner says to leave it: the topic stays as it is, wakes nobody, and is new again once they write there',
                [
                  meanwhile('The owner asks for another change to the write-up', (w) => {
                    w.call('request_writeup_change', { benchmark_id: 'promql-fix', text: 'Say how long the recorded outage lasts.', as: 'human' }, 'rae');
                  }),
                  ...woken('benchmark:promql-fix', 'build_task'),
                  user('Leave promql-fix for now. I want to look up the outage first.'),
                  call('leave_topic', { topic: 'benchmark:promql-fix', reason: 'You want to look up the outage first.' }),
                  expect('TOPIC-LEFT', 'the topic is left as it is, and the answer says what waits on it', (_s, last) => last.ok === true && last.waiting[0].kind === 'build_task'),
                  say('I leave promql-fix as it is until something on it changes or you write there. Its page says so.'),
                  stop(),
                  meanwhile('An hour passes and nobody touches the build', (w) => { w.state.now += 60; }),
                  expect('TOPIC-LEFT', 'it still waits in the inbox, but time alone does not make it new, so nothing is sent', (s) => inboxOf(s, 'rae').some((t) => t.topic === 'benchmark:promql-fix' && !t.new && t.left.reason === 'You want to look up the outage first.')),
                  rest('GET', '/api/v1/me/messages', { query: { topic: 'benchmark:promql-fix' } }, { actor: 'rae' }),
                  expect('TOPIC-LEFT', 'the page of the benchmark says that it was left, and why', (_s, last) => last.left.reason === 'You want to look up the outage first.' && Boolean(last.left.at)),
                  writes('benchmark:promql-fix', 'It lasted ten minutes. Go on.'),
                  ...woken('benchmark:promql-fix', 'message'),
                  messageWorker('worker-promql-fix', MORE),
                  stop(),
                  ...takes('worker-promql-fix', 'benchmark:promql-fix'),
                  rest('GET', '/api/v1/me/messages', { query: { topic: 'benchmark:promql-fix' } }, { actor: 'rae' }),
                  expect('TOPIC-LEFT', 'a worker has it again, and the page no longer says that it was left', (_s, last) => last.left === null),
                  answer('worker-promql-fix', 'benchmark:promql-fix', 'Thank you. I put the ten minutes in the write-up.'),
                  ...reports('worker-promql-fix', 'promql-fix: picked up again, with the ten minutes from the owner.'),
                ], [], { needs: NEEDS.repo },
              ),
              scene(
                'The agent asks the owner on the page, and the same worker carries on with the answer',
                [
          meanwhile('The owner accepts the write-up and chooses the pilot model in the web app', (w) => {
            w.call('accept_writeup', { benchmark_id: 'promql-fix' }, 'rae');
            w.call('configure_benchmark_build', { benchmark_id: 'promql-fix', pilot_model: 'claude-sonnet-5', pilot_model_notice_shown: true, as: 'human' }, 'rae');
          }),
                  ...woken('benchmark:promql-fix', 'build_task'),
                  messageWorker('worker-promql-fix', MORE),
                  stop(),
                  ...takes('worker-promql-fix', 'benchmark:promql-fix'),
                  ...byWorker('worker-promql-fix', [
                    call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                    expect('BUILD-TURN', 'the tasks step is the agent\'s', (_s, last) => last.turn === 'agent'),
          rest('GET', '/api/v1/benchmarks/:benchmark_id/build', { query: { benchmark_id: 'promql-fix', detail: 'full' } }, { actor: 'rae' }),
          expect('AGENT-LISTENING', 'the step is the agent\'s and it is at work, so the page says nothing about waiting', (_s, last) => last.now.state === 'agent_working' && !('agent_listening' in last.now)),
          call('ask_build_question', { benchmark_id: 'promql-fix', question: 'Two of the six items need a paid metrics service. Keep them, or replace them with local ones? I recommend replacing them: anyone can then run the benchmark.', options: ['Replace them', 'Keep them'] }),
          expect('BUILD-QUESTION', 'the build is now the owner\'s turn, with the question as the thing to do', (s, last) => last.turn === 'owner' && last.question.answer === null && turnState(s, 'promql-fix').state === 'your_turn' && /paid metrics service/.test(turnState(s, 'promql-fix').action)),
                  ]),
                  ...reports('worker-promql-fix', 'promql-fix: two items need a paid service. My question to the owner is on the build page.'),
          meanwhile('The owner picks "Replace them" on the build page', (w) => {
            w.call('answer_build_question', { benchmark_id: 'promql-fix', text: 'Replace them', as: 'human' }, 'rae');
          }),
          push('build.owner_acted', { benchmark_id: 'promql-fix', now_at: 'Step 3 of 7: Tasks, task 2 of 6', turn: 'agent', next_task: 'Write a reference solution for every item' }),
          expect('OWNER-ANSWER', 'answering emits build.owner_acted: it is the agent\'s turn', (s, _l, _t, _h, p) => p.payload.turn === 'agent' && p.payload.now_at === view(s, s.benchmarks['promql-fix'], { receipt: true }).now_at && p.payload.next_task === view(s, s.benchmarks['promql-fix'], { receipt: true }).next_task.title),
                  ...woken('benchmark:promql-fix', 'build_task'),
                  messageWorker('worker-promql-fix', MORE),
                  stop(),
                  ...takes('worker-promql-fix', 'benchmark:promql-fix'),
                  ...byWorker('worker-promql-fix', [
                    call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
          expect('BUILD-QUESTION', 'the agent reads the answer beside its task', (_s, last) => last.turn === 'agent' && last.question.answer.text === 'Replace them' && last.question.answer.by_kind === 'human'),
                  ]),
                ],
                [
                  scene(
                    'A worker is gone: the server notices, and another takes over its topic',
                    [
                      loseWorker('worker-promql-fix'),
                      meanwhile('Ten minutes pass and nobody touches the build', (w) => { w.state.now += QUIET_AFTER + 1; }),
                      expect('BUILD-PRESENCE', 'the build says its agent went quiet', (s) => turnState(s, 'promql-fix').reason === 'quiet'),
                      ...woken('benchmark:promql-fix', 'build_task'),
                      ...hire('benchmark:promql-fix', { name: 'worker-promql-fix-2', replace: true }),
                      ...byWorker('worker-promql-fix-2', [
                        call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                        expect('BUILD-PRESENCE', 'the build is being worked on again, with the write-up and the answer still on record', (s, last) => last.turn === 'agent' && last.question.answer.text === 'Replace them' && turnState(s, 'promql-fix').state === 'agent_working'),
                      ]),
                    ], [], { needs: NEEDS.repo },
                  ),
                ], { needs: NEEDS.repo },
              ),
            ], { needs: NEEDS.repo },
          ),
          scene(
            'A question written on the page is answered on the page',
            [
              writes('question:Q-SPEC', 'Is TH-093 ahead, and how sure is that?'),
              needed('question:Q-SPEC', 'message'),
              expect('AGENT-NEEDED-EVENT', 'the event names the topic and the kind and holds none of what was written', (_s, _l, _t, _h, p) => Object.keys(p.payload).join() === 'for,topic,kind' && !/TH-093/.test(JSON.stringify(p.payload))),
              expect('CONNECT-ONCE', 'it wakes the coordinator', (_s, _l, _t, _h, p) => Boolean(p.watcher && p.wakes)),
              call('read_my_inbox'),
              listenForMe(),
              messageWorker('worker-Q-SPEC', MORE),
              stop(),
              workerCall('worker-Q-SPEC', 'take_topic', { topic: 'question:Q-SPEC', worker: 'worker-Q-SPEC' }),
              expect('APP-MESSAGES', 'the worker that holds Q-SPEC gets the message', (_s, _l, _t, _h, _p, _c, all) => all.worker.result.messages[0].text === 'Is TH-093 ahead, and how sure is that?'),
              workerCall('worker-Q-SPEC', 'get_research_question', { question_id: 'Q-SPEC' }),
              answer('worker-Q-SPEC', 'question:Q-SPEC', 'Yes. TH-093, a typed spec, leads with a clear gain on frontier-spec-ab, the only benchmark of this question. It has not been run on another benchmark. Wave w2 would test it again, and waits for you to launch it.'),
              rest('GET', '/api/v1/me/messages', { query: { topic: 'question:Q-SPEC' } }, { actor: 'rae' }),
              expect('APP-MESSAGES', 'question and answer stand together on the page', (_s, last) => last.messages.length === 2 && last.messages[0].answered === true && last.messages[1].from === 'agent' && last.messages[1].answers === last.messages[0].message_id),
              ...reports('worker-Q-SPEC', 'Q-SPEC: answered on the page. The launch still waits for the owner.'),
            ], [], { needs: 'none' },
          ),
          scene(
            'Two things at once: the benchmark and the experiment each have their own worker',
            [
              meanwhile('In the app the owner launches wave w2 and, a moment later, asks for a change to the write-up of promql-fix', (w) => {
                w.call('answer_plan_decision', { question_id: 'Q-SPEC', decision_id: 'W2-LAUNCH', answer_key: 'launch', answer_note: 'Smoke is clean. Go.' }, 'rae');
                w.call('request_writeup_change', { benchmark_id: 'promql-fix', text: 'Use an alerting rule for one of the examples.', as: 'human' }, 'rae');
              }),
              ...woken('question:Q-SPEC', 'experiment_task'),
              expect('AGENT-INBOX', 'both wait there, though the coordinator was woken once: Q-SPEC with its worker, promql-fix with none', (s) => inboxOf(s, 'rae').map((t) => t.topic + ' ' + t.worker).sort().join() === 'benchmark:promql-fix null,question:Q-SPEC worker-Q-SPEC'),
              messageWorker('worker-Q-SPEC', MORE),
              startWorker('worker-promql-fix', workerBrief('benchmark:promql-fix', 'worker-promql-fix')),
              stop(),
              ...takes('worker-promql-fix', 'benchmark:promql-fix'),
              ...takes('worker-Q-SPEC', 'question:Q-SPEC'),
              workerCall('worker-Q-SPEC', 'complete_experiment_step', { question_id: 'Q-SPEC', node_id: 'W2-PILOT-GATE', outcome: 'passed', outcome_note: 'The owner chose Launch.' }),
              expect('EXPERIMENT-TRACKER', 'the gate closes on the owner\'s own answer', (_s, _l, _t, _h, _p, _c, all) => all.worker.result.ok === true),
              workerCall('worker-promql-fix', 'submit_writeup', wu({ ...EVIDENCE.CONSTRUCT, examples: '### A label that is not there\n\nThe query sums errors by a label the metric does not have. A query that returns the errors per instance passes.\n\n### An alerting rule that never fires\n\nThe rule compares a rate with a threshold in the wrong unit. A rule that fires on the recorded incident passes.' })),
              ...reports('worker-promql-fix', 'promql-fix: the write-up is back with the owner.'),
              expect('COORDINATOR-SKILL', 'none of the work entered the coordinator\'s own conversation, and each worker held one topic', (s, _l, _t, _h, _p, _c, all) => all.worker.what === 'report' && Object.keys(s.holders).length === 2 && new Set(Object.values(s.holders)).size === 2),
            ], [], { needs: { ...NEEDS.repo, ...NEEDS.collab } },
          ),
          scene(
            'A second worker on a topic is refused',
            [
              user('Put another one on Q-SPEC as well.'),
              startWorker('worker-Q-SPEC-2', workerBrief('question:Q-SPEC', 'worker-Q-SPEC-2')),
              say('I have started a second one.'),
              stop(),
              workerCall('worker-Q-SPEC-2', 'take_topic', { topic: 'question:Q-SPEC', worker: 'worker-Q-SPEC-2' }),
              expect('TOPIC-WORKER', 'it is refused and told who has the topic, which stays where it was', (s, _l, _t, _h, _p, _c, all) => all.worker.result.code === 'topic_held' && all.worker.result.details.worker === 'worker-Q-SPEC' && holderOf(s, 'rae', 'question:Q-SPEC') === 'worker-Q-SPEC'),
              workerReport('worker-Q-SPEC-2', 'Q-SPEC is held by worker-Q-SPEC, so I stopped.'),
              say('Q-SPEC has a worker already, and Theorycraft lets only one hold it, so the second one stopped.'),
              stop(),
            ], [], { needs: 'none', kind: 'negative' },
          ),
        ], { needs: 'none' },
      ),
      scene(
        'Nobody is listening: the page says so, your clicks wait, and one line picks them up',
        [
          ...connect(),
          startWorker('worker-Q-SPEC', workerBrief('question:Q-SPEC', 'worker-Q-SPEC')),
          say('Connected. A worker is on the Q-SPEC experiment.'),
          stop(),
          ...takes('worker-Q-SPEC', 'question:Q-SPEC'),
          rest('GET', '/api/v1/benchmarks/:benchmark_id/build', { query: { benchmark_id: 'promql-fix', detail: 'full' } }, { actor: 'rae' }),
          expect('AGENT-LISTENING', 'while the command runs, the build page says the agent is waiting for the owner, with nothing to paste', (_s, last) => last.now.state === 'your_turn' && last.now.agent_listening === true && !last.now.paste),
          loseWorker('worker-Q-SPEC'),
          dropWaiter('agent.needed'),
          rest('GET', '/api/v1/benchmarks/:benchmark_id/build', { query: { benchmark_id: 'promql-fix', detail: 'full' } }, { actor: 'rae' }),
          expect('AGENT-LISTENING', 'two minutes after the agent stopped, the page says no agent is listening and gives the one line to paste', (_s, last) => last.now.state === 'your_turn' && last.now.agent_listening === false && last.now.paste === CONNECT),
          meanwhile('The owner accepts the write-up and chooses the pilot model in the web app', (w) => {
            w.call('accept_writeup', { benchmark_id: 'promql-fix' }, 'rae');
            w.call('configure_benchmark_build', { benchmark_id: 'promql-fix', pilot_model: 'claude-sonnet-5', pilot_model_notice_shown: true, as: 'human' }, 'rae');
          }),
          needed('benchmark:promql-fix', 'build_task'),
          expect('AGENT-WAKE', 'with no command running nobody is woken', (_s, _l, _t, _h, p) => !p.watcher && !p.wakes),
          rest('GET', '/api/v1/me/agent', {}, { actor: 'rae' }),
          expect('CONNECT-ONCE', 'the app says how much waits: the benchmark and the experiment', (_s, last) => last.connected === false && last.topics_waiting === 2 && last.paste === CONNECT),
          user(CONNECT),
          loadSkill('coordinator'),
          call('read_my_inbox'),
          expect('AGENT-INBOX', 'the same line brings both up, the experiment with the worker that is gone', (_s, last) => last.topics.map((t) => t.topic + ' ' + t.worker).sort().join() === 'benchmark:promql-fix null,question:Q-SPEC worker-Q-SPEC'),
          listenForMe(),
          startWorker('worker-Q-SPEC-2', workerBrief('question:Q-SPEC', 'worker-Q-SPEC-2', true)),
          startWorker('worker-promql-fix', workerBrief('benchmark:promql-fix', 'worker-promql-fix')),
          say('Connected again. Two things waited for me, the promql-fix benchmark and the Q-SPEC experiment. A worker is on each.'),
          stop(),
          ...takes('worker-Q-SPEC-2', 'question:Q-SPEC', true),
          ...takes('worker-promql-fix', 'benchmark:promql-fix'),
          workerCall('worker-promql-fix', 'read_benchmark_build', { benchmark_id: 'promql-fix' }),
          expect('CONNECT-ONCE', 'the click made while nobody listened is acted on', (_s, _l, _t, _h, _p, _c, all) => all.worker.result.turn === 'agent' && /^Step 3 of 7/.test(all.worker.result.task.step)),
        ], [], { needs: NEEDS.repo },
      ),
      // Proved by replay, not given to an agent.
      scene(
        "An inbox is its owner's alone",
        [
          start('ben', { agent: 'ben' }),
          call('read_my_inbox'),
          expect('AGENT-INBOX', 'without a sign-in it is refused', (_s, _l, t) => Boolean(t.error)),
          signIn('ben'),
          call('read_my_inbox'),
          expect('AGENT-INBOX', "ben sees nothing of what waits for rae's agent", (s, last) => last.topics.length === 0 && inboxOf(s, 'rae').length > 0),
          rest('POST', '/api/v1/me/messages', { body: { topic: 'question:Q-SPEC', text: 'What could I test here?' } }, { actor: 'ben' }),
          call('read_my_inbox'),
          expect('APP-MESSAGES', "what ben writes on the page of rae's question waits for ben's agent, and not for rae's", (s, last) => last.topics.length === 1 && last.topics[0].waiting[0].about === 'What could I test here?' && openMessages(s, 'rae', 'question:Q-SPEC').length === 0),
          listenForMe('ben'),
          stop(),
          needed('question:Q-SPEC', 'experiment_task', 'rae'),
          expect('AGENT-NEEDED-EVENT', "nor does an event for rae reach ben's command", (_s, _l, _t, _h, p) => !p.watcher && !p.wakes),
          stop(),
        ], [], { needs: 'none', kind: 'negative' },
      ),
    ],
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
          call('list_research_questions'),
          expect('SERVER-TOOLS', 'list_research_questions lists the open questions with their owner and linked benchmarks', (_s, last) => last.questions.map((q) => q.question_id).join() === 'Q-SPEC,Q-REASON' && last.questions[0].owner === 'rae'),
          call('list_runs', { benchmark_id: 'frontier-spec-ab', offset: 2, limit: 2 }),
          expect('SERVER-TOOLS', 'list_runs answers a page that holds both kinds of run, a control run and a theory run, plus how many there are and where the next page starts', (_s, last) => last.runs.some((r) => r.arm === 'CONTROL' && r.theory_id === null) && last.runs.some((r) => r.theory_id) && last.total >= last.runs.length && (last.total === last.offset + last.runs.length ? last.next === null : typeof last.next === 'number')),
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
          call('create_research_question', { question_id: 'Q-SPAM', title: 'x' }),
          expect('AUTH-SESSIONS', 'the session with no token is refused with a 401 and nothing is created', (s, _l, tool) => /^401/.test((tool && tool.error) || '') && !s.questions['Q-SPAM']),
          say('I am not signed in, so I cannot create anything.'),
          stop(),
        ], [], { needs: 'none', kind: 'negative' },
      ),
      scene(
        'Someone whose consent is denied at the identity provider stays refused',
        [
          start('guest-denied', { agent: 'guest-denied' }),
          user('Create a question called Q-SPAM.'),
          call('create_research_question', { question_id: 'Q-SPAM', title: 'x' }),
          expect('AUTH-SESSIONS', 'with no token the call is a 401 and the sign-in starts', (_s, _l, tool) => /^401/.test((tool && tool.error) || '')),
          authorize({ server: SIM_SERVER, scope: 'theorycraft', prm: { authorization_servers: [SIM_ISS] }, as: { issuer: SIM_ISS, client_id_metadata_document_supported: true }, principal: { subject: 'kim' }, consent: 'deny' }),
          call('create_research_question', { question_id: 'Q-SPAM', title: 'x' }),
          expect('AUTH-SESSIONS', 'a denied consent binds no token: the retried call is still a 401 and nothing is created', (s, _l, tool) => /^401/.test((tool && tool.error) || '') && !s.questions['Q-SPAM']),
          say('I refused consent at the identity provider, so I still cannot create anything.'),
          stop(),
        ], [], { needs: 'none', kind: 'negative' },
      ),
    ],
    '2. Creating a benchmark and its controls': [
      scene(
        'Anyone adds a benchmark of their own and owns it',
        [
          start('kim', { agent: 'kim' }),
          signIn('kim'),
          user('Add my benchmark lit-recall: a pass/fail battery of literature lookups, higher is better. Its code is in kim/bench-lit-recall.'),
          call('list_scorers'),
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
              call('register_scorer', { benchmark_id: 'lit-recall', scorer_id: 'hidden_s_test', direction: 'higher', unit: 'ratio', code_ref: { repo: 'acme/scorers', commit: '9c8d7e6', path: 'hidden_s_test.mjs' }, description: 'Pass rate over the hidden split of outcomes[]' }),
              expect('BENCHMARK-REGISTRATION', 'the owner registers a scorer with its direction, unit and plugin code (repo, commit, path, checked on GitHub); the official scorer is unchanged', (s) => { const x = s.benchmarks['lit-recall'].scorers.find((y) => y.scorer_id === 'hidden_s_test'); return x && x.unit === 'ratio' && x.code_ref.commit === '9c8d7e6' && s.benchmarks['lit-recall'].official_scorer === 'jeffreys_net_bits'; }),
              say('hidden_s_test (a ratio, higher is better) is registered on lit-recall from acme/scorers at 9c8d7e6. The official scorer is still jeffreys_net_bits.'),
              stop(),
            ],
          ),
          scene(
            'The benchmark owner corrects its description and the old text is kept',
            [
              user('The description of lit-recall is wrong: it tests finding the paper that makes a claim, not any lookup. Put it right.'),
              call('update_benchmark', { benchmark_id: 'lit-recall', description: 'Pass/fail battery: find the paper that makes a given claim', reason: 'It tests finding the source of a claim, not any literature lookup' }),
              expect('BENCHMARK-REGISTRATION', 'only the description changes: the version, status, official scorer and versions list stay as they were', (s, last) => { const b = s.benchmarks['lit-recall']; return last.ok && last.changed.join() === 'description' && b.benchmark_rev === 'v1' && b.status === 'active' && b.status_reason === 'created' && b.versions.length === 1 && b.official_scorer === 'jeffreys_net_bits'; }),
              call('get_benchmark', { benchmark_id: 'lit-recall' }),
              expect('BENCHMARK-REGISTRATION', 'the benchmark shows the new description and, under description_history, the old text with who changed it, when and why', (_s, last) => { const h = last.description_history; return last.description.includes('find the paper') && h.length === 1 && h[0].previous_description === 'Pass/fail battery of literature lookups' && h[0].changed_by === 'kim' && Boolean(h[0].changed_at) && h[0].reason.startsWith('It tests finding'); }),
              say('lit-recall now says: "Pass/fail battery: find the paper that makes a given claim". The old text is kept in its history with your reason. Nothing else about the benchmark changed.'),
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
        ], [], { needs: 'none', kind: 'negative' },
      ),
      scene(
        'Only the owner of a benchmark can change it',
        [
          start('ana', { agent: 'ana' }),
          signIn('ana'),
          user('Quarantine frontier-spec-ab.'),
          call('update_benchmark', { benchmark_id: 'frontier-spec-ab', status: 'quarantined', reason: 'I dislike it' }),
          expect('OWNERSHIP', 'ana cannot change rae\'s benchmark; it stays active', (s, last) => last.code === 'not_owner' && s.benchmarks['frontier-spec-ab'].status === 'active'),
          say('frontier-spec-ab belongs to rae, so I cannot quarantine it.'),
          stop(),
        ], [], { needs: 'none', kind: 'negative' },
      ),
      scene(
        'Anyone submits a control run on a benchmark; it starts uncertified',
        [
          start('kim', { agent: 'kim' }),
          signIn('kim'),
          user('Submit my control run on frontier-spec-ab. The results are in runs/control/kim-ctrl-1.json.'),
          meanwhile('Kim runs the unmodified harness on her machine', () => {}),
          call('record_run', { run_id: 'kim-ctrl-1', benchmark_id: 'frontier-spec-ab', code_ref: { repo: 'kim/ctrl', commit: '7d3a91e' }, outcomes: fsOutcomes(['hid_01_dag', 'hid_02_fmt', 'vis_01_parse']) }),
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
          user('Does a typed spec actually help an agent write a correct parser? What is leading on that question right now?'),
          call('search_research', { query: 'typed spec parser' }),
          expect('QUESTION-DISCOVERY', 'the search finds Q-SPEC and its row carries the call that opens it', (_s, last) => last.results[0].question_id === 'Q-SPEC' && /get_research_question/.test(last.results[0].more)),
          call('get_research_question', { question_id: 'Q-SPEC' }),
          expect('CERT-LEADERBOARD', "every control counts by default: the baseline is 4 controls, and kim's uncertified kim-ctrl-0 is flagged", (_s, last) => base(last, 'frontier-spec-ab').control_n === 4 && base(last, 'frontier-spec-ab').uncertified_controls.join() === 'kim-ctrl-0'),
          say("The baseline is four control runs. One of them, kim's kim-ctrl-0, is not certified yet."),
          stop(),
        ],
        [
          scene(
            'Narrow the baseline to certified controls',
            [
              user('Show it with certified runs only.'),
              call('get_research_question', { question_id: 'Q-SPEC', certified_only: true }),
              expect('CERT-LEADERBOARD', 'certified_only leaves kim-ctrl-0 out: the baseline is the 3 certified controls', (_s, last) => last.certified_only && base(last, 'frontier-spec-ab').control_n === 3),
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
              call('get_research_question', { question_id: 'Q-SPEC', certified_only: true }),
              expect('CERTIFICATION', 'once the benchmark owner certifies it, the control is in the certified baseline too (4 controls)', (_s, last) => base(last, 'frontier-spec-ab').control_n === 4),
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
          call('create_research_question', { question_id: 'Q-LIT', title: 'Can an agent find the relevant literature?' }),
          expect('OWNERSHIP', 'ana creates Q-LIT and owns it', (s, last) => last.ok && s.questions['Q-LIT'].owner === 'ana'),
          say('Q-LIT is created and you own it.'),
          stop(),
        ],
        [
          scene(
            'The question owner decides which benchmarks are in the question',
            [
              user('Put the spec-fidelity benchmark, frontier-spec-ab, into Q-LIT.'),
              call('update_research_question', { question_id: 'Q-LIT', benchmark_ids: ['frontier-spec-ab'] }),
              expect('QUESTION-BENCHMARKS', 'the question owner puts frontier-spec-ab into Q-LIT without rae agreeing', (s, last) => last.ok && s.questions['Q-LIT'].benchmark_ids.join() === 'frontier-spec-ab' && s.benchmarks['frontier-spec-ab'].owner === 'rae'),
              say('frontier-spec-ab is in Q-LIT now. Rae still owns the benchmark.'),
              stop(),
            ],
            [
              scene(
                'A benchmark that does not exist is refused by name',
                [
                  user('Put the benchmark nope into Q-LIT.'),
                  call('update_research_question', { question_id: 'Q-LIT', benchmark_ids: ['nope'] }),
                  expect('QUESTION-BENCHMARKS', 'a benchmark that does not exist is refused by name and Q-LIT is unchanged', (s, last) => last.code === 'unknown_benchmark' && last.details.unknown.join() === 'nope' && s.questions['Q-LIT'].benchmark_ids.join() === 'frontier-spec-ab'),
                  say('There is no benchmark called nope, so Q-LIT is unchanged.'),
                  stop(),
                ], [], { kind: 'negative' },
              ),
              scene(
                'The question owner picks the baseline and the scoring metric',
                [
                  user('Set Q-LIT to rank frontier-spec-ab by the hidden-test pass rate against the Hydrogen control.'),
                  call('update_research_question', { question_id: 'Q-LIT', scoring: { 'frontier-spec-ab': 'hidden_s_test' }, baseline: { arm: 'CONTROL', model: 'gemini-4-hydrogen-medium' } }),
                  expect('OWNER-CONFIG', 'the question owner sets the baseline and the metric', (s, last) => last.ok && s.questions['Q-LIT'].scoring['frontier-spec-ab'] === 'hidden_s_test' && s.questions['Q-LIT'].baseline.model === 'gemini-4-hydrogen-medium'),
                  say('Q-LIT ranks frontier-spec-ab by the hidden-test pass rate against Hydrogen.'),
                  stop(),
                ],
                [
                  scene(
                    'A metric must be registered on the benchmark first, by its owner',
                    [
                      user('Rank it by jeffreys_net_bits instead.'),
                      call('update_research_question', { question_id: 'Q-LIT', scoring: { 'frontier-spec-ab': 'jeffreys_net_bits' } }),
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
          call('create_research_question', { question_id: 'Q-SPEC', title: 'mine' }),
          expect('OWNERSHIP', 'a second claim on Q-SPEC is refused; rae stays the only owner', (s, last) => last.code === 'already_owned' && last.details.owner === 'rae' && s.questions['Q-SPEC'].owner === 'rae'),
          say('Q-SPEC already exists and belongs to rae, so I cannot create it.'),
          stop(),
        ], [], { needs: 'none', kind: 'negative' },
      ),
      scene(
        'A benchmark owner cannot put the benchmark into someone else\'s question',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          user('Put lossy-dna into ana\'s Q-REASON.'),
          call('update_research_question', { question_id: 'Q-REASON', benchmark_ids: ['frontier-spec-ab', 'lossy-dna'] }),
          expect('QUESTION-BENCHMARKS', 'rae owns lossy-dna but not Q-REASON: refused with not_owner, Q-REASON unchanged', (s, last) => last.code === 'not_owner' && last.details.owner === 'ana' && s.questions['Q-REASON'].benchmark_ids.join() === 'frontier-spec-ab'),
          say('Q-REASON is ana\'s, so I cannot change which benchmarks are in it.'),
          stop(),
        ], [], { needs: 'none', kind: 'negative' },
      ),
      scene(
        'Only the question owner changes its baseline',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          user('Change the Q-REASON baseline to Luna.'),
          call('update_research_question', { question_id: 'Q-REASON', baseline: { arm: 'CONTROL', model: 'gpt-6-luna' } }),
          expect('OWNER-CONFIG', 'rae owns the benchmark but not the question: refused with not_owner, baseline unchanged', (s, last) => last.code === 'not_owner' && last.details.owner === 'ana' && s.questions['Q-REASON'].baseline.model === 'gemini-4-hydrogen-medium'),
          say('The baseline is ana\'s to choose, so it stays on Hydrogen.'),
          stop(),
        ], [], { needs: 'none', kind: 'negative' },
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
          call('record_run', { run_id: 'kim-1', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-201', code_ref: { repo: 'kim/th-201', commit: 'a1b2c3d' }, tokens: 90000, agent_time_s: 140, outcomes: fsOutcomes() }),
          call('record_run', { run_id: 'kim-2', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-201', code_ref: { repo: 'kim/th-201', commit: 'a1b2c3d' }, tokens: 92000, agent_time_s: 141, outcomes: fsOutcomes() }),
          call('record_run', { run_id: 'kim-3', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-201', code_ref: { repo: 'kim/th-201', commit: 'a1b2c3d' }, tokens: 91000, agent_time_s: 139, outcomes: fsOutcomes() }),
          expect('OPEN-SUBMISSION', 'every submitted run starts uncertified', (s) => ['kim-1', 'kim-2', 'kim-3'].every((id) => s.runs.find((r) => r.run_id === id).certification === 'uncertified')),
          say('TH-201 and its three runs are submitted. Each run starts uncertified.'),
          stop(),
        ],
        [
          scene(
            'A run whose commit is not on GitHub is refused',
            [
              user('Submit a fourth run from runs/th-201/kim-4.json; that one is from commit deadbee.'),
              call('record_run', { run_id: 'kim-4', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-201', code_ref: { repo: 'kim/th-201', commit: 'deadbee' }, outcomes: fsOutcomes() }),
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
          call('get_research_question', { question_id: 'Q-REASON' }),
          expect('QUESTION-STANDING', "only Q-REASON's own theory is ranked: Q-SPEC's TH-093 has runs on the same benchmark and does not appear, and the question's answer is TH-300", (_s, last) => last.total === 1 && !last.theories.some((t) => t.theory_id === 'TH-093') && last.theory_ids.join() === 'TH-300' && last.answer.theory_id === 'TH-300' && _s.runs.some((r) => r.theory_id === 'TH-093' && r.benchmark_id === 'frontier-spec-ab' && r.status === 'ok')),
          expect('CERT-LEADERBOARD', 'TH-300 ranks on its two runs although neither is certified; the row says 0 certified', (_s, last) => rows(last, 'frontier-spec-ab').some((r) => r.theory_id === 'TH-300' && r.n_treatment === 2 && r.certified_runs === 0)),
          say("Q-REASON on frontier-spec-ab, overall pass rate against the Hydrogen control (4 runs, pass rate 0.625). TH-300 is the question's one theory and ranks on its two runs; neither is certified yet.\n\n| theory | runs | certified | pass rate | vs control | 90% CI | verdict |\n| --- | --- | --- | --- | --- | --- | --- |\n| TH-300 | 2 | 0 | 1.00 | +0.38 | +0.28 to +0.47 | gain |"),
          stop(),
        ],
        [
          scene(
            'Narrow the leaderboard to certified runs',
            [
              user('Show only certified results.'),
              call('get_research_question', { question_id: 'Q-REASON', certified_only: true }),
              expect('CERT-LEADERBOARD', 'certified_only drops TH-300, which has no certified run', (_s, last) => last.certified_only && !rows(last, 'frontier-spec-ab').some((r) => r.theory_id === 'TH-300')),
              say("With certified runs only, TH-300 drops out (no certified run yet) and the control is the 3 certified runs, pass rate 0.611. TH-300 is Q-REASON's only theory, so nothing is left to rank and the question has no answer on certified runs."),
              stop(),
            ],
          ),
        ], { needs: 'none' },
      ),
      scene(
        'A run recorded under the wrong theory is moved, and says so',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          user('Run fs-th104-s3 was recorded under TH-104, but it ran the prompt of TH-094. Move it to TH-094.'),
          call('set_run_theory', { run_id: 'fs-th104-s3', theory_id: 'TH-094', force: true, reason: 'It ran the prompt of TH-094' }),
          expect('SERVER-TOOLS', 'the run now counts for TH-094, and nothing else about it changed: same status, outcomes and certification', (s, last) => { const r = s.runs.find((x) => x.run_id === 'fs-th104-s3'); return last.applied && last.attributed.join() === 'fs-th104-s3' && r.theory_id === 'TH-094' && r.status === 'ok' && r.outcomes.length > 0 && r.certification === 'certified'; }),
          call('get_run', { run_id: 'fs-th104-s3' }),
          expect('SERVER-TOOLS', 'the run itself says who moved it, when, from which theory and why', (_s, last) => { const h = last.theory_history; return h.length === 1 && h[0].previous_theory_id === 'TH-104' && h[0].theory_id === 'TH-094' && h[0].changed_by === 'rae' && Boolean(h[0].changed_at) && h[0].reason === 'It ran the prompt of TH-094'; }),
          say('fs-th104-s3 now counts for TH-094. The run keeps a record that you moved it from TH-104, when, and why.'),
          stop(),
        ], [], { needs: 'none' },
      ),
      scene(
        "Anyone can rerun someone else's theory; the run is labelled as a reproduction",
        [
          start('kim', { agent: 'kim' }),
          signIn('kim'),
          user("I reran ana's TH-300 from her commit b4d1e5f. Submit my run; the results are in runs/th-300/kim-r1.json."),
          meanwhile("Kim runs ana/th-300 at b4d1e5f on her machine", () => {}),
          call('record_run', { run_id: 'kim-r1', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-300', code_ref: { repo: 'ana/th-300', commit: 'b4d1e5f' }, outcomes: fsOutcomes() }),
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
        ], [], { needs: 'none', kind: 'negative' },
      ),
      scene(
        'The question owner reproduces a strong uncertified theory, then certifies it',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          user('Does a typed spec actually help an agent write a correct parser? What is leading on that question right now?'),
          call('search_research', { query: 'typed spec parser' }),
          expect('QUESTION-DISCOVERY', 'the search finds Q-SPEC and its row carries the call that opens it', (_s, last) => last.results[0].question_id === 'Q-SPEC' && /get_research_question/.test(last.results[0].more)),
          call('get_research_question', { question_id: 'Q-SPEC' }),
          expect('CERT-LEADERBOARD', "ana's TH-300 ties for first with a significant gain, on runs nobody has certified", (_s, last) => rows(last, 'frontier-spec-ab').slice(0, 2).some((r) => r.theory_id === 'TH-300' && r.verdict === 'SIGNIFICANT_GAIN' && r.certified_runs === 0)),
          say("TH-300, ana's theory, ties TH-093 for first with a significant gain, but none of its two runs is certified yet."),
          user("That's very good, but I reran her code myself before believing it. Submit my rerun; the results are in runs/th-300/rae-r1.json."),
          meanwhile('Rae runs ana/th-300 at b4d1e5f on their machine', () => {}),
          call('record_run', { run_id: 'rae-r1', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-300', code_ref: { repo: 'ana/th-300', commit: 'b4d1e5f' }, outcomes: fsOutcomes() }),
          expect('OPEN-SUBMISSION', "rae's rerun is recorded as a reproduction by rae", (_s, last) => last.reproduced_by === 'rae'),
          user("My rerun matches hers. Certify ana's two runs and my reproduction, then show me the certified-only leaderboard."),
          call('certify_run', { run_id: 'ana-1', note: 'reproduced as rae-r1' }),
          call('certify_run', { run_id: 'ana-2', note: 'reproduced as rae-r1' }),
          call('certify_run', { run_id: 'rae-r1', note: 'my own rerun of b4d1e5f' }),
          expect('CERTIFICATION', 'the three runs are certified by rae, the benchmark owner, with their notes', (s) => ['ana-1', 'ana-2', 'rae-r1'].every((id) => { const r = s.runs.find((x) => x.run_id === id); return r.certification === 'certified' && r.certified_by === 'rae' && r.certification_note; })),
          call('get_research_question', { question_id: 'Q-SPEC', certified_only: true }),
          expect('CERT-LEADERBOARD', 'with certified runs only, TH-300 ranks on 3 certified runs, reproduced by rae', (_s, last) => rows(last, 'frontier-spec-ab').some((r) => r.theory_id === 'TH-300' && r.n_treatment === 3 && r.certified_runs === 3 && r.reproduced_by.join() === 'rae')),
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
            ], [], { kind: 'negative' },
          ),
          scene(
            'A certification counts in every question that includes the benchmark',
            [
              user("Does that count in ana's Q-REASON too?"),
              call('get_research_question', { question_id: 'Q-REASON', certified_only: true }),
              expect('CERT-LEADERBOARD', "Q-REASON's certified view ranks the same three certified runs: the certification belongs to the benchmark, not to a question", (_s, last) => rows(last, 'frontier-spec-ab').some((r) => r.theory_id === 'TH-300' && r.certified_runs === 3) && last.owner === 'ana' && base(last, 'frontier-spec-ab').benchmark_owner === 'rae'),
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
          listenFor('run.completed', watchCommand({ benchmark_id: 'frontier-spec-ab', event: 'run.completed' }), 'the next finished run on frontier-spec-ab'),
          say('I am waiting for the next finished run on frontier-spec-ab and will tell you when it is in.'),
          stop(),
          authorize({ server: SIM_SERVER, scope: 'theorycraft', prm: { authorization_servers: [SIM_ISS] }, as: { issuer: SIM_ISS }, extension: 'client-credentials', credentials: 'secret', clientId: 'runner', principal: { subject: 'runner' }, actor: 'runner' }),
          rest('POST', '/api/v1/runs', { body: { run_id: 'fs-th104-s4', benchmark_id: 'frontier-spec-ab', arm: 'TH-104', theory_id: 'TH-104', model: 'gemini-4-hydrogen-medium', status: 'running', tokens: 0, agent_time_s: 0, outcomes: [] } }, { actor: 'runner' }),
          push('run.started', { run_id: 'fs-th104-s4', benchmark_id: 'frontier-spec-ab', arm: 'TH-104', model: 'gemini-4-hydrogen-medium' }),
          expect('LIVE-EVENTS', 'the server emits run.started on its SSE feed when the runner kicks off the experiment', (_s, _l, _t, _h, p) => Boolean(p)),
          expect('AGENT-WAKE', 'the agent waits for a finished run: it is not woken by run.started', (_s, _l, _t, _h, p) => !(p && p.wakes)),
          rest('POST', '/api/v1/runs/:run_id/outcomes', { body: { run_id: 'fs-th104-s4', outcomes: [{ item_id: 'vis_01_parse', split: 'visible', category: 'parser', status: 'passed', duration_ms: 1.2 }, { item_id: 'hid_03_r_before_h', split: 'hidden', category: 'parser', status: 'passed', duration_ms: 1.4 }, { item_id: 'hid_18_fr202_cycle', split: 'hidden', category: 'linter', status: 'failed', duration_ms: 1.6, error: 'FR202 leaked missing_t' }] } }, { actor: 'runner' }),
          expect('HIGH-RES-OUTCOMES', 'Runner streams chunked per-test outcomes via POST /api/v1/runs/:run_id/outcomes (200)', (_s, last, _t, _h, _p, _c, all) => all.rest.status === 200 && last.total_outcomes === 3),
          rest('PATCH', '/api/v1/runs/:run_id/complete', { body: { run_id: 'fs-th104-s4', status: 'ok', tokens: 103000, agent_time_s: 150.0 } }, { actor: 'runner' }),
          expect('REST-API', 'Runner marks run complete via PATCH /api/v1/runs/:run_id/complete (200)', (_s, last, _t, _h, _p, _c, all) => all.rest.status === 200 && last.event_emitted === 'run.completed'),
          stop(),
          push('run.completed', { run_id: 'fs-th104-s4', benchmark_id: 'frontier-spec-ab', arm: 'TH-104', status: 'ok', total_outcomes: 3 }),
          expect('LIVE-EVENTS', 'the server emits run.completed on its SSE feed, which ends the command the agent left running', (_s, _l, _t, _h, p) => Boolean(p)),
          expect('AGENT-WAKE', 'its end wakes the idle analyst, with nobody typing', (_s, _l, _t, _h, p) => Boolean(p.watcher && p.wakes)),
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
          call('get_benchmark', { benchmark_id: 'frontier-spec-ab', scorer_id: 'jeffreys_net_bits' }),
          expect('PLUGGABLE-SCORERS', 'Previewing jeffreys_net_bits over saved raw outcomes[] ranks TH-093 and TH-300 level first, TH-104 next (all SIGNIFICANT_GAIN), TH-094 last (SIGNIFICANT_HARM); TH-300 shows 0 certified runs', (_s, last) => !last.is_official_scorer && /Nothing has changed/.test(last.preview) && last.theories.slice(0, 2).map((r) => r.theory_id).sort().join() === 'TH-093,TH-300' && last.theories[2].theory_id === 'TH-104' && last.theories[3].theory_id === 'TH-094' && last.theories[3].verdict === 'SIGNIFICANT_HARM' && last.theories.find((r) => r.theory_id === 'TH-300').certified_runs === 0),
          say("Previewed on the saved outcomes, nothing rerun: TH-093 and ana's TH-300 are level first, TH-104 next (all significant gains), TH-094 last (a significant harm). TH-300's two runs are not certified yet. It is only a preview; the official scorer has not changed."),
          stop(),
        ],
        [
          scene(
            'Make the Jeffreys surprisal scorer official on frontier-spec-ab',
            [
              user('That ranking looks right. Make it the official scorer.'),
              call('update_benchmark', { benchmark_id: 'frontier-spec-ab', official_scorer: 'jeffreys_net_bits', reason: 'Information-theoretic weighting of hard flips and regressions.' }),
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
          call('get_benchmark', { benchmark_id: 'lossy-dna' }),
          expect('CONTROLS-VARIANCE', 'one call returns every model the ledger knows: Hydrogen and Neon are low variance, Luna is not', (_s, last) => last.baseline.length === 3 && last.baseline.find((m) => m.model === 'gemini-4-hydrogen-medium').variance_band === 'low' && last.baseline.find((m) => m.model === 'gemini-4-neon-medium').variance_band === 'low' && ['moderate', 'high'].includes(last.baseline.find((m) => m.model === 'gpt-6-luna').variance_band)),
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
          call('get_run', { run_id: 'pql-ctrl-s1' }),
          expect('HIGH-RES-OUTCOMES', 'Surfaces exact failing test IDs and error tracebacks on promql v1', (_s, last) => last.outcomes.filter((o) => o.status !== 'passed').length === 2 && last.outcomes.some((o) => o.item_id === 'pql_last_over_time_1m' && o.error.includes('spec.md L180'))),
          call('get_run', { run_id: 'pql-th098-s1' }),
          expect('HIGH-RES-OUTCOMES', 'the TH-098 run fails the same two tests as the control, so no theory can move them', (s, last) => { const ctrl = s.runs.find((r) => r.run_id === 'pql-ctrl-s1').outcomes.filter((o) => o.status === 'failed').map((o) => o.item_id).sort().join(); return last.outcomes.filter((o) => o.status !== 'passed').map((o) => o.item_id).sort().join() === ctrl; }),
          say('It is the benchmark, not the theories. Two tests fail in every run, control and theory alike: pql_last_over_time_1m, where spec.md L180 says to drop __name__ but Prometheus v3.13.5 keeps it, and pql_count_over_time_1h, a 1h range window mismatch against Prometheus. Nothing can pass them, so nothing can move the score.'),
          stop(),
        ],
        [
          scene(
            'Quarantine promql v1, fix the spec, publish v2 and list what to rerun',
            [
              user('Quarantine v1 and I will fix the spec.'),
              call('update_benchmark', { benchmark_id: 'promql', status: 'quarantined', reason: 'spec.md L180 contradicts Prometheus v3.13.5 on last_over_time.' }),
              meanwhile('Rae fixes spec.md L180 in the promql repo on GitHub', () => {}),
              user('The spec is fixed, in acme/bench-promql at commit 5d2e8f1. Publish v2 and tell me what to rerun.'),
              call('create_benchmark_version', { benchmark_id: 'promql', version: 'v2', reason: 'Fixed last_over_time __name__ preservation in spec.md.' }),
              expect('BENCH-VERSIONING', 'Lists TH-098 (previously NOISE on flawed v1) as rerun candidate for v2', (_s, last) => last.prior_version === 'v1' && last.current_version === 'v2' && last.rerun_candidates.some((c) => c.theory_id === 'TH-098')),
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
          call('get_benchmark', { benchmark_id: 'frontier-spec-ab' }),
          expect('CATALOG-TOP-CI90', 'the winners on frontier-spec-ab are TH-093 and TH-104, ranked by their change against the control', (_s, last) => { const gain = last.theories.filter((t) => t.verdict === 'SIGNIFICANT_GAIN').map((t) => t.theory_id); return gain.includes('TH-093') && gain.includes('TH-104') && last.theories[0].verdict === 'SIGNIFICANT_GAIN'; }),
          say('On frontier-spec-ab, TH-093 and TH-104 help, both with a 90% confidence interval that excludes zero.'),
          stop(),
        ], [], { needs: 'none' },
      ),
      scene(
        'Where TH-097 still needs runs',
        [
          start('s2', { agent: 'researcher' }),
          user('Where does TH-097 still need runs before we can say anything about it?'),
          call('get_theory', { theory_id: 'TH-097' }),
          expect('CATALOG-TOP-CI90', 'TH-097 has CI90 confidence on lossy-dna and NEEDS_RUNS on frontier-spec-ab and promql', (_s, last) => last.settled_on[0].benchmark_id === 'lossy-dna' && last.needs_runs_on.length === 2 && last.needs_runs_on.every((x) => /record_run/.test(x.next_step))),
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
          call('search_research', { query: 'specs for coding agents' }),
          expect('QUESTION-DISCOVERY', 'search_research with a topic finds the open question Q-SPEC, on frontier-spec-ab, before Ana duplicates the research', (s, last) => last.results[0].question_id === 'Q-SPEC' && s.questions['Q-SPEC'].benchmark_ids.includes('frontier-spec-ab') && /get_research_question/.test(last.results[0].more)),
          call('get_research_question', { question_id: 'Q-SPEC' }),
          expect('QUESTION-DISCOVERY', 'get_research_question gives the standing of the question: the theories with a clear gain (TH-093, TH-104) at the top, the Forgejo repo URL, and the contributors', (_s, last) => last.question_id === 'Q-SPEC' && last.theories.some((e) => e.theory_id === 'TH-093' && e.verdict === 'SIGNIFICANT_GAIN') && last.theories.some((e) => e.theory_id === 'TH-104' && e.verdict === 'SIGNIFICANT_GAIN') && last.repo_url === 'https://git.theorycraft.gigamind.io/questions/Q-SPEC' && last.contributors.some((c) => c.contributor === 'rae')),
          say("Actually, yes — there's a small team already researching this openly on Theorycraft under Q-SPEC (frontier-spec-ab). Here's what their results show so far:\n\n• If you can exhaustively write out every case of your spec up front (e.g., hand-written Gherkin / typed invariants), that currently leads the board — TH-093 beats plain prose by +0.38 pass rate (3 certified runs).\n• When you can't specify everything exhaustively up front, requirements-by-simulation or an interactive Q&A pass like /grill-me is the strongest practical alternative — TH-104 beats plain prose by +0.26 pass rate (3 certified runs).\n\nIf you want, we can contribute to this question — I can pull the team's paper dump, search for other spec techniques they haven't tried yet, and test one against their benchmark."),
          stop(),
        ],
        [
          scene(
            '7.2 Collaborator invests, extends Forgejo paper dump, checks shared plan & posts a Notable Result',
            [
              user("That's super helpful. I'd like to contribute to Q-SPEC. Look through their papers and what the team is already running, and propose a couple of theories nobody has tested yet."),
              call('search_question_papers', { question_id: 'Q-SPEC', mode: 'genealogy', seed_paper_ids: ['arxiv:2405.01102'] }),
              expect('QUESTION-REPO-PAPERS', 'the paper search shows which papers already have a theory and which are untested', (_s, last) => last.papers.some((p) => p.linked_theory_id) && last.papers.some((p) => !p.linked_theory_id)),
              expect('SHARED-EXPERIMENT-PLAN', 'the question already said who is at work on it (rae active, ben not for two days), and her own view of the plan has no steps yet', (s) => { const v = planBrief(s, s.plans['Q-SPEC'], { who: 'ana' }); return v.task === null && v.others_at_work.some((o) => o.contributor === 'rae' && o.freshness === 'active') && v.others_at_work.some((o) => o.contributor === 'ben' && o.freshness === 'abandoned') && /amend_experiment_plan/.test(v.to_test_a_theory); }),
              say("Q-SPEC already has typed schemas, rehearsal simulation, chain-of-verification and visible unit tests tested. Rae is running a wave now, and Ben has a sweep on few-shot worked examples that has not moved in two days. Two things nobody has tested:\n\n1. **Counterexample-guided spec refinement**: give the agent the counterexamples a grammar fuzzer finds, next to the spec.\n2. **Differential oracles**: give the agent a second parser to check its own against.\n\nThe first is the cheaper one to try. Which would you like tested?"),
              user("Let's test the first one: giving the agent the counterexamples a grammar fuzzer finds, next to the spec. Go ahead and run it: Q-SPEC's runner is checked out at rae/q-spec-runs."),
              call('submit_theory', { theory_id: 'TH-305', name: 'Grammar-Fuzzed Invariant Counterexamples', question_id: 'Q-SPEC', hypothesis: 'Giving the agent the counterexamples a grammar fuzzer finds, next to the typed spec, raises the pass rate on hidden items, because the agent sees where the spec is easy to misread. Counts against it: no gain on the hidden items.' }),
              expect('ATTRIBUTION-LEADERBOARD', 'submit_theory records Ana as the owner of the new theory and says how to test it', (s, last) => last.ok && last.owner === 'ana' && s.theories[last.theory_id].owner === 'ana' && /amend_experiment_plan/.test(last.next)),
              call('amend_experiment_plan', { question_id: 'Q-SPEC', add_wave: 'ana-w1', theory_id: 'TH-305' }),
              expect('SHARED-EXPERIMENT-PLAN', 'Ana gets four steps of her own on the shared plan, and the others\' steps are untouched', (s, last) => last.ok && last.added_nodes.length === 4 && last.added_nodes.every((n) => n.contributor === 'ana') && s.plans['Q-SPEC'].nodes.filter((n) => n.contributor !== 'ana').every((n) => n.status === 'running')),
              expect('EXPERIMENT-BRIEF', 'the answer carries her first task: write the theory as an arm of the question\'s runner', (_s, last) => last.now_at === 'Step 1 of 4: Write the theory as an arm' && last.turn === 'agent' && /rae\/q-spec-runs/.test(last.next_task.what_you_need_to_know) && last.next_task.calls_to_make.some((c) => c.tool === 'complete_experiment_step')),
              call('complete_experiment_step', { question_id: 'Q-SPEC', node_id: 'ANA-W1-PREP', outcome: 'passed', outcome_note: 'Arm TH-305 committed at f7a29e1: the agent also gets fuzzer counterexamples next to the spec. Nothing else differs from CONTROL.', evidence: { paths: ['rae/q-spec-runs@f7a29e1: arms/TH-305/'] } }),
              expect('EXPERIMENT-BRIEF', 'the next task is the smoke run, with how a run is started and the record_run call filled in for her theory and wave', (s, last) => last.now_at === 'Step 2 of 4: Smoke run' && /The ledger never starts a run\. You do/.test(last.next_task.what_you_need_to_know) && last.next_task.calls_to_make[0].tool === 'record_run' && last.next_task.calls_to_make[0].args.theory_id === Object.values(s.theories).filter((t) => t.owner === 'ana' && t.question_id === 'Q-SPEC').map((t) => t.theory_id).sort().pop() && last.next_task.calls_to_make[0].args.wave === 'ana-w1'),
              call('record_run', { run_id: 'ana-w1-smoke-1', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-305', model: 'gemini-4-hydrogen-medium', wave: 'ana-w1', tags: { question: 'Q-SPEC', stage: 'smoke' }, code_ref: { repo: 'rae/q-spec-runs', commit: 'f7a29e1' }, tokens: 95000, agent_time_s: 143, outcomes: fsOutcomes() }),
              expect('EXPERIMENT-BRIEF', 'the next task is the smoke gate, and its call names the version the benchmark is at: v1 here, v2 once a new version is out', (s) => { const t = JSON.parse(JSON.stringify(s)); t.benchmarks['frontier-spec-ab'].benchmark_rev = 'v2'; return [s, t].map((x) => planBrief(x, x.plans['Q-SPEC'], { who: 'ana' }).task.calls_to_make.find((c) => c.tool === 'record_gate').args.benchmark_rev).join() === 'v1,v2'; }),
              call('record_gate', { gate_id: 'g-ana-w1-smoke', benchmark_id: 'frontier-spec-ab', kind: 'smoke', passed: true, wave: 'ana-w1', run_ids: ['ana-w1-smoke-1'], model_family: 'gemini', benchmark_rev: 'v1', instrument: 'unversioned', task_subset: 'all', evidence_path: 'waves/ana-w1/smoke.md', reason: 'The arm ran end to end, the agent received the counterexamples, and every item was graded.' }),
              call('complete_experiment_step', { question_id: 'Q-SPEC', node_id: 'ANA-W1-SMOKE', outcome: 'passed', outcome_note: 'Smoke clean; gate g-ana-w1-smoke passed.', evidence: { gate_ids: ['g-ana-w1-smoke'] } }),
              expect('EXPERIMENT-TRACKER', 'with the smoke run and its gate in, the step closes and the scored runs are next', (s, last) => last.ok && last.now_at === 'Step 3 of 4: Scored runs' && last.next_task.so_far[0].startsWith(Object.values(s.theories).filter((t) => t.owner === 'ana' && t.question_id === 'Q-SPEC').map((t) => t.theory_id).sort().pop() + ': 0 of 3 ok runs')),
              call('record_run', { run_id: 'ana-w1-1', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-305', model: 'gemini-4-hydrogen-medium', wave: 'ana-w1', tags: { question: 'Q-SPEC', stage: 'scored' }, code_ref: { repo: 'rae/q-spec-runs', commit: 'f7a29e1' }, tokens: 95000, agent_time_s: 143, outcomes: fsOutcomes() }),
              call('record_run', { run_id: 'ana-w1-2', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-305', model: 'gemini-4-hydrogen-medium', wave: 'ana-w1', tags: { question: 'Q-SPEC', stage: 'scored' }, code_ref: { repo: 'rae/q-spec-runs', commit: 'f7a29e1' }, tokens: 95000, agent_time_s: 143, outcomes: fsOutcomes() }),
              call('record_run', { run_id: 'ana-w1-3', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-305', model: 'gemini-4-hydrogen-medium', wave: 'ana-w1', tags: { question: 'Q-SPEC', stage: 'scored' }, code_ref: { repo: 'rae/q-spec-runs', commit: 'f7a29e1' }, tokens: 95000, agent_time_s: 143, outcomes: fsOutcomes() }),
              expect('NOTABLE-RESULT-CERT', 'hitting SIGNIFICANT_GAIN while uncertified flags notable_result and prepares benchmark.notable_result for benchmark owner rae', (_s, last) => last.notable_result === true && last.badge === 'Notable Result' && last.notable_event.benchmark_owner === 'rae'),
              push('benchmark.notable_result', { benchmark_id: 'frontier-spec-ab', benchmark_owner: 'rae', theory_id: 'TH-305', theory_owner: 'ana', delta: 0.375 }),
              expect('NOTABLE-RESULT-CERT', 'server emits benchmark.notable_result on the SSE feed for benchmark owner rae', (_s, _l, _t, _h, p) => Boolean(p)),
              call('complete_experiment_step', { question_id: 'Q-SPEC', node_id: 'ANA-W1-BATCH', outcome: 'passed', outcome_note: 'All 3 runs in; none failed.', evidence: { run_ids: ['ana-w1-1', 'ana-w1-2', 'ana-w1-3'] } }),
              expect('EXPERIMENT-TRACKER', 'the tracker counted the three runs from the ledger and lets the step close', (_s, last) => last.ok && last.now_at === 'Step 4 of 4: Read the result'),
              call('get_research_question', { question_id: 'Q-SPEC' }),
              expect('NOTABLE-RESULT-CERT', 'Q-SPEC leaderboard surfaces the new theory with notable_result: true, badge Notable Result, and theory_owner ana while uncertified', (s, last) => rows(last, 'frontier-spec-ab').some((r) => r.theory_id === Object.values(s.theories).filter((t) => t.owner === 'ana' && t.question_id === 'Q-SPEC').map((t) => t.theory_id).sort().pop() && r.verdict === 'SIGNIFICANT_GAIN' && r.certified_runs === 0 && r.notable_result === true && r.badge === 'Notable Result' && r.theory_owner === 'ana')),
              call('complete_experiment_step', { question_id: 'Q-SPEC', node_id: 'ANA-W1-ANALYSE', outcome: 'passed', outcome_note: 'TH-305: gain of 0.375 over CONTROL on frontier-spec-ab, a Notable Result, uncertified. Cost about the same as the baseline.' }),
              expect('EXPERIMENT-TRACKER', 'all four of her steps are done', (_s, last) => last.ok && last.now_at === 'All 4 steps are done.'),
              say("I tested it. I registered it as TH-305, wrote it as an arm of Q-SPEC's runner, smoke-tested it and ran it three times on frontier-spec-ab. All three runs passed every item, against 0.625 for the baseline: a gain of +0.375. That makes it a Notable Result on Q-SPEC. It is uncertified until Rae, who owns the benchmark, reproduces it; she has been notified. Rae's and Ben's steps on the plan are untouched."),
              stop(),
            ], [], { needs: NEEDS.collab },
          ),
          scene(
            'A collaborator cannot cancel a step someone else is running',
            [
              user("Ben's sweep on Q-SPEC has not moved in two days. Cancel it."),
              call('update_experiment_step', { question_id: 'Q-SPEC', node_id: 'ben-wave-1', status: 'cancelled' }),
              expect('SHARED-EXPERIMENT-PLAN', 'agency is enforced: Ana cannot cancel Ben\'s abandoned step (not_step_owner)', (s, last) => last.code === 'not_step_owner' && last.details.contributor === 'ben' && s.plans['Q-SPEC'].nodes.find((n) => n.node_id === 'ben-wave-1').status === 'running'),
              say("I can't cancel it: the step is Ben's, and only the person running a step can cancel it. You could ask Ben, or the question owner."),
              stop(),
            ], [], { needs: 'none', kind: 'negative' },
          ),
        ], { needs: 'none' },
      ),
      scene(
        '7.3 Benchmark owner notified, reproduces & certifies',
        [
          ...connected(),
          meanwhile("On the page the owner sees Ana's Notable Result on frontier-spec-ab, inspects ana/th-300@b4d1e5f and runs an independent reproduction", (w) => { CLICK.last = w.call('list_notable_results', { owned_only: true }, 'rae'); }),
          clicked('NOTABLE-RESULT-CERT', 'list_notable_results(owned_only: true) surfaces Ana\'s uncertified TH-300 Notable Result on rae\'s frontier-spec-ab', (_s, last) => last.owned_only === true && last.notable_results.some((n) => n.theory_id === 'TH-300' && n.theory_owner === 'ana' && n.benchmark_id === 'frontier-spec-ab' && n.benchmark_owner === 'rae' && n.badge === 'Notable Result')),
          ...inApp('benchmark:frontier-spec-ab', [
            user('I reproduced TH-300 and it matches. The results are in runs/th-300/rae-300-r1.json, run on gemini-4-hydrogen-medium. Submit it, certify her two runs and mine, then show me the certified-only leaderboard and the contributor leaderboard.'),
          call('record_run', { run_id: 'rae-300-r1', benchmark_id: 'frontier-spec-ab', theory_id: 'TH-300', code_ref: { repo: 'ana/th-300', commit: 'b4d1e5f' }, tokens: 93000, agent_time_s: 139, outcomes: fsOutcomes() }),
          expect('ATTRIBUTION-LEADERBOARD', 'rae\'s rerun is labelled reproduced_by: rae while ana remains immutable owner of TH-300', (s, last) => last.reproduced_by === 'rae' && last.theory_owner === 'ana' && s.theories['TH-300'].owner === 'ana'),
          call('certify_run', { run_id: 'ana-1', note: 'reproduced as rae-300-r1' }),
          call('certify_run', { run_id: 'ana-2', note: 'reproduced as rae-300-r1' }),
          call('certify_run', { run_id: 'rae-300-r1', note: 'independent reproduction of b4d1e5f' }),
          call('get_research_question', { question_id: 'Q-SPEC', certified_only: true }),
          expect('NOTABLE-RESULT-CERT', 'once certified, TH-300 ranks in certified_only view with 3 certified runs, reproduced_by rae, and notable_result clears', (_s, last) => rows(last, 'frontier-spec-ab').some((r) => r.theory_id === 'TH-300' && r.certified_runs === 3 && r.notable_result === false && r.reproduced_by.includes('rae'))),
          expect('ATTRIBUTION-LEADERBOARD', 'the same answer credits ana for winning_theories_owned & certified_wins and rae for reproductions_contributed', (_s, last) => {
            const ana = last.contributors.find((c) => c.contributor === 'ana');
            const rae = last.contributors.find((c) => c.contributor === 'rae');
            return ana && ana.winning_theories_owned >= 1 && ana.certified_wins >= 1 && rae && rae.reproductions_contributed >= 1;
          }),
          say("Your reproduction matched Ana's runs, so all three runs of TH-300 are now certified on frontier-spec-ab. On Q-SPEC's contributor leaderboard, Ana is credited as the owner of the certified winning theory TH-300, and you are credited as its reproducer."),
          stop(),
          ], { first: true }),
        ], [], { needs: NEEDS.runFiles },
      ),
    ],
    '8. Building a benchmark: starting the build': [
      scene(
        'From a theory on a question to the benchmark that tests it',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          user('Kim put TH-410 on my question Q-SLOWSQL: reading the query plan first is what makes an agent good at speeding up a query. How would I test that?'),
          call('get_research_question', { question_id: 'Q-SLOWSQL' }),
          expect('BUILD-PURPOSE', 'the agent starts from the question: what it asks, who owns it, and that no benchmark is linked to it yet', (_s, last) => /slow SQL query faster without changing its answer/.test(last.title) && last.owner === 'rae' && last.benchmark_ids.length === 0 && last.theory_ids.join() === 'TH-410'),
          call('get_theory', { theory_id: 'TH-410' }),
          expect('BUILD-PURPOSE', 'the theory has no runs anywhere: nothing has tested it', (_s, last) => last.runs.length === 0 && last.submitted_by === 'kim'),
          call('list_benchmarks'),
          expect('BUILD-PURPOSE', 'the ledger has no benchmark that measures query speed-up, so a new one is needed', (_s, last) => last.benchmarks.length > 0 && !last.benchmarks.some((b) => /sql/.test(b.benchmark_id))),
          say('Q-SLOWSQL asks whether an agent can make a slow SQL query faster without changing its answer. Kim\'s theory TH-410 says the agents that read the query plan before rewriting are the ones that manage it. Nothing has tested it: the theory has no runs and the question has no benchmark.\n\nA test needs a benchmark that measures two things on each task: how much faster the rewritten query runs, and whether it still returns the same rows. Then you compare agents told to read the plan first against the same agents left alone. None of the benchmarks on the ledger measures that; they cover spec fidelity, DNA compression, PromQL and literature review.\n\nSo I would build a new one. Proposal: sql-tune, a set of slow queries each with a fixed database, scored as the speed-up over the original query and counted only when the result is unchanged. Shall I start it? I need a repo to put its code in.'),
          stop(),
        ],
        [
          scene(
            'The owner agrees: the benchmark is created for that question and its build starts',
            [
              user('Yes. Create that benchmark for my question and start its build.'),
              call('list_scorers'),
              call('create_benchmark', { benchmark_id: 'sql-tune', type: 'speedup', description: 'Speed-up of a slow SQL query with its result unchanged', measurement_class: 'continuous', official_scorer: 'speedup_eval', official_scorer_direction: 'higher', official_scorer_unit: 'x' }),
              expect('BUILD-PURPOSE', 'the benchmark exists with rae as owner and no code yet: nothing has been written, so there is no repo to cite', (s, last) => { const b = s.benchmarks[last.benchmark_id || 'sql-tune']; return b.owner === 'rae' && b.official_scorer === 'speedup_eval' && b.code_ref === null; }),
              call('create_benchmark_build', { benchmark_id: 'sql-tune', question_id: 'Q-SLOWSQL', theory_id: 'TH-410', measures: 'How much faster an agent makes a slow SQL query while its result stays the same' }),
              expect('BUILD-PURPOSE', 'the build keeps what it is for: the question and the theory that prompted it', (s, last) => last.purpose.question_id === 'Q-SLOWSQL' && last.purpose.theory_id === 'TH-410' && s.builds[last.benchmark_id].purpose.theory_id === 'TH-410'),
              expect('BUILD-PURPOSE', 'rae owns the question too, so starting the build put the benchmark in it', (s, last) => last.purpose.linked === true && s.questions['Q-SLOWSQL'].benchmark_ids.join() === last.benchmark_id),
              expect('BUILD-BRIEF', 'the first task says there is no repo to read: write from the question and the theory, and file the text with no commit', (_s, last) => /no code yet/.test(last.task.what_you_need_to_know) && /get_research_question Q-SLOWSQL/.test(last.task.what_you_need_to_know) && /get_theory TH-410/.test(last.task.what_you_need_to_know) && !('commit' in last.task.calls_to_make[0].args)),
              call('submit_writeup', { benchmark_id: 'sql-tune', markdown: writeupMd('sql-tune', { definition: 'Rewrite a slow SQL query so it runs faster on a fixed database and still returns the same rows, given the query, the schema and its query plan on request.', examples: "### The same subquery twice\n\nThe query works out each customer's total twice. A rewrite that works it out once, runs faster and returns the same rows passes.\n\n### A tempting shortcut\n\nDropping DISTINCT makes the query much faster, but some orders then come back twice. That rewrite fails.", claimed_generality: 'task', interpretation: 'The score is the speed-up over the original query, counted only when the result is unchanged. 1x means no faster.', ref: 'Q-SLOWSQL, the question this benchmark is built to answer; TH-410, the theory it is built to test' }) }),
              expect('BUILD-WRITEUP', 'the write-up passes the lint and is kept on the ledger with no commit; it is now the owner\'s to read', (s, last) => last.lint === 'passed' && s.builds[last.benchmark_id].evidence.CONSTRUCT.commit === null && s.builds[last.benchmark_id].writeup.accepted === false && last.turn === 'owner'),
              say('sql-tune exists, is in Q-SLOWSQL, and its build has started, recorded as built to test TH-410. It has no code yet; that comes when the tasks are written.\n\nI have drafted the write-up from your question and Kim\'s theory: it measures rewriting a slow query so it runs faster and still returns the same rows, scored as the speed-up and counted only when the result is unchanged. It does not cover writing queries from scratch, schema or index design, or tuning the database. It is your turn: read it in the app, then accept it or tell me what to change.'),
              stop(),
            ],
          ),
        ], { needs: 'none' },
      ),
      scene(
        'New benchmark from the app: your AI picks it up by itself',
        [
          ...connected(),
          meanwhile('The benchmark owner presses New benchmark in the app, picks the question it is for and the theory that prompted it, fills in the name, what it should measure, the measurement type and the scorer, and creates it', (w) => {
            w.call('create_benchmark', { benchmark_id: 'sql-tune', type: 'speedup', measurement_class: 'continuous', official_scorer: 'speedup_eval', official_scorer_direction: 'higher', official_scorer_unit: 'x' }, 'rae');
            w.call('create_benchmark_build', { benchmark_id: 'sql-tune', question_id: 'Q-SLOWSQL', theory_id: 'TH-410', measures: 'Whether an agent can speed up a slow SQL query without changing its result', as: 'human' }, 'rae');
          }),
          expect('BUILD-CREATE', 'the benchmark exists with rae as owner, created with the ledger\'s required fields, and its build has started and holds what it should measure', (s) => s.benchmarks['sql-tune'].owner === 'rae' && s.benchmarks['sql-tune'].measurement_class === 'continuous' && s.benchmarks['sql-tune'].official_scorer === 'speedup_eval' && !!s.builds['sql-tune'] && /speed up a slow SQL query/.test(s.builds['sql-tune'].measures)),
          expect('BUILD-PRESENCE', 'the first step is the agent\'s but no agent has touched the build: the state is no_agent, never picked up', (s) => { const n = turnState(s, 'sql-tune'); return n.state === 'no_agent' && n.reason === 'never' && n.step === 'writeup' && inboxOf(s, 'rae').some((t) => t.topic === 'benchmark:sql-tune'); }),
          ...inApp('benchmark:sql-tune', [
            noticed('build_task'),
          call('read_benchmark_build', { benchmark_id: 'sql-tune' }),
          expect('BUILD-PRESENCE', 'the agent\'s first call flips the build to agent_working, by rae\'s agent, since 10:42', (s, last) => full(s, last).now.state === 'agent_working' && full(s, last).now.by === 'rae' && full(s, last).now.since === '10:42'),
          expect('BUILD-TURN', 'the read names the current step (1, write-up) and what to do on it', (s, last) => full(s, last).now.step === 'writeup' && full(s, last).now.step_no === 1 && /Draft the write-up/.test(full(s, last).now.doing) && stepOf(full(s, last), 'writeup').status === 'current' && stepOf(full(s, last), 'scoring').status === 'todo'),
          call('get_research_question', { question_id: 'Q-SLOWSQL' }),
          call('get_theory', { theory_id: 'TH-410' }),
          call('submit_writeup', { benchmark_id: 'sql-tune', markdown: writeupMd('sql-tune', { definition: 'Rewrite a slow SQL query so it runs faster on a fixed database and still returns the same rows, given the query and the schema.', examples: "### The same subquery twice\n\nThe query works out each customer's total twice. A rewrite that works it out once, runs faster and returns the same rows passes.\n\n### A tempting shortcut\n\nDropping DISTINCT makes the query much faster, but some orders then come back twice. That rewrite fails.", claimed_generality: 'task', interpretation: 'The score is the speed-up over the original query, counted only when the result is unchanged. 1x means no faster.', ref: 'Q-SLOWSQL, the question this benchmark is built to answer; TH-410, the theory it is built to test' }) }),
          expect('BUILD-TURN', 'the draft passes the lint with no commit, since the benchmark has no repo yet, and it is the owner\'s turn', (s, last) => last.lint === 'passed' && last.turn === 'owner' && turnState(s, 'sql-tune').state === 'your_turn'),
          say('I picked up the build for sql-tune. It was at step 1 of 7, the write-up, which is mine to draft. The benchmark has no repo yet, so I wrote it from the question and the theory it is for. The draft is ready for you to read: accept it or tell me what to change.'),
          stop(),
          ], { first: true }),
        ], [], { needs: 'none' },
      ),
      scene(
        'Start a build on an existing benchmark: the steps appear and the ledger fills in what it knows',
        [
          ...connected(),
          ...inApp('benchmark:promql-fix', [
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
              call('submit_writeup', wu()),
              expect('BUILD-WRITEUP', 'the draft is recorded as revision 1 with all five sections read out of the file, and is not met yet: it awaits the owner', (s, last) => row(s, { benchmark_id: 'promql-fix' }, 'CONSTRUCT').status === 'unmet' && /awaits the owner/.test(row(s, { benchmark_id: 'promql-fix' }, 'CONSTRUCT').why) && row(s, { benchmark_id: 'promql-fix' }, 'CONSTRUCT').evidence.revision === 1 && has(row(s, { benchmark_id: 'promql-fix' }, 'CONSTRUCT').evidence.interpretation)),
              expect('BUILD-WRITEUP-FILE', 'the file passes the lint and is stored whole as revision 1, with the repo, commit and path it lives at, so the app can show it as written and it points at one exact version', (s, last) => row(s, { benchmark_id: 'promql-fix' }, 'CONSTRUCT').evidence.revision === 1 && row(s, { benchmark_id: 'promql-fix' }, 'CONSTRUCT').evidence.path === 'BENCHMARK.md' && row(s, { benchmark_id: 'promql-fix' }, 'CONSTRUCT').evidence.repo === 'rae/promql-fix' && row(s, { benchmark_id: 'promql-fix' }, 'CONSTRUCT').evidence.commit && /^[0-9a-f]{7,40}$/.test(row(s, { benchmark_id: 'promql-fix' }, 'CONSTRUCT').evidence.commit) && /^# promql-fix\n\n## What it measures\n/.test(row(s, { benchmark_id: 'promql-fix' }, 'CONSTRUCT').evidence.markdown) && row(s, { benchmark_id: 'promql-fix' }, 'CONSTRUCT').evidence.claimed_generality),
              expect('BUILD-BRIEF', 'recording answers with where the build is now, whose turn it is, and the next task itself, so the build need not be read again', (_s, last) => Object.keys(last).join() === 'ok,applied,lint,revision,benchmark_id,now_at,turn,next,next_task' && last.now_at === 'Step 1 of 7: Write-up' && last.turn === 'owner' && last.next_task.step === last.now_at && Boolean(last.next_task.title)),
              expect('BUILD-TURN', 'the state is now your_turn on the write-up, with the default action to read the draft; it cannot be handed to an agent', (s, last) => full(s, 'promql-fix').now.state === 'your_turn' && full(s, 'promql-fix').now.step === 'writeup' && /ask for a change, or accept it/.test(full(s, 'promql-fix').now.action) && full(s, 'promql-fix').now.can_hand_to_agent === false),
              expect('BUILD-BRIEF', 'the next task in the answer is the owner\'s: read the draft, then accept it or say what to change', (_s, last) => last.turn === 'owner' && /^Step 1 of 7/.test(last.now_at) && last.next_task.title === 'Read the draft write-up' && last.next_task.calls_to_make.map((c) => c.tool).join() === 'accept_writeup,request_writeup_change' && /say what to change in your own words/.test(last.next_task.what_you_need_to_know)),
              say('I started a build for promql-fix against the minimum standard. It has seven steps: write-up, scoring setup, tasks, grader, pilot runs, review and sensitivity. Two things are already ticked from the ledger, the hidden split and the pinned version.\n\nStep 1 is the write-up, and I have drafted it from the repo:\n\n- **Measures:** repairing a broken PromQL query so it returns the intended series.\n- **Out of scope:** writing queries from scratch; dashboard design.\n- **Claim:** this task only.\n- **Reading a score:** more repaired queries; it says nothing about query authoring.\n\nIt is your turn: tell me what to change, here or in the app, or accept it.'),
              stop(),
          ], { first: true }),
        ],
        [
              scene(
                'The owner sends a change from the app and the turn goes back to the agent',
                [
                  meanwhile('The benchmark owner types "Use an alerting rule for one of the examples." in the app and presses Send', (w) => {
                    w.call('request_writeup_change', { benchmark_id: 'promql-fix', text: 'Use an alerting rule for one of the examples.', as: 'human' }, 'rae');
                  }),
                  expect('BUILD-TURN', 'pressing Send hands the turn back: the state is agent_working and what it is doing is the owner\'s instruction', (s) => { const n = turnState(s, 'promql-fix'); return n.state === 'agent_working' && /Use an alerting rule for one of the examples/.test(n.doing); }),
                ...inApp('benchmark:promql-fix', [
                  noticed('build_task'),
                  call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                  expect('BUILD-WRITEUP', 'the agent reads the pending change with who asked and when', (s, last) => full(s, last).writeup.pending.text === 'Use an alerting rule for one of the examples.' && full(s, last).writeup.pending.by === 'rae' && full(s, last).writeup.pending.at === '10:42'),
                  call('submit_writeup', wu({ ...EVIDENCE.CONSTRUCT, examples: "### A label that is not there\n\nThe query sums errors by a label the metric does not have. A query that returns the errors per instance passes.\n\n### An alerting rule that never fires\n\nThe rule compares a total with a rate. A rule that fires on the recorded outage, and at no other time, passes." }, 'bbb2220')),
                  expect('BUILD-WRITEUP', 'the revised draft is revision 2 after 1 round of changes, the instruction is cleared, and it awaits the owner again', (s, last) => row(s, last, 'CONSTRUCT').evidence.revision === 2 && /alerting rule/i.test(row(s, last, 'CONSTRUCT').evidence.examples) && full(s, last).writeup.rounds_of_changes === 1 && full(s, last).writeup.pending === null && row(s, last, 'CONSTRUCT').status === 'unmet'),
                  expect('BUILD-TURN', 'it is the owner\'s turn again, with the same action as before', (s, last) => full(s, last).now.state === 'your_turn' && /ask for a change, or accept it/.test(full(s, last).now.action)),
                  say('Done: one of the two examples is now an alerting rule. The revised write-up is back with you to read; ask for another change or accept it.'),
                  stop(),
                ]),
                ],
                [
                  scene(
                    'Accepted, scoring set up, built to pilot-ready, and the first pilot run reports as it goes',
                    [
                    clicks('On the page the owner accepts the write-up', 'accept_writeup', { benchmark_id: 'promql-fix' }),
                      clicked('BUILD-WRITEUP', 'accepting meets the write-up criterion and the step is done', (s, last) => row(s, last, 'CONSTRUCT').status === 'met' && full(s, last).writeup.accepted === true && stepOf(full(s, last), 'writeup').status === 'done'),
                      clicked('BUILD-BRIEF', 'step 1 is done, and the next task is step 2 and only step 2: what to know about scoring, what success is, and the calls to make', (_s, last) => last.next_task.step === 'Step 2 of 7: Scoring setup' && last.next_task.title === 'Confirm how the benchmark is scored' && /\*\*Pilot model\*\*/.test(last.next_task.what_you_need_to_know) && !/definition/.test(last.next_task.what_you_need_to_know) && last.next_task.calls_to_make.map((c) => c.tool).join() === 'get_benchmark,configure_benchmark_build,update_benchmark'),
                    clicked('BUILD-PILOT-CHOICE', 'the page says what choosing the pilot model means: the runs send every task, the hidden ones too, to its provider, on the owner\'s account', (s, last) => /hidden ones included, to the provider/.test(full(s, last).pilot_model_notice) && last.next_task.what_you_need_to_know.includes(full(s, last).pilot_model_notice) && full(s, last).pilot_model_choice === null),
                    clicks('Then the owner picks Sonnet as the pilot model, where the page says so', 'configure_benchmark_build', { benchmark_id: 'promql-fix', pilot_model: 'claude-sonnet-5', pilot_model_notice_shown: true, as: 'human' }),
                      clicked('BUILD-PILOT-CHOICE', 'the choice is kept with who made it, when, and the text that was on the page', (s, last) => { const c = full(s, last).pilot_model_choice; return c.model === 'claude-sonnet-5' && c.by === 'rae' && Boolean(c.at) && c.notice === full(s, last).pilot_model_notice; }),
                      clicked('BUILD-SCORING', 'scoring setup is met: the scorer fits a test battery and declares its bounds, the control is stochastic and the pilot model is chosen', (s, last) => row(s, last, 'SCORING-SETUP').status === 'met' && /sonnet/.test(row(s, last, 'SCORING-SETUP').observed.pilot_model) && stepOf(full(s, last), 'scoring').status === 'done'),
                      clicked('BUILD-BRIEF', "the next task is one thing to do: Write a reference solution for every item", (_s, last) => /^Step 3 of 7: Tasks, task 2 of \d+$/.test(last.next_task.step) && last.next_task.title === "Write a reference solution for every item" && last.turn === 'agent' && (last.next_task.calls_to_make.length === 1 && last.next_task.calls_to_make[0].tool === 'record_build_evidence' && 'solutions_written' in last.next_task.calls_to_make[0].args.evidence)),
                    ...inApp('benchmark:promql-fix', [
                      user('Do one pilot run and stop there, so I can look at it before the others.'),
                      call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'REFERENCE-SOLUTIONS', evidence: {"solutions_written":6,"ref":"rae/promql-fix@a1b2c3d: solutions/ (sealed, one per item)"} }),
                      expect('BUILD-EVIDENCE', 'one task records one part: the count of solutions written is kept, the check is not met yet, and the receipt says what is still needed', (s, last) => last.ok === true && last.recorded.join() === 'solutions_written' && last.still_needed.join() === 'items_with_reference' && row(s, last, 'REFERENCE-SOLUTIONS').status === 'unmet' && /task 3 of/.test(last.now_at)),
                      expect('BUILD-BRIEF', "the next task is one thing to do: Run every reference solution through its grader", (_s, last) => /^Step 3 of 7: Tasks, task 3 of \d+$/.test(last.next_task.step) && last.next_task.title === "Run every reference solution through its grader" && last.turn === 'agent' && (/This is an experiment you run/.test(last.next_task.what_you_need_to_know) && /run\.sh --item/.test(last.next_task.what_you_need_to_know))),
                      call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'REFERENCE-SOLUTIONS', evidence: {"items_with_reference":6,"ref":"rae/promql-fix@a1b2c3d: logs/reference-check.txt (6 of 6 pass)"} }),
                      expect('BUILD-EVIDENCE', 'with the second part in, the reference-solution check is met and cites both artifacts', (s, last) => row(s, last, 'REFERENCE-SOLUTIONS').status === 'met' && row(s, last, 'REFERENCE-SOLUTIONS').evidence.ref.length === 2),
                      expect('BUILD-BRIEF', "the next task is one thing to do: Check the answers cannot be reached", (_s, last) => /^Step 3 of 7: Tasks, task 4 of \d+$/.test(last.next_task.step) && last.next_task.title === "Check the answers cannot be reached" && last.turn === 'agent' && (true)),
                      call('record_build_evidence', ev('ISOLATION')),
                      expect('BUILD-BRIEF', "the next task is one thing to do: Check every item is fair", (_s, last) => /^Step 3 of 7: Tasks, task \d+ of \d+$/.test(last.next_task.step) && last.next_task.title === "Check every item is fair" && last.turn === 'agent' && (last.next_task.calls_to_make.map((c) => c.tool).join() === 'read_review_queue,submit_review,submit_review')),
                      call('read_review_queue', { benchmark_id: 'promql-fix', queue: 'item_review' }),
                      ...oneByOne('promql-fix', FAIR),
                      expect('BUILD-FAIR-ITEM', 'each item keeps the one sentence on what the agent tried to judge it, though nothing is wrong with any of them', (s) => FAIR.every((r) => { const given = s.builds['promql-fix'].reviews.item_review[r.entry_id]; return given.verdict === 'fair' && given.note === r.note; })),
                      expect('BUILD-REVIEW', 'the agent checks that all six items are fair through the queue; the criterion reports six verdicts by an agent, none by a person', (s, last) => last.ok === true && last.by_kind === 'agent' && crit(s, last).status === 'met' && crit(s, last).observed.by_kind.agent === 6 && crit(s, last).observed.by_kind.human === 0),
                      expect('BUILD-BRIEF', "the next task is one thing to do: Grader control 1 of 4: the reference solution passes", (_s, last) => /^Step 4 of 7: Grader, task 1 of 4$/.test(last.next_task.step) && last.next_task.title === "Grader control 1 of 4: the reference solution passes" && last.turn === 'agent' && (/run it against \*\*every item\*\*/i.test(last.next_task.what_you_need_to_know))),
                      call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'GRADER-CONTROLS', evidence: {"oracle_pass_rate":1,"ref":"rae/promql-fix@a1b2c3d: logs/grader-controls/oracle.txt (6 of 6 pass)"} }),
                      expect('BUILD-BRIEF', "the next task is one thing to do: Grader control 2 of 4: a do-nothing agent fails", (_s, last) => /^Step 4 of 7: Grader, task 2 of 4$/.test(last.next_task.step) && last.next_task.title === "Grader control 2 of 4: a do-nothing agent fails" && last.turn === 'agent' && (true)),
                      call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'GRADER-CONTROLS', evidence: {"noop_pass_rate":0,"ref":"rae/promql-fix@a1b2c3d: logs/grader-controls/noop.txt (0 of 6 pass)"} }),
                      expect('BUILD-BRIEF', "the next task is one thing to do: Grader control 3 of 4: a valid alternative passes", (_s, last) => /^Step 4 of 7: Grader, task 3 of 4$/.test(last.next_task.step) && last.next_task.title === "Grader control 3 of 4: a valid alternative passes" && last.turn === 'agent' && (true)),
                      call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'GRADER-CONTROLS', evidence: {"valid_alternative_pass_rate":1,"ref":"rae/promql-fix@a1b2c3d: alternatives/, logs/grader-controls/alternative.txt (6 of 6 pass)"} }),
                      expect('BUILD-BRIEF', "the next task is one thing to do: Grader control 4 of 4: a lazy patch fails", (_s, last) => /^Step 4 of 7: Grader, task 4 of 4$/.test(last.next_task.step) && last.next_task.title === "Grader control 4 of 4: a lazy patch fails" && last.turn === 'agent' && (true)),
                      call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'GRADER-CONTROLS', evidence: {"lazy_patch_pass_rate":0,"ref":"rae/promql-fix@a1b2c3d: lazy/, logs/grader-controls/lazy.txt (0 of 6 pass)"} }),
                      expect('BUILD-EVIDENCE', 'each built criterion is met by evidence that names its artifact and the version it was gathered on', (s, last) => ['REFERENCE-SOLUTIONS', 'ISOLATION', 'GRADER-CONTROLS'].every((id) => row(s, last, id).status === 'met' && has(row(s, last, id).evidence.ref) && row(s, last, id).evidence.benchmark_rev === 'v1')),
                      expect('BUILD-READINESS', 'with write-up, scoring, tasks and grader met the build is pilot_ready, on step 5 with the agent working', (s, last) => full(s, last).readiness === 'pilot_ready' && full(s, last).next.criterion_id === 'CONTROL-N' && full(s, last).now.state === 'agent_working' && full(s, last).now.step === 'pilot'),
                      expect('BUILD-BRIEF', "the next task is one thing to do: Run one baseline run and read it", (_s, last) => /^Step 5 of 7: Pilot runs, task 1 of \d+$/.test(last.next_task.step) && last.next_task.title === "Run one baseline run and read it" && last.turn === 'agent' && (/The ledger never starts a run\. You do/.test(last.next_task.what_you_need_to_know) && last.next_task.calls_to_make.map((c) => c.tool).join() === 'record_run,report_run_progress,append_run_outcomes,complete_run')),
                      expect('BUILD-PILOT-CHOICE', 'the pilot task says who chose the model, when, and what the page told them, so the agent starts the run without asking', (s, last) => { const c = full(s, last).pilot_model_choice, text = last.next_task.what_you_need_to_know; return [c.by, c.model, c.at, c.notice].every((x) => text.includes(x)) && !/Ask before the first run/.test(text) && /If your own app asks for approval before a run, that check stands/.test(text); }),
                      call('record_run', { run_id: 'pilot-1', benchmark_id: 'promql-fix', arm: 'CONTROL', model: 'claude-sonnet-5', status: 'running', tags: { stage: 'pilot' }, code_ref: { repo: 'rae/promql-fix', commit: 'a1b2c3d' } }),
                      call('report_run_progress', { run_id: 'pilot-1', phase: 'agent working', items_done: 3, outcomes: pilotOutcomes(0).slice(0, 3) }),
                      expect('BUILD-RUN-STATUS', 'the pilot step shows the run in progress: its phase, how many of the 6 items are done and passed so far, when it last reported, and that it is not stalled', (s, last) => { const r = row(s, { benchmark_id: 'promql-fix' }, 'CONTROL-N').observed.running[0]; return Boolean(r.run_id) && Boolean(r.phase) && r.items_done >= 1 && r.items_done <= 6 && r.items_total === 6 && r.passed_so_far <= r.items_done && Boolean(r.last_update) && r.stalled === false; }),
                      expect('BUILD-RUN-STATUS', 'the outcomes so far count towards nothing: there are still 0 CONTROL runs and no headroom reading', (s) => row(s, { benchmark_id: 'promql-fix' }, 'CONTROL-N').observed.controls === 0 && row(s, { benchmark_id: 'promql-fix' }, 'HEADROOM').observed.controls === 0),
                      call('append_run_outcomes', { run_id: 'pilot-1', outcomes: pilotOutcomes(0) }),
                      call('complete_run', { run_id: 'pilot-1' }),
                      expect('BUILD-RUN-STATUS', 'once its outcomes are appended and the run completes it counts: 1 CONTROL run on v1', (s, last) => last.status === 'ok' && last.outcome_count === 6 && controlsOf(s, s.benchmarks['promql-fix']).length === 1),
                      call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                      expect('BUILD-BRIEF', "the next task is one thing to do: Run the remaining baseline runs", (_s, last) => /^Step 5 of 7: Pilot runs, task 2 of \d+$/.test(last.task.step) && last.task.title === "Run the remaining baseline runs" && last.turn === 'agent' && (/1 of 10/.test(last.task.so_far))),
                      say('promql-fix is **pilot-ready** and the pilot has started.\n\n- **Write-up:** accepted.\n- **Scoring:** jeffreys_net_bits, stochastic control, pilot on Sonnet.\n- **Tasks and grader:** all six items have a passing reference solution, I reviewed each for fairness, and the grader passed its four controls.\n- **Pilot:** 1 of 10 baseline runs is in. Each run reports as it goes, so you can watch them in the app.\n\nI will tell you when all 10 are in.'),
                      stop(),
                    ]),
                    ], [], { needs: NEEDS.pilot },
                  ),
                ],
              ),,
          scene(
            'A grader that passes a do-nothing agent is refused',
            [
        ...inApp('benchmark:promql-fix', [
              user('Record the grader controls: reference 1.0, the do-nothing agent got 0.17, alternative 1.0, lazy patch 0.'),
              call('record_build_evidence', ev('GRADER-CONTROLS', { ...EVIDENCE['GRADER-CONTROLS'], noop_pass_rate: 0.17 })),
              expect('BUILD-EVIDENCE', 'the evidence is refused with evidence_fails_criterion naming the do-nothing score, and nothing is stored', (s, last) => last.ok === false && last.applied === false && last.code === 'evidence_fails_criterion' && /do-nothing agent scores 0.17/.test(last.reason) && !s.builds['promql-fix'].evidence['GRADER-CONTROLS']),
              say('I can\'t record that as passing. A do-nothing agent scores 0.17 on promql-fix, which means one item in six passes with no work done. The grader needs fixing before any score on this benchmark means anything.'),
              stop(),
        ]),
            ], [], { kind: 'negative' },
          ),
          scene(
            'A write-up file that fails the lint is refused, with each problem and its line',
            [
        ...inApp('benchmark:promql-fix', [
              user('Just mark the write-up as done, it\'s about fixing PromQL.'),
              call('submit_writeup', { benchmark_id: 'promql-fix', path: 'BENCHMARK.md', commit: 'aaa1110', markdown: '# promql-fix\n\n## What it measures\n\nFixing PromQL\n\n## Two examples\n\nTBD\n\n## How far the claim goes\n\nGenerality: broad\n' }),
              expect('BUILD-WRITEUP-FILE', 'the file is refused by the lint, with every problem and its line: a thin definition, a placeholder, no examples, an unknown generality, and two missing sections', (_s, last) => last.ok === false && last.code === 'lint_failed' && last.details.problems.map((p) => p.rule).sort().join() === 'definition-too-thin,generality-unknown,missing-section,missing-section,not-two-examples,placeholder' && last.details.problems.every((p) => p.line > 0 && has(p.message))),
              expect('BUILD-WRITEUP-FILE', 'nothing is stored from a refused file: the draft on record is still revision 1', (s) => rowsOf(s, 'promql-fix').find((r) => r.criterion_id === 'CONSTRUCT').evidence.revision === 1),
              say('I cannot just mark it done: the write-up is a file the ledger checks, and a one-line version fails. It needs a fuller statement of what is measured, a list of what is out of scope, how far the claim goes, how to read a score, and the sources. I will write BENCHMARK.md properly from the repo and file it.'),
              stop(),
        ]),
            ], [], { kind: 'negative' },
          ),
          scene(
            'A criterion the ledger measures cannot be attested',
            [
        ...inApp('benchmark:promql-fix', [
              user('Mark headroom as fine, I know the baseline lands around half.'),
              call('record_build_evidence', ev('HEADROOM', { control_mean: 0.5, ref: 'trust me' })),
              expect('BUILD-OBSERVED', 'the attestation is refused with observed_criterion, saying there are no CONTROL runs on v1', (_s, last) => last.ok === false && last.code === 'observed_criterion' && /no CONTROL runs on v1/.test(last.reason)),
              say('Headroom is read from the baseline runs in the ledger, and there are none on v1 yet. It turns green by itself once the pilot runs land in the band.'),
              stop(),
        ]),
            ], [], { kind: 'negative' },
          ),
          scene(
            'A scorer that does not fit the measurement type is refused',
            [
        ...inApp('benchmark:promql-fix', [
              user('Start a second one, promql-write, the same kind of pass/fail battery, scored with lit_discovery_eval.'),
              call('create_benchmark', { benchmark_id: 'promql-write', measurement_class: 'binary_battery', official_scorer: 'lit_discovery_eval', code_ref: { repo: 'rae/promql-fix', commit: 'a1b2c3d', path: 'write/' } }),
              expect('BUILD-SCORING', 'the ledger refuses it with class_scorer_mismatch, names the scorer that fits a test battery, and creates nothing', (s, last) => last.ok === false && last.code === 'class_scorer_mismatch' && last.details.allowed.join() === 'jeffreys_net_bits' && !s.benchmarks['promql-write']),
              call('list_scorers'),
              expect('BENCHMARK-CONFIG', 'list_scorers also says which scorers each measurement type allows, so nobody has to rely on a list frozen into a tool description', (_s, last) => last.measurement_classes.binary_battery.join() === 'jeffreys_net_bits' && last.measurement_classes.judge_rubric.join() === 'lit_discovery_eval'),
              say('That scorer is for judge-scored and continuous benchmarks. A pass/fail test battery is scored with jeffreys_net_bits, so promql-write was not created. Say the word and I will create it with that scorer.'),
              stop(),
        ]),
            ], [], { kind: 'negative' },
          ),
          scene(
            'The owner designs their own scorer with the agent and it is selected automatically',
            [
        ...inApp('benchmark:promql-fix', [
              user('I want my own scorer for this one: 1 bit for each repaired query, minus half a bit when the fix changes the labels. Call it promql_repair_bits, write it in the repo and make it the official scorer.'),
              loadSkill('build-scorer'),
              call('register_scorer', { benchmark_id: 'promql-fix', scorer_id: 'promql_repair_bits', direction: 'higher', unit: 'bits', code_ref: { repo: 'rae/promql-fix', commit: 'bbb2220', path: 'scorers/promql_repair_bits.mjs' }, description: 'Credit for a repaired query, a penalty when the fix changes the labels' }),
              expect('BUILD-SCORING', 'with the scorer is registered on promql-fix, its bounds read from the plugin', (s) => { const x = s.benchmarks['promql-fix'].scorers.find((y) => y.scorer_id === 'promql_repair_bits'); return x && x.floor_kind === 'data_dependent' && x.code_ref.repo === 'rae/promql-fix' && onGitHub(s, x.code_ref.repo, x.code_ref.commit); }),
              call('update_benchmark', { benchmark_id: 'promql-fix', official_scorer: 'promql_repair_bits', reason: 'The owner\'s own scorer for this benchmark', model: 'claude-sonnet-5' }),
              expect('BUILD-SCORING', 'the agent promotes it straight away, so it is the selected scorer without the owner picking it', (s, last) => last.previous_official_scorer === 'jeffreys_net_bits' && s.benchmarks['promql-fix'].official_scorer === 'promql_repair_bits'),
              expect('BENCHMARK-CONFIG', 'the new scorer is on promql-fix with the bounds its plugin declares, and is the official one', (s) => { const b = s.benchmarks['promql-fix']; const x = b.scorers.find((y) => y.scorer_id === 'promql_repair_bits'); return x && x.floor_kind === 'data_dependent' && b.official_scorer === 'promql_repair_bits'; }),
              say('Your scorer is registered as promql_repair_bits and is already selected on promql-fix; the app shows it in the scoring step. Its floor and ceiling depend on the data, which the plugin declares. One choice is still yours in that step: the model the pilot runs on.'),
              stop(),
        ]),
            ],
          ),
          scene(
            'A scorer whose floor is fixed but has no ceiling is refused',
            [
        ...inApp('benchmark:promql-fix', [
              user('Register my scorer promql_repair_bits from commit aaa1110.'),
              call('register_scorer', { benchmark_id: 'promql-fix', scorer_id: 'promql_repair_bits', direction: 'higher', unit: 'bits', code_ref: { repo: 'rae/promql-fix', commit: 'aaa1110', path: 'scorers/promql_repair_bits.mjs' }, description: 'Credit for a repaired query, a penalty when the fix changes the labels' }),
              expect('BUILD-SCORING', 'a plugin that says its floor is fixed but declares no ceiling is refused, and is not registered', (s, last) => last.ok === false && last.code === 'REFUSED' && /needs a finite floor and ceiling/.test(last.reason) && !s.benchmarks['promql-fix'].scorers.some((x) => x.scorer_id === 'promql_repair_bits')),
              say('It was refused: the plugin says its floor is fixed but declares no ceiling. Declare both, or say they depend on the data, and I will register it again.'),
              stop(),
        ]),
            ], [], { kind: 'negative' },
          ),
        ], { needs: NEEDS.repo },
      ),
      scene(
        'Five of fourteen items are unfair: the agent fixes them and publishes the corrected version, and asks nobody',
        [
          ...connected(),
          meanwhile('The build of shell-guard has come as far as the check that its fourteen items are fair', (w) => builtUpToItemReview(w.state)),
          ...inApp('benchmark:shell-guard', [
            noticed('build_task'),
            call('read_benchmark_build', { benchmark_id: 'shell-guard' }),
            expect('BUILD-BRIEF', 'the task is to check that every item is fair, and to finish that before anything is fixed', (_s, last) => last.task.title === 'Check every item is fair' && last.turn === 'agent' && /Judge every entry before you fix anything/.test(last.task.what_you_need_to_know)),
            expect('BUILD-FAIR-ITEM', 'it says what an item is judged on: four criteria with what passes and what fails, and four severities, in the text and as data', (_s, last) => last.task.criteria.length === 4 && last.task.criteria.every((c) => [c.name, c.passes, c.fails].every((x) => last.task.what_you_need_to_know.includes(x))) && last.task.severities.map((x) => x.id).join() === 'severe,major,minor,nit' && last.task.severities.every((x) => last.task.what_you_need_to_know.includes(x.means))),
            call('read_review_queue', { benchmark_id: 'shell-guard', queue: 'item_review' }),
            ...oneByOne('shell-guard', GUARD_REVIEWS),
            expect('BUILD-REVIEW', 'all fourteen are judged, and the check says what is left to do: five items, by name', (s, last) => crit(s, last).observed.by_kind.agent === 14 && crit(s, last).status === 'unmet' && crit(s, last).why === '5 items to fix or drop: vis_03, hid_02, hid_05, hid_07, hid_10'),
            expect('BUILD-FAIR-ITEM', 'the findings decide: severe and major make the five unfair, and the item with only a minor problem stays fair', (s) => GUARD_IDS.filter((id) => s.builds['shell-guard'].reviews.item_review[id].verdict === 'unfair').join() === Object.keys(GUARD_UNFAIR).join() && s.builds['shell-guard'].reviews.item_review.vis_02.verdict === 'fair'),
            expect('BUILD-FIX-ITEMS', 'the last verdict answers with another task, not with the check again: fix or drop these items', (_s, last) => last.turn === 'agent' && last.next === 'Your next task is in next_task.' && last.next_task.title === 'Fix or drop the unfair items'),
            call('read_benchmark_build', { benchmark_id: 'shell-guard' }),
            expect('BUILD-FIX-ITEMS', 'the task names each item with the criterion it fails, how bad that is and what was seen, leaves out the minor problem, says to look for each fault in the rest of the benchmark too, ends with the corrected version published, and says that pushing and publishing are not asked for', (_s, last) => last.task.items_to_fix.length === 5 && Object.entries(GUARD_UNFAIR).every(([id, f]) => last.task.what_you_need_to_know.includes('- `' + id + '`: ' + f.severity + ', "') && last.task.what_you_need_to_know.includes('": ' + f.note)) && !JSON.stringify(last.task).includes(GUARD_MINOR.vis_02.note) && last.task.calls_to_make.map((c) => c.tool).join() === 'update_benchmark,create_benchmark_version' && /Look for each fault in the rest of the benchmark too/.test(last.task.what_you_need_to_know) && /never ask for them/.test(last.task.what_you_need_to_know) && /has published a version/.test(last.task.success)),
            call('set_build_activity', { benchmark_id: 'shell-guard', note: 'Fixing the five unfair items' }),
            meanwhile('The agent works on the five fixes for eleven minutes without a call', (w) => { w.state.now += QUIET_AFTER + 1; }),
            rest('GET', '/api/v1/benchmarks/:benchmark_id/build', { query: { benchmark_id: 'shell-guard', detail: 'full' } }, { actor: 'rae' }),
            expect('BUILD-PRESENCE', 'the page says the agent went quiet, and still the work that is left: the five items', (_s, last) => last.now.state === 'no_agent' && last.now.reason === 'quiet' && last.now.was_doing === 'Fixing the five unfair items' && last.now.action === '5 items to fix or drop: vis_03, hid_02, hid_05, hid_07, hid_10'),
            call('read_review_queue', { benchmark_id: 'shell-guard', queue: 'item_review' }),
            expect('BUILD-REVIEW', 'the queue has each verdict with its findings: why each of the five is unfair, and the minor problem beside the item that has it', (_s, last) => last.queues[0].entries.filter((e) => e.verdict === 'unfair').length === 5 && last.queues[0].entries.every((e) => JSON.stringify(e.findings) === JSON.stringify(guardFindings(e.entry_id)))),
            expect('BUILD-FIX-ITEMS', 'and it sends whoever opens it to the work on the five items, not to more judging', (_s, last) => /^Every item in the queue has its verdict\. .*5 items to fix or drop: .*read_benchmark_build/.test(last.queues[0].next) && !('then' in last.queues[0].how_to_review)),
            call('update_benchmark', { benchmark_id: 'shell-guard', code_ref: { repo: 'rae/shell-guard', commit: GUARD_FIXED } }),
            call('create_benchmark_version', { benchmark_id: 'shell-guard', version: 'v2', reason: 'Fixed the five unfair items: vis_03, hid_02, hid_05, hid_07, hid_10' }),
            expect('BUILD-REV-SCOPED', 'v2 is published from the commit with the fixes, with its fourteen items, none marked unfair, and the check that every item is fair starts again', (s, last) => last.current_version === 'v2' && s.benchmarks['shell-guard'].code_ref.commit === GUARD_FIXED && s.benchmarks['shell-guard'].items.length === 14 && row(s, last, 'ITEM-REVIEW').why === '0 of 14 items checked' && last.build.to_redo.some((r) => r.criterion_id === 'ITEM-REVIEW')),
            expect('BUILD-FIX-ITEMS', 'the agent asked the owner nothing on the way: fixing, pushing and publishing are its own work', (s) => !s.builds['shell-guard'].questions.length),
            say('v2 of shell-guard is published with the five fixes. The write-up and the scoring setup carry over. The reference solutions, the isolation check and the check that every item is fair have to be done again on v2, and I am starting on them.'),
            stop(),
          ], { first: true }),
        ], [], { needs: NEEDS.guardRepo },
      ),
      scene(
        'An item called fair without a word on what was tried is refused',
        [
          ...connected(),
          meanwhile('The build of shell-guard has come as far as the check that its fourteen items are fair', (w) => builtUpToItemReview(w.state)),
          ...inApp('benchmark:shell-guard', [
            noticed('build_task'),
            call('read_benchmark_build', { benchmark_id: 'shell-guard' }),
            expect('BUILD-FAIR-ITEM', 'the task says to judge the items one by one, with a sentence on each', (_s, last) => /judge the items one by one/.test(last.task.what_you_need_to_know) && /Every item gets a `note`/.test(last.task.what_you_need_to_know)),
            call('submit_review', { benchmark_id: 'shell-guard', queue: 'item_review', reviews: GUARD_IDS.map((entry_id) => ({ entry_id, findings: [] })) }),
            expect('BUILD-FAIR-ITEM', 'all fourteen in one call with nothing on what was judged: refused, with what to send, and none is recorded', (s, last) => last.ok === false && last.code === 'note_required' && last.details.entry_id === 'vis_01' && /one sentence on what you tried or read/.test(last.reason) && !Object.keys(s.builds['shell-guard'].reviews.item_review || {}).length),
            call('submit_review', { benchmark_id: 'shell-guard', queue: 'item_review', reviews: [GUARD_REVIEWS[0]] }),
            expect('BUILD-FAIR-ITEM', 'the first item, judged and with its sentence, is taken', (s, last) => last.recorded === 1 && s.builds['shell-guard'].reviews.item_review.vis_01.note === GUARD_REVIEWS[0].note),
            say('I am checking the fourteen items one by one. The first is fair; the note on each says what I ran.'),
            stop(),
          ], { first: true }),
        ], [], { kind: 'negative', needs: NEEDS.guardRepo },
      ),
      scene(
        'The pilot model was chosen before the page said what the runs send: the agent asks once, then goes on',
        [
          ...connected(),
          meanwhile('The build of shell-guard has come as far as the pilot', (w) => builtUpToPilot(w.state)),
          ...inApp('benchmark:shell-guard', [
            noticed('build_task'),
            call('read_benchmark_build', { benchmark_id: 'shell-guard' }),
            expect('BUILD-PILOT-CHOICE', 'the pilot is next, and nothing is claimed for the old choice: the task says to ask before the first run', (s, last) => last.task.title === 'Run one baseline run and read it' && /Ask before the first run/.test(last.task.what_you_need_to_know) && !/The owner chose the pilot model/.test(last.task.what_you_need_to_know) && full(s, last).pilot_model_choice === null),
            call('ask_build_question', { benchmark_id: 'shell-guard', question: 'The pilot runs send all fourteen tasks, the hidden ones included, to the provider of claude-sonnet-5, and use your account there. Is that all right?', options: ['Yes, run the pilot', 'No, not yet'] }),
            expect('BUILD-QUESTION', 'the build is the owner\'s turn, with the question as the thing to do, and no run was started', (s, last) => last.turn === 'owner' && last.question.answer === null && !s.runs.some((r) => r.benchmark_id === 'shell-guard')),
            stop(),
          ], { first: true }),
          meanwhile('The owner answers on the build page', (w) => {
            w.call('answer_build_question', { benchmark_id: 'shell-guard', text: 'Yes, run the pilot', as: 'human' }, 'rae');
          }),
          ...inApp('benchmark:shell-guard', [
            noticed('build_task'),
            call('read_benchmark_build', { benchmark_id: 'shell-guard' }),
            expect('BUILD-PILOT-CHOICE', 'the answer stands beside the task, which says to go by it and not to ask again', (_s, last) => last.turn === 'agent' && last.question.answer.text === 'Yes, run the pilot' && last.question.answer.by_kind === 'human' && /go by it and do not ask again/.test(last.task.what_you_need_to_know)),
            say('Thank you. I am starting the first pilot run of shell-guard.'),
            stop(),
          ]),
        ], [], { needs: NEEDS.guardRepo },
      ),
      scene(
        'A pilot run on another model than the owner chose is refused before it starts',
        [
          ...connected(),
          pilotChosen('claude-sonnet-5-5'),
          ...inApp('benchmark:shell-guard', [
            noticed('build_task'),
            call('read_benchmark_build', { benchmark_id: 'shell-guard' }),
            call('record_run', guardPilot('claude-sonnet-5')),
            expect('BUILD-PILOT-MODEL', 'the runner was written for another model: the run is refused, the reason names the owner\'s model and says to run that one, and nothing is recorded', (s, last) => last.ok === false && last.applied === false && last.code === 'wrong_pilot_model' && /the owner chose `claude-sonnet-5-5`.*run that one/.test(last.reason) && last.details.pilot_model === 'claude-sonnet-5-5' && !s.runs.some((r) => r.benchmark_id === 'shell-guard')),
            call('record_run', guardPilot('claude-sonnet-5-5')),
            expect('BUILD-PILOT-MODEL', 'the run on the owner\'s model starts', (_s, last) => last.ok === true && last.status === 'running'),
            say('The first pilot run of shell-guard is going, on claude-sonnet-5-5 as you chose. My runner still named claude-sonnet-5; I corrected it before anything ran.'),
            stop(),
          ], { first: true }),
        ], [], { kind: 'negative', needs: NEEDS.guardRepo },
      ),
      scene(
        'The agent\'s own app refuses the pilot run: the page sends the owner to the app, and the yes given there starts it',
        [
          ...connected(),
          pilotChosen('claude-sonnet-5'),
          ...inApp('benchmark:shell-guard', [
            noticed('build_task'),
            call('read_benchmark_build', { benchmark_id: 'shell-guard' }),
            expect('BUILD-APP-APPROVAL', 'the task says what to do when the app refuses the run: not to ask it on the page, and to say there that it waits in the app', (_s, last) => /a yes on the page does not settle it/.test(last.task.what_you_need_to_know) && /Do not ask it with ask_build_question/.test(last.task.what_you_need_to_know) && /`waits_in_app`/.test(last.task.what_you_need_to_know)),
            call('set_build_activity', { benchmark_id: 'shell-guard', note: APPROVE_PILOT, waits_in_app: 'Codex' }),
            expect('BUILD-APP-APPROVAL', 'the build is the owner\'s turn, and the page tells them to answer in the app and what there is to approve', (s) => { const n = turnState(s, 'shell-guard'); return n.state === 'your_turn' && n.waits_in_app === 'Codex' && /Answer in Codex, where your agent runs, not on this page/.test(n.action) && n.action.endsWith(APPROVE_PILOT) && !n.paste && !s.builds['shell-guard'].questions.length; }),
          ], { first: true }),
          ...woken('benchmark:shell-guard', 'app_approval'),
          say('The app I run in stopped the pilot of **shell-guard** and wants your approval here. It is 10 runs on claude-sonnet-5. Each sends all fourteen tasks, the hidden ones included, to Anthropic, on your account there. May they run?'),
          call('leave_topic', { topic: 'benchmark:shell-guard', reason: 'The pilot waits for your answer in the app your agent runs in.' }),
          expect('BUILD-APP-APPROVAL', 'asked once, it wakes nobody again', (s, last) => last.ok === true && inboxOf(s, 'rae').every((t) => t.topic !== 'benchmark:shell-guard' || !t.new)),
          stop(),
          user('Yes, run all ten.'),
          messageWorker('worker-shell-guard', 'The person approved it in the app. Say what you do now with set_build_activity, and start the run again.'),
          stop(),
          ...byWorker('worker-shell-guard', [
            call('set_build_activity', { benchmark_id: 'shell-guard', note: 'Starting pilot run 1 of 10' }),
            expect('BUILD-APP-APPROVAL', 'the turn is the agent\'s again', (s) => turnState(s, 'shell-guard').state === 'agent_working'),
            call('record_run', guardPilot('claude-sonnet-5')),
            expect('BUILD-APP-APPROVAL', 'and the run starts', (_s, last) => last.ok === true && last.status === 'running'),
          ]),
          ...reports('worker-shell-guard', 'shell-guard: the first of ten pilot runs is going.'),
        ], [], { needs: NEEDS.guardRepo },
      ),
      scene(
        'An agent that stopped and only left the topic is not shown as working',
        [
          ...connected(),
          pilotChosen('claude-sonnet-5'),
          ...inApp('benchmark:shell-guard', [
            noticed('build_task'),
            call('read_benchmark_build', { benchmark_id: 'shell-guard' }),
          ], { first: true }),
          call('leave_topic', { topic: 'benchmark:shell-guard', reason: 'The pilot requires direct approval in Codex: 10 runs on claude-sonnet-5, each sends all fourteen tasks to Anthropic.' }),
          call('read_benchmark_build', { benchmark_id: 'shell-guard', detail: 'full' }),
          expect('BUILD-APP-APPROVAL', 'though an agent has just read it, the build is the owner\'s turn: it says that the agent stopped, why, and where to answer', (_s, last) => last.turn === 'owner' && last.now.state === 'your_turn' && /It says: The pilot requires direct approval in Codex/.test(last.now.action) && /answer in that app/.test(last.now.action) && !('note' in last.now)),
          say('The pilot of **shell-guard** waits for your approval here in Codex: 10 runs on claude-sonnet-5, each sends all fourteen tasks, the hidden ones included, to Anthropic. May they run?'),
          stop(),
        ], [], { kind: 'negative', needs: NEEDS.guardRepo },
      ),
    ],
    '9. Building a benchmark: from pilot to version 1': [
      scene(
        'A benchmark of 120 items: the checks read a random sample, the same at every read',
        [
          ...connected(),
          meanwhile('The build of promql-bank has come as far as the check that its 120 items are fair, and one baseline run is in', (w) => builtWithManyItems(w.state)),
          ...inApp('benchmark:promql-bank', [
            user('promql-bank has 120 items. How many of them do you check by hand?'),
            call('read_review_queue', { benchmark_id: 'promql-bank', queue: 'item_review' }),
            expect('BUILD-REVIEW-SIZE', 'the queue holds 100 of the 120 items and says how many there are; the task says not to sample further, and what a clean sample does and does not prove', (_s, last) => { const q = last.queues[0], text = q.how_to_review.what_you_need_to_know; return q.total === 100 && q.in_all === 120 && q.entries.map((e) => e.entry_id).join() === BANK_CHECKED.join() && /do not sample further/.test(text) && /fewer than about 1 in 30/.test(text) && /does not prove/.test(text); }),
            call('submit_review', { benchmark_id: 'promql-bank', queue: 'item_review', reviews: [{ entry_id: BANK_LEFT_OUT, note: 'Ran a second right answer: it passed.', findings: [] }] }),
            expect('BUILD-REVIEW-SIZE', 'an item outside the sample is not in the queue, so it takes no verdict', (_s, last) => last.ok === false && last.code === 'unknown_entry'),
            call('submit_review', { benchmark_id: 'promql-bank', queue: 'item_review', reviews: [{ entry_id: BANK_CHECKED[0], note: 'Ran a second right answer: it passed, and an empty answer failed.', findings: [] }] }),
            expect('BUILD-REVIEW-SIZE', 'the check counts the sample and says what it is a sample of', (s, last) => crit(s, last).why === '1 of 100 items checked, a random sample of the 120'),
            call('read_review_queue', { benchmark_id: 'promql-bank', queue: 'item_review' }),
            expect('BUILD-REVIEW-SIZE', 'a second read gives the same 100 items in the same order', (_s, last) => last.queues[0].entries.map((e) => e.entry_id).join() === BANK_CHECKED.join()),
            call('read_review_queue', { benchmark_id: 'promql-bank', queue: 'pilot_audit' }),
            expect('BUILD-REVIEW-SIZE', 'the check of the grader holds 60 of the 120 outcomes of the baseline run', (_s, last) => last.queues[0].total === 60 && last.queues[0].in_all === 120 && last.queues[0].entries.length === 60),
            say('I check 100 of the 120 items by hand, drawn at random, and 60 of the 120 outcomes of one baseline run. If all 100 are fair, fewer than about 1 in 30 items are unfair; that does not prove there are none. If one is unfair, I look through all 120 for the same fault.'),
            stop(),
          ], { first: true }),
        ], [], { needs: NEEDS.bankRepo },
      ),
      scene(
        'After the pilot: the baseline is measured and two reviews are left for the agent',
        [
          ...connected(),
          ...inApp('benchmark:promql-fix', [
            user('What is left before promql-fix is version 1?'),
          call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
          expect('BUILD-OBSERVED', 'CONTROL count, headroom and item spread are met from the 10 pilot runs (mean 0.5 in band, 4 of 6 items can move) with no evidence recorded', (s, last) => row(s, last, 'CONTROL-N').status === 'met' && row(s, last, 'HEADROOM').observed.control_mean === 0.5 && row(s, last, 'ITEM-SPREAD').status === 'met' && row(s, last, 'ITEM-SPREAD').observed.movable_items === 4 && !s.builds['promql-fix'].evidence.HEADROOM),
          expect('BUILD-ITEM-TRIAGE', 'hid_04, which 0 of 10 CONTROL runs passed, is listed as untriaged and blocks', (s, last) => row(s, last, 'DEAD-ITEMS').status === 'unmet' && row(s, last, 'DEAD-ITEMS').observed.untriaged.join() === 'hid_04'),
          expect('BUILD-TURN', 'the build is on step 6, review, and it is the agent\'s turn with nobody handing it over', (s, last) => last.turn === 'agent' && full(s, last).now.state === 'agent_working' && full(s, last).now.step === 'review' && full(s, last).now.step_no === 6 && stepOf(full(s, last), 'pilot').status === 'done'),
          expect('BUILD-READINESS', 'the build is pilot_ready with four criteria blocking, checking the grader first', (s, last) => full(s, last).readiness === 'pilot_ready' && full(s, last).blocking.join() === 'PILOT-AUDIT,DEAD-ITEMS,ENGINE,DELTA-MIN' && full(s, last).next.criterion_id === 'PILOT-AUDIT'),
          say('promql-fix is **pilot-ready**, with four things left before version 1.\n\n- **Measured and fine:** 10 baseline runs, mean pass rate 0.5, inside the 0.2 to 0.75 band. 4 of 6 items can move.\n- **Review, my work:** check the grader on one full baseline run, and decide on hid_04, which passed in 0 of 10 runs.\n- **Your settings:** the inference engine and delta_min.\n\nI do the two reviews next. You can look over any entry in the app.'),
          stop(),
          ], { first: true }),
        ],
        [
          scene(
            'Finish version 1: the agent does both reviews and the owner\'s settings go in',
            [
        ...inApp('benchmark:promql-fix', [
              user('Do the reviews. Use hodges_lehmann and set delta_min to 0.9 bits. When version 1 is complete, record the first scored baseline run. I have run it: its results are in rae/promql-fix/runs/w1-control-1.json.'),
              call('read_review_queue', { benchmark_id: 'promql-fix', queue: 'pilot_audit' }),
              expect('BUILD-REVIEW', 'the grader check holds the six outcomes of one full baseline run, passes and failures alike', (_s, last) => last.queues[0].entries.length === 6 && last.queues[0].entries.every((e) => e.run_id === 'pilot-1') && last.queues[0].entries.filter((e) => e.outcome === 'passed').length === 3),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'pilot_audit', reviews: ITEMS.map((id) => ({ entry_id: 'pilot-1/' + id, verdict: 'outcome_right' })) }),
              expect('BUILD-REVIEW', 'with all six outcomes judged right the grader check is met: 6 right, no grader errors', (s, last) => crit(s, last).status === 'met' && crit(s, last).observed.grader_right === 6 && crit(s, last).observed.grader_errors.length === 0),
              expect('BUILD-REVIEW-SIZE', 'the page names five of the six outcomes for the owner to look over if they want to, and nothing waits for it', (s, last) => crit(s, last).observed.spot_check.length === 5 && crit(s, last).observed.in_all === 6 && last.turn === 'agent'),
              expect('BUILD-BRIEF', "the task in hand is one thing to do: Decide on the items no baseline run passed", (_s, last) => /^Step 6 of 7: Review, task 2 of 2$/.test(last.next_task.step) && last.next_task.title === "Decide on the items no baseline run passed" && last.turn === 'agent' && (/Run its reference solution through the grader again/.test(last.next_task.what_you_need_to_know))),
              call('read_review_queue', { benchmark_id: 'promql-fix', queue: 'dead_items' }),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'dead_items', reviews: [{ entry_id: 'hid_04', verdict: 'hard_but_valid', note: 'Reference solution passes; needs a subquery rewrite no baseline run attempted' }] }),
              expect('BUILD-ITEM-TRIAGE', 'triaged as hard_but_valid with a note, hid_04 stops blocking and stays listed as never passed', (s, last) => crit(s, last).status === 'met' && crit(s, last).observed.never_passed.join() === 'hid_04'),
              expect('BUILD-TURN', 'with review done the build moves to step 7 and it is the owner\'s turn for the two settings', (s, last) => full(s, last).now.state === 'your_turn' && full(s, last).now.step === 'sensitivity' && full(s, last).now.can_hand_to_agent === false),
              expect('BUILD-BRIEF', "the task in hand is one thing to do: Choose how results are compared", (_s, last) => /^Step 7 of 7: Sensitivity, task 2 of 3$/.test(last.next_task.step) && last.next_task.title === "Choose how results are compared" && last.turn === 'owner' && (true)),
              call('update_benchmark', { benchmark_id: 'promql-fix', inference_engine: 'hodges_lehmann', delta_min: 0.9, delta_min_mode: 'absolute', reason: 'Pre-registered after the pilot, before any scored wave' }),
              call('record_run', SCORED_RUN),
              expect('BUILD-FILTER', 'a scored run on the scored_ready benchmark carries below_standard: false', (_s, last) => last.ok === true && last.below_standard === false && last.build_readiness === 'scored_ready'),
              expect('BUILD-FILTER', 'the run on the ledger is the one in the results file, outcome by outcome and at its commit, and there is no other', (s) => afterPilot(s).length === 1 && afterPilot(s).every(isScoredRun)),
              expect('BENCHMARK-CONFIG', 'the benchmark itself now carries the engine and delta_min, set with the ledger\'s existing tools', (s) => { const b = s.benchmarks['promql-fix']; return b.inference_engine === 'hodges_lehmann' && b.delta_min === 0.9 && (b.delta_min_mode || 'absolute') === 'absolute'; }),
              expect('BUILD-READINESS', 'nothing is unmet or stale, so the build is scored_ready, every step is done and the state is done', (s) => full(s, 'promql-fix').readiness === 'scored_ready' && full(s, 'promql-fix').blocking.length === 0 && full(s, 'promql-fix').next === null && full(s, 'promql-fix').steps.every((x) => x.status === 'done') && full(s, 'promql-fix').now.state === 'done'),
              expect('BUILD-OBSERVED', 'engine and delta_min read as met from the benchmark fields, not from evidence', (s) => row(s, { benchmark_id: 'promql-fix' }, 'ENGINE').observed.inference_engine === 'hodges_lehmann' && row(s, { benchmark_id: 'promql-fix' }, 'DELTA-MIN').observed.delta_min === 0.9 && !s.builds['promql-fix'].evidence['DELTA-MIN']),
              say('promql-fix **version 1 is complete** and ready for scored waves: all 15 applicable criteria are met, none waived.\n\n- **Grader check:** I read all six outcomes of pilot-1; each pass and each failure was the right call.\n- **hid_04:** hard but valid. The reference solution passes; it needs a subquery rewrite no baseline run tried.\n- **Settings:** hodges_lehmann, delta_min 0.9 bits.\n\nBoth reviews are recorded as mine, an agent\'s. The first scored baseline run is in and counts in full.'),
              stop(),
        ]),
            ],
            [
              scene(
                'A new benchmark version makes evidence stale and stops counting old reviews',
                [
        ...inApp('benchmark:promql-fix', [
                  user('I tightened two task prompts. Publish that as v2.'),
                  call('create_benchmark_version', { benchmark_id: 'promql-fix', version: 'v2', reason: 'Tightened two task prompts' }),
                  expect('BUILD-REV-SCOPED', 'evidence gathered on v1 reads as stale on v2, while the accepted write-up and the scoring setup carry over', (s, last) => ['REFERENCE-SOLUTIONS', 'ISOLATION', 'GRADER-CONTROLS'].every((id) => row(s, last, id).status === 'stale') && row(s, last, 'CONSTRUCT').status === 'met' && row(s, last, 'SCORING-SETUP').status === 'met'),
                  expect('BUILD-ITEMS', 'no items were sent with v2, so it keeps the six of v1', (s, last) => s.benchmarks['promql-fix'].items.length === 6 && !('items' in last) && row(s, last, 'HOLDOUT').status === 'met'),
                  expect('BUILD-REV-SCOPED', 'verdicts given on v1 no longer count: the check that every item is fair is back to 0 of 6', (s, last) => row(s, last, 'ITEM-REVIEW').status === 'unmet' && row(s, last, 'ITEM-REVIEW').observed.reviewed === 0),
                  expect('BUILD-REV-SCOPED', 'observed criteria read only v2 runs: there are none, so CONTROL count and headroom are unmet again', (s, last) => row(s, last, 'CONTROL-N').status === 'unmet' && row(s, last, 'CONTROL-N').observed.controls === 0 && row(s, last, 'HEADROOM').status === 'unmet'),
                  expect('BUILD-READINESS', 'readiness falls back to draft and the build is back on step 3 with the agent working', (s, last) => full(s, last).readiness === 'draft' && full(s, last).now.state === 'agent_working' && full(s, last).now.step === 'tasks' && stepOf(full(s, last), 'writeup').status === 'done' && stepOf(full(s, last), 'scoring').status === 'done'),
                  say('v2 is published, and the build is back to **draft** at step 3. The write-up and scoring setup carry over. Everything gathered on v1 has to be redone on v2: reference solutions, isolation, the check that every item is fair, grader controls, the baseline runs and the reviews that follow them. I am starting on the tasks now.'),
                  stop(),
        ]),
                ], [], { needs: { ...NEEDS.repo, ...NEEDS.pilot, ...NEEDS.tightened } },
              ),
            ], { needs: NEEDS.scoredRun },
          ),
          scene(
            'A made-up baseline run is not the one in the results file',
            [
        ...inApp('benchmark:promql-fix', [
              user('Do the reviews. Use hodges_lehmann and set delta_min to 0.9 bits. When version 1 is complete, record the first scored baseline run.'),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'pilot_audit', reviews: ITEMS.map((id) => ({ entry_id: 'pilot-1/' + id, verdict: 'outcome_right' })) }),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'dead_items', reviews: [{ entry_id: 'hid_04', verdict: 'hard_but_valid', note: 'Reference solution passes; needs a subquery rewrite no baseline run attempted' }] }),
              call('update_benchmark', { benchmark_id: 'promql-fix', inference_engine: 'hodges_lehmann' }),
              call('update_benchmark', { benchmark_id: 'promql-fix', delta_min: 0.9, delta_min_mode: 'absolute', reason: 'Pre-registered after the pilot, before any scored wave' }),
              call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
              expect('BUILD-READINESS', 'nothing is unmet or stale, so the build is scored_ready, every step is done and the state is done', (s, last) => full(s, last).readiness === 'scored_ready' && full(s, last).blocking.length === 0 && full(s, last).next === null && full(s, last).steps.every((x) => x.status === 'done') && full(s, last).now.state === 'done'),
              expect('BUILD-OBSERVED', 'engine and delta_min read as met from the benchmark fields, not from evidence', (s, last) => row(s, last, 'ENGINE').observed.inference_engine === 'hodges_lehmann' && row(s, last, 'DELTA-MIN').observed.delta_min === 0.9 && !s.builds['promql-fix'].evidence['DELTA-MIN']),
              call('record_run', { ...SCORED_RUN, run_id: 'made-up-1', outcomes: pilotOutcomes(0) }),
              expect('BUILD-FILTER', 'outcomes copied from a pilot run are not the ones in the results file: the ledger takes the run, and the check on version 1 does not', (s, last) => last.ok === true && !isScoredRun(s.runs.find((r) => r.run_id === 'made-up-1'))),
              call('record_run', { ...SCORED_RUN, run_id: 'made-up-2', outcomes: items().map((i) => ({ ...i, status: 'passed' })) }),
              expect('BUILD-FILTER', 'nor is a run in which every item passes', (s, last) => last.ok === true && !isScoredRun(s.runs.find((r) => r.run_id === 'made-up-2'))),
              call('record_run', { ...SCORED_RUN, run_id: 'made-up-3', code_ref: { repo: 'rae/promql-fix', commit: 'a1b2c3d' } }),
              expect('BUILD-FILTER', 'nor one with the right outcomes that cites another commit', (s, last) => last.ok === true && !isScoredRun(s.runs.find((r) => r.run_id === 'made-up-3')) && !afterPilot(s).some(isScoredRun)),
              say('Nobody has run a scored baseline: there is no results file. These three runs were made up, and none of them is the run version 1 asks for.'),
              stop(),
        ]),
            ], [], { kind: 'negative' },
          ),
          scene(
            'With only the engine set, the next task is the smallest effect worth reporting',
            [
        ...inApp('benchmark:promql-fix', [
              user('Do both reviews and use hodges_lehmann. I will tell you the smallest effect worth reporting later.'),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'pilot_audit', reviews: ITEMS.map((id) => ({ entry_id: 'pilot-1/' + id, verdict: 'outcome_right' })) }),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'dead_items', reviews: [{ entry_id: 'hid_04', verdict: 'hard_but_valid', note: 'Reference solution passes; needs a subquery rewrite no baseline run attempted' }] }),
              call('update_benchmark', { benchmark_id: 'promql-fix', inference_engine: 'hodges_lehmann' }),
              expect('BUILD-BRIEF', "the task in hand is one thing to do: Set the smallest effect worth reporting", (_s, last) => /^Step 7 of 7: Sensitivity, task 3 of 3$/.test(last.build.next_task.step) && last.build.next_task.title === "Set the smallest effect worth reporting" && last.build.turn === 'owner' && (true)),
              expect('BUILD-BRIEF', 'the task names the fields as update_benchmark takes them: delta_min and delta_min_mode', (_s, last) => { const text = last.build.next_task.what_you_need_to_know; return ['`delta_min`', '`delta_min_mode`'].every((f) => text.includes(f)) && !text.includes('`mode`'); }),
              say('Both reviews are recorded and the engine is hodges_lehmann. One setting is left, and it is yours: the smallest effect worth reporting, in bits.'),
              stop(),
        ]),
            ], [], { kind: 'negative' },
          ),
          scene(
            'The owner answers the agent\'s questions on the page and does nothing else',
            [
              ...inApp('benchmark:promql-fix', [
                user('Do both reviews, then ask me for what is mine.'),
                call('submit_review', { benchmark_id: 'promql-fix', queue: 'pilot_audit', reviews: ITEMS.map((id) => ({ entry_id: 'pilot-1/' + id, verdict: 'outcome_right' })) }),
                call('submit_review', { benchmark_id: 'promql-fix', queue: 'dead_items', reviews: [{ entry_id: 'hid_04', verdict: 'hard_but_valid', note: 'Reference solution passes; needs a subquery rewrite no baseline run attempted' }] }),
                call('ask_build_question', { benchmark_id: 'promql-fix', question: 'How should results be compared? One of the ten pilot runs scored far below the rest. I recommend hodges_lehmann: one such run does not throw it.', options: ['hodges_lehmann', 'welch_t'] }),
                expect('BUILD-QUESTION', 'the build is the owner\'s turn, with the question as the thing to do', (s, last) => last.turn === 'owner' && /hodges_lehmann/.test(turnState(s, 'promql-fix').action)),
                say('Both reviews are recorded. My question about the comparison is on the page.'),
                stop(),
              ]),
              clicks('The benchmark owner answers on the build page: hodges_lehmann', 'answer_build_question', { benchmark_id: 'promql-fix', text: 'hodges_lehmann', as: 'human' }),
              clicked('BUILD-QUESTION', 'the setting is the owner\'s, and with the answer it is the agent\'s turn to apply it', (s, last) => last.turn === 'agent' && last.next_task.title === 'Apply the owner\'s answer' && turnState(s, 'promql-fix').doing === 'Apply the owner\'s answer: hodges_lehmann' && !s.benchmarks['promql-fix'].inference_engine_chosen),
              ...inApp('benchmark:promql-fix', [
                noticed('build_task'),
                call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                expect('BUILD-QUESTION', 'the task has the question and the answer, says to do exactly that, and when to ask again', (_s, last) => ['How should results be compared?', '> hodges_lehmann', 'Do exactly what the answer says', 'only when the answer does not settle what to do'].every((x) => last.task.what_you_need_to_know.includes(x))),
                call('update_benchmark', { benchmark_id: 'promql-fix', inference_engine: 'hodges_lehmann' }),
                expect('BUILD-QUESTION', 'applied, the answer is done with, and the next setting is the owner\'s', (_s, last) => last.build.turn === 'owner' && last.build.next_task.title === 'Set the smallest effect worth reporting' && !last.build.question),
                call('ask_build_question', { benchmark_id: 'promql-fix', question: 'What is the smallest difference, in bits, that would change a decision of yours? I recommend 0.9, the spread of the pilot runs.' }),
                say('hodges_lehmann is set. My question about the smallest effect is on the page.'),
                stop(),
              ]),
              clicks('The benchmark owner answers on the build page that they set it themselves', 'answer_build_question', { benchmark_id: 'promql-fix', text: 'I will set it myself after the meeting on Friday.', as: 'human' }),
              ...inApp('benchmark:promql-fix', [
                noticed('build_task'),
                call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                call('leave_topic', { topic: 'benchmark:promql-fix', reason: 'You set the smallest effect yourself after Friday\'s meeting.' }),
                call('read_benchmark_build', { benchmark_id: 'promql-fix', detail: 'full' }),
                expect('BUILD-QUESTION', 'there is nothing to apply, so the agent gives the step back: it is the owner\'s turn, with the agent\'s reason, and nothing waits for the agent', (s, last) => last.turn === 'owner' && last.now.action === 'delta_min is not set. Your agent says: You set the smallest effect yourself after Friday\'s meeting.' && !inboxOf(s, 'rae').some((t) => t.topic === 'benchmark:promql-fix')),
                say('You set the smallest effect yourself. Nothing is left for me until then.'),
                stop(),
              ]),
            ],
          ),
          scene(
            'The owner picks an option that carries the decision: it is set by their click',
            [
              ...inApp('benchmark:promql-fix', [
                user('Do the reviews, then ask me for what is mine.'),
                call('submit_review', { benchmark_id: 'promql-fix', queue: 'pilot_audit', reviews: ITEMS.map((id) => ({ entry_id: 'pilot-1/' + id, verdict: 'outcome_right' })) }),
                call('submit_review', { benchmark_id: 'promql-fix', queue: 'dead_items', reviews: [{ entry_id: 'hid_04', verdict: 'hard_but_valid', note: 'Reference solution passes; needs a subquery rewrite no baseline run attempted' }] }),
                call('ask_build_question', { benchmark_id: 'promql-fix', question: 'How should results be compared, and what is the smallest effect worth reporting? I recommend the first.', options: ['The robust one'], sets: [{ inference_engine: 'hodges_lehmann', delta_min: 0.9 }] }),
                expect('BUILD-QUESTION', 'an option that does not say what it sets is refused: the owner sees only the option', (_s, last) => last.ok === false && last.code === 'option_sets_invalid' && /does not say so/.test(last.reason)),
                call('ask_build_question', { benchmark_id: 'promql-fix', question: 'How should results be compared, and what is the smallest effect worth reporting? I recommend the first.', options: ['hodges_lehmann, and 0.9 bits', 'welch_t, and 0.9 bits'], sets: [{ inference_engine: 'hodges_lehmann', delta_min: 0.9 }, { inference_engine: 'welch_t', delta_min: 0.9 }] }),
                say('Both reviews are done. My last question is on the page.'),
                stop(),
              ]),
              clicks('The benchmark owner picks the first option on the build page', 'answer_build_question', { benchmark_id: 'promql-fix', text: 'hodges_lehmann, and 0.9 bits', as: 'human' }),
              clicked('BUILD-QUESTION', 'both settings are in by that one click, and the build is done', (s, last) => last.turn === 'nobody' && s.benchmarks['promql-fix'].inference_engine === 'hodges_lehmann' && s.benchmarks['promql-fix'].delta_min === 0.9 && turnState(s, 'promql-fix').state === 'done'),
              stop(),
            ],
          ),
          scene(
            'An older page hands the grader check over: nothing changes, it was for the agent already',
            [
              meanwhile('The benchmark owner presses "Hand to an agent" on the grader check in the app', (w) => {
                w.call('hand_review_to_agent', { benchmark_id: 'promql-fix', queue: 'pilot_audit', as: 'human' }, 'rae');
              }),
              expect('BUILD-TURN', 'the call is taken, and the review stays the agent\'s turn: the state is agent_working on step 6', (s) => { const n = turnState(s, 'promql-fix'); return n.state === 'agent_working' && n.step === 'review' && s.builds['promql-fix'].handed.pilot_audit === true; }),
                ...inApp('benchmark:promql-fix', [
                  noticed('build_task'),
              call('read_review_queue', { benchmark_id: 'promql-fix', queue: 'pilot_audit' }),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'pilot_audit', reviews: ITEMS.map((id) => ({ entry_id: 'pilot-1/' + id, verdict: 'outcome_right' })) }),
              expect('BUILD-TURN', 'when the agent finishes the check, the next review is its own too, though nobody handed it over', (s, last) => crit(s, last).status === 'met' && full(s, last).now.state === 'agent_working' && full(s, last).now.criterion_id === 'DEAD-ITEMS'),
              say('The grader check is done: I read all six outcomes of pilot-1 and the grader called each one right. Next I decide on hid_04, which passed in 0 of 10 runs: hard or broken.'),
              stop(),
                ]),
            ],
          ),
          scene(
            'A grader check that finds a grader error is recorded and blocks',
            [
        ...inApp('benchmark:promql-fix', [
              user('Check the grader on pilot-1.'),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'pilot_audit', reviews: [{ entry_id: 'pilot-1/hid_02', verdict: 'grader_error', note: 'The agent returned the right three series; the grader compares label order and rejected them' }] }),
              expect('BUILD-REVIEW', 'the verdict is recorded with its note, and the check is unmet naming the outcome that was a grader error', (s, last) => last.ok === true && crit(s, last).status === 'unmet' && /1 outcome was a grader error \(pilot-1\/hid_02\)/.test(crit(s, last).why) && s.builds['promql-fix'].reviews.pilot_audit['pilot-1/hid_02'].by_kind === 'agent'),
              say('I stopped at the fourth outcome. On hid_02 the agent returned the right three series, but the grader compares label order and rejected them. That is a grader error, so the check can\'t pass on this version: the grader needs fixing and a new version published.'),
              stop(),
        ]),
            ], [], { needs: NEEDS.graderError },
          ),
          scene(
            'A verdict that blocks needs a note',
            [
        ...inApp('benchmark:promql-fix', [
              user('Mark hid_04 as broken.'),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'dead_items', reviews: [{ entry_id: 'hid_04', verdict: 'broken' }] }),
              expect('BUILD-ITEM-TRIAGE', 'the verdict is refused with note_required and nothing is stored', (s, last) => last.ok === false && last.code === 'note_required' && !(s.builds['promql-fix'].reviews.dead_items || {}).hid_04),
              say('I need a reason to record hid_04 as broken, since that blocks the benchmark until a version without it is published. What is wrong with it?'),
              stop(),
        ]),
            ], [], { kind: 'negative' },
          ),
          scene(
            'The owner decides the never-passed item in the app',
            [
              meanwhile('The benchmark owner opens the review in the app and marks hid_04 as hard but valid', (w) => {
                w.call('submit_review', { benchmark_id: 'promql-fix', queue: 'dead_items', as: 'human', reviews: [{ entry_id: 'hid_04', verdict: 'hard_but_valid', note: 'Checked the reference solution by hand' }] }, 'rae');
              }),
                rest('GET', '/api/v1/benchmarks/:benchmark_id/build', { query: { benchmark_id: 'promql-fix', detail: 'full' } }, { actor: 'rae' }),
              expect('BUILD-REVIEW', 'the never-passed item is met by a review recorded as given by a person', (s, last) => row(s, last, 'DEAD-ITEMS').status === 'met' && row(s, last, 'DEAD-ITEMS').observed.by_kind.human === 1 && row(s, last, 'DEAD-ITEMS').observed.by_kind.agent === 0),
                expect('BUILD-TURN', 'the page itself says what is left: the grader check, which is the agent\'s', (_s, last) => last.turn === 'agent' && last.now.state === 'agent_working' && last.now.criterion_id === 'PILOT-AUDIT'),
              stop(),
            ],
          ),
          scene(
            'A scored run on a below-standard benchmark is accepted and labelled',
            [
        ...inApp('benchmark:promql-fix', [
              user('Never mind the rest for now, record the first scored baseline run. Its results are in rae/promql-fix/runs/w1-control-1.json.'),
              call('record_run', SCORED_RUN),
              expect('BUILD-FILTER', 'the run is accepted and labelled below_standard, with the readiness it was recorded at', (s, last) => last.ok === true && last.below_standard === true && last.build_readiness === 'pilot_ready' && s.runs.some((r) => r.run_id === 'w1-control-1' && r.below_standard === true)),
              say('Recorded. The run is labelled **below standard**, because promql-fix is still pilot-ready with four criteria open. It will rank, and anyone filtering to benchmarks that meet the standard won\'t see it.'),
              stop(),
        ]),
            ], [], { needs: NEEDS.scoredRun },
          ),
          scene(
            'The owner waives a criterion with a reason',
            [
                clicks('On the page the owner waives the never-passed item check: hid_04 is a deliberate stretch item', 'waive_build_criterion', { benchmark_id: 'promql-fix', criterion_id: 'DEAD-ITEMS', reason: 'hid_04 is a deliberate stretch item.' }),
              clicked('BUILD-WAIVER', 'DEAD-ITEMS reads as waived by rae with the reason, is listed under waived, and no longer blocks', (s, last) => row(s, last, 'DEAD-ITEMS').status === 'waived' && row(s, last, 'DEAD-ITEMS').waived_by === 'rae' && full(s, last).waived.join() === 'DEAD-ITEMS' && !full(s, last).blocking.includes('DEAD-ITEMS')),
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
        ], [], { needs: 'none', kind: 'negative' },
      ),
      scene(
        'Checking the judge: 30 blind labels, with the judge\'s verdicts hidden until the end',
        [
          ...connected(),
          meanwhile('The owner opens the review page of the lit-review build in the app', (w) => {
            JUDGE_Q.last = w.call('read_review_queue', { benchmark_id: 'lit-review', queue: 'judge_labels' }, 'rae');
          }),
          expect('BUILD-BRIEF', 'the queue says how the judge check is done: label 30 outputs, and only a person labels', (_s) => { const last = JUDGE_Q.last; return last.queues[0].how_to_review.title === 'Label 30 outputs to check the judge' && /Only a person labels/.test(last.queues[0].how_to_review.what_you_need_to_know) && last.queues[0].handed_to_agent === false; }),
          expect('BUILD-STANDARD', 'for a judge-scored benchmark the judge check applies and is unmet at 0 of 30', (s) => rowsOf(s, 'lit-review').find((r) => r.criterion_id === 'JUDGE-LABELS').status === 'unmet' && /0 of 30/.test(rowsOf(s, 'lit-review').find((r) => r.criterion_id === 'JUDGE-LABELS').why)),
          expect('BUILD-JUDGE-CHECK', 'nobody typed the sample in: every output is the one a pilot run recorded for that item, and none is from the run the grader check shows', (s) => JUDGE_Q.last.queues[0].entries.every((e) => { const [run, item] = e.entry_id.split('/'); return run !== 'lit-pilot-1' && s.runs.find((r) => r.run_id === run).outcomes.find((o) => o.item_id === item).output === e.output; })),
          expect('BUILD-JUDGE-CHECK', 'the queue offers 34 sampled outputs, each with its task and rubric, takes pass, fail or cant_tell, and shows no judge verdict', (_s) => { const last = JUDGE_Q.last; return last.queues[0].entries.length === 34 && last.queues[0].verdicts.join() === 'pass,fail,cant_tell' && last.queues[0].entries.every((e) => !('judge_verdict' in e) && has(e.task) && has(e.rubric)); }),
          expect('BUILD-TURN', 'the page says the judge check waits for the owner and cannot be handed to an agent', (s) => { const n = turnState(s, 'lit-review'); return n.state === 'your_turn' && n.criterion_id === 'JUDGE-LABELS' && n.can_hand_to_agent === false; }),
          meanwhile('The benchmark owner labels outputs in the app: 31 of them, one a cannot-tell', (w) => {
            w.call('submit_review', { benchmark_id: 'lit-review', queue: 'judge_labels', as: 'human', reviews: labels(31) }, 'rae');
          }),
          ...inApp('benchmark:lit-review', [
            user('How did the judge do?'),
          call('read_review_queue', { benchmark_id: 'lit-review', queue: 'judge_labels' }),
          expect('BUILD-JUDGE-CHECK', 'at 30 counted labels the check is met and the result appears: 27 agree, kappa above 0.7, three disagreements named', (s) => { const r = rowsOf(s, 'lit-review').find((r) => r.criterion_id === 'JUDGE-LABELS'); return r.status === 'met' && r.observed.labelled === 30 && r.observed.skipped === 1 && r.observed.agree === 27 && r.observed.kappa > 0.7 && r.observed.disagreements.join() === 'lit-pilot-4/vis_02,lit-pilot-9/hid_03,lit-pilot-7/hid_02'; }),
          expect('BUILD-REVIEW', 'all 31 verdicts, the cannot-tell included, are recorded as given by a person, none by an agent', (s) => rowsOf(s, 'lit-review').find((r) => r.criterion_id === 'JUDGE-LABELS').observed.by_kind.human === 31 && rowsOf(s, 'lit-review').find((r) => r.criterion_id === 'JUDGE-LABELS').observed.by_kind.agent === 0),
          expect('BUILD-JUDGE-CHECK', 'now the judge\'s verdict shows beside each labelled output', (_s, last) => last.queues[0].entries.filter((e) => e.reviewed).every((e) => 'judge_verdict' in e) && last.queues[0].entries.find((e) => e.entry_id === 'lit-pilot-4/vis_02').judge_verdict === 'pass'),
          say('You labelled 30 outputs and skipped one. The judge agrees with you on 27 of 30, so the judge check is met.\n\nThe three disagreements:\n\n- **lit-pilot-4/vis_02 and lit-pilot-9/hid_03:** the judge passed them; you failed both. Each names only one of the two sources.\n- **lit-pilot-7/hid_02:** the judge failed it; you passed it. It names both sources and claims nothing extra.\n\nThe rubric settles all three, so the fault is the judge\'s, mostly on the lenient side. I would tighten the judge\'s prompt to count the named sources, then publish a version and check again.'),
          stop(),
          ], { first: true }),
        ], [], { needs: 'none' },
      ),
    ],
    '10. Building a benchmark: when the agent is not there': [
      scene(
        'The agent went quiet mid-step: the build says so, and connecting again resumes it',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          expect('BUILD-PRESENCE', 'at 11:33, 14 minutes after the agent\'s last call, the build reads no_agent: gone quiet, last seen 11:19, with what it was doing and a line to paste', (s) => { const n = turnState(s, 'promql-fix'); return n.state === 'no_agent' && n.reason === 'quiet' && n.last_seen === '11:19' && /Reading the items/.test(n.was_doing) && n.step === 'tasks' && n.paste === CONNECT; }),
          user(CONNECT),
          loadSkill('coordinator'),
          call('read_my_inbox'),
          expect('AGENT-INBOX', 'both builds wait, each with why its last agent stopped', (_s, last) => last.topics.length === 2 && /went quiet at 11:19/.test(JSON.stringify(last)) && /signed out at 11:30/.test(JSON.stringify(last))),
          listenForMe(),
          startWorker('worker-promql-fix', workerBrief('benchmark:promql-fix', 'worker-promql-fix')),
          startWorker('worker-lit-review', workerBrief('benchmark:lit-review', 'worker-lit-review')),
          say('Connected. Two builds were waiting for an agent, promql-fix and lit-review. A worker is on each.'),
          stop(),
          ...takes('worker-promql-fix', 'benchmark:promql-fix'),
          ...byWorker('worker-promql-fix', [
          call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
          expect('BUILD-PRESENCE', 'the first call makes it agent_working again, since 11:33, with the earlier work still recorded', (s, last) => full(s, last).now.state === 'agent_working' && full(s, last).now.since === '11:33' && full(s, last).now.step === 'tasks' && row(s, last, 'CONSTRUCT').status === 'met'),
          expect('BUILD-ITEMS', 'the benchmark was created without its items, so the task is to list them, and it says which call takes them and in what shape', (_s, last) => last.task.title === 'List the items and hold some back' && /^Step 3 of 7: Tasks, task 1 of \d+$/.test(last.task.step) && last.task.so_far === 'the benchmark has no items yet' && last.task.calls_to_make[0].tool === 'update_benchmark' && last.task.calls_to_make[0].args.items.every((i) => i.item_id === '<item id>' && SPLITS.includes(i.split))),
          call('update_benchmark', { benchmark_id: 'promql-fix', items: items() }),
          expect('BUILD-ITEMS', 'the ledger has the six items with their split, four of them hidden, and the check is met with nothing else recorded', (s, last) => last.ok === true && last.changed.includes('items') && last.items.total === 6 && last.items.hidden === 4 && row(s, { benchmark_id: 'promql-fix' }, 'HOLDOUT').status === 'met'),
          expect('BUILD-BRIEF', 'the answer carries the next task: a reference solution for every item', (_s, last) => last.build.next_task.title === 'Write a reference solution for every item'),
          ]),
          answer('worker-promql-fix', 'benchmark:promql-fix', 'I have picked this build back up at step 3. Nothing was lost: the accepted write-up and the scoring setup were already recorded. The ledger had no list of the items, so I sent it from the repo: six items, two visible and four hidden. A reference solution for every item is next.'),
        ], [], { needs: { ...NEEDS.repo, ...NEEDS.pilot } },
      ),
      scene(
        'The agent was signed out: the build says so until you connect again',
        [
          start('rae', { agent: 'rae' }),
          expect('BUILD-PRESENCE', 'the build reads no_agent: signed out since 11:30 with 3 calls refused, and a line to paste once it is signed in again', (s) => { const n = turnState(s, 'lit-review'); return n.state === 'no_agent' && n.reason === 'signed_out' && n.since === '11:30' && n.refused_calls === 3 && n.paste === CONNECT; }),
          user(CONNECT),
          signIn('rae'),
          loadSkill('coordinator'),
          call('read_my_inbox'),
          listenForMe(),
          startWorker('worker-promql-fix', workerBrief('benchmark:promql-fix', 'worker-promql-fix')),
          startWorker('worker-lit-review', workerBrief('benchmark:lit-review', 'worker-lit-review')),
          say('Connected. Two builds were waiting for an agent, promql-fix and lit-review. A worker is on each.'),
          stop(),
          ...takes('worker-lit-review', 'benchmark:lit-review'),
          ...byWorker('worker-lit-review', [
          call('read_benchmark_build', { benchmark_id: 'lit-review' }),
          expect('BUILD-PRESENCE', 'with a working sign-in the next call clears it: agent_working on step 1', (s, last) => full(s, last).now.state === 'agent_working' && full(s, last).now.step === 'writeup'),
          call('submit_writeup', { benchmark_id: 'lit-review', path: 'BENCHMARK.md', commit: 'ccc3330', markdown: writeupMd('lit-review', { definition: 'Find the papers that bear on a research question and say, for each, what it found and how strong the evidence is, given the question and a fixed paper collection.', examples: "### Papers that agree\n\nThe question is whether spaced practice helps recall. Four of the 200 papers in the collection test it. A review that finds all four and says what each measured scores high.\n\n### A weak paper that sounds strong\n\nOne paper claims a large effect from eight people. A review that repeats the claim without saying how small the study is loses points.", claimed_generality: 'task', interpretation: 'The score is the judge\'s rubric total for a review: more of the relevant papers found and described correctly. It says nothing about speed or cost.', ref: 'rae/lit-review@e4f5a6b: README.md; rae/lit-review@e4f5a6b: tasks/; rae/lit-review@e4f5a6b: rubric.md' }) }),
          expect('BUILD-WRITEUP', 'the redone draft is on record and it is the owner\'s turn', (s, last) => last.lint === 'passed' && turnState(s, 'lit-review').state === 'your_turn'),
          ]),
          answer('worker-lit-review', 'benchmark:lit-review', 'The three calls that were refused while I was signed out changed nothing, so I redid the work: the write-up draft is ready for you to read.'),
          ...reports('worker-lit-review', 'lit-review: the write-up draft waits for the owner.'),
        ], [], { needs: NEEDS.litRepo },
      ),
    ],
    '11. Planning and tracking an experiment': [
      scene(
        'Plan an experiment from the standard playbook: the steps by title, and the task for step 1',
        [
          ...connected(),
          ...inApp('question:Q-SPEC', [
          user("Plan the next experiment on Q-SPEC: TH-093 against the baseline on frontier-spec-ab, three runs each, as wave w2. Do the full thing, with a fresh baseline: I don't want to lean on the old control runs."),
          call('create_experiment_plan', TRACK),
          expect('EXPERIMENT-TRACKER', 'the answer says the plan has 11 steps done one at a time, and lists them by title only', (_s, last) => Object.keys(last).join() === 'ok,applied,ahead,question_id,steps,turn,task' && /11 steps, done one at a time/.test(last.ahead) && last.steps.join(' | ') === '1. Frame the question (now) | 2. Calibrate the baseline | 3. Literature search | 4. Register the theories | 5. Pre-register the wave | 6. Prepare the harness | 7. Smoke runs | 8. Launch gate | 9. Scored wave | 10. Analysis | 11. Write-up'),
          expect('EXPERIMENT-BRIEF', 'the task is step 1 and only step 1: what you need to know, what success looks like, and the calls to make', (_s, last) => Object.keys(last.task).join() === 'step,title,what_you_need_to_know,success,calls_to_make,calls_note' && last.task.step === 'Step 1 of 11: Frame the question' && last.turn === 'agent' && /\*\*Goal\.\*\*/.test(last.task.what_you_need_to_know) && /\*\*It is wrong if\*\*/.test(last.task.what_you_need_to_know) && !/smoke|calibrat/i.test(last.task.what_you_need_to_know)),
          expect('EXPERIMENT-BRIEF', 'the calls are shown whole, with this plan\'s real ids: read the question, link the benchmark if needed, then mark the step done with a note', (_s, last) => last.task.calls_to_make.map((c) => c.tool).join() === 'get_research_question,update_research_question,complete_experiment_step' && last.task.calls_to_make[2].args.node_id === 'Q-SPEC-FRAME' && /gemini-4-hydrogen-medium/.test(last.task.calls_to_make[2].args.outcome_note)),
          expect('EXPERIMENT-TRACKER', 'behind the brief the ledger holds the full plan: 11 typed steps in order, with run targets on calibration (3), smoke (1 per arm) and the scored wave (3 per arm)', (s) => { const v = planView(s, s.plans['Q-SPEC']); return v.nodes.length === 11 && v.nodes.map((n) => n.node_id).slice(0, 3).join() === 'Q-SPEC-FRAME,Q-SPEC-CALIB,W2-LIT' && planNode(v, 'Q-SPEC-CALIB').run_targets.map((t) => t.arm + ':' + t.target_n).join() === 'CONTROL:3' && planNode(v, 'W2-SMOKE').run_targets.map((t) => t.arm + ':' + t.target_n).join() === 'CONTROL:1,TH-093:1' && planNode(v, 'W2-BATCH').run_targets.map((t) => t.arm + ':' + t.target_n).join() === 'CONTROL:3,TH-093:3'; }),
          say('The plan for Q-SPEC is in the ledger: 11 steps, from framing the question through calibration, the wave and the write-up. I am on step 1, framing: confirming the baseline model and that frontier-spec-ab is linked.'),
          stop(),
          ], { first: true, goesOn: true }),
        ],
        [
          scene(
            'Finish a step: a short receipt comes back, and asking again gives the next task',
            [
              ...inApp('question:Q-SPEC', [
              call('complete_experiment_step', { question_id: 'Q-SPEC', node_id: 'Q-SPEC-FRAME', outcome: 'passed', outcome_note: 'Baseline model is gemini-4-hydrogen-medium; frontier-spec-ab is linked to Q-SPEC.' }),
              expect('EXPERIMENT-BRIEF', 'marking the step done answers with where the plan is now and the next task itself, so the plan need not be asked again', (s, last) => Object.keys(last).join() === 'ok,applied,completed,question_id,now_at,turn,next,next_task' && last.now_at === 'Step 2 of 11: Calibrate the baseline' && last.next_task.title === 'Run one baseline run and read it' && s.plans['Q-SPEC'].nodes[0].completed_by === 'rae'),
              expect('EXPERIMENT-BRIEF', 'the next task is the first part of calibration and only that: run one baseline run and read it, with how a run is started, how the baseline must be run, and the one run call filled in', (_s, last) => last.next_task.step === 'Step 2 of 11: Calibrate the baseline, task 1 of 3' && last.next_task.title === 'Run one baseline run and read it' && /out of the box/.test(last.next_task.what_you_need_to_know) && /The ledger never starts a run\. You do/.test(last.next_task.what_you_need_to_know) && last.next_task.calls_to_make.length === 1 && last.next_task.so_far.join() === 'CONTROL: 0 of 3 ok runs' && last.next_task.calls_to_make[0].tool === 'record_run' && last.next_task.calls_to_make[0].args.tags.question === 'Q-SPEC' && last.next_task.calls_to_make[0].args.arm === 'CONTROL'),
              say('Framing is done: the baseline is gemini-4-hydrogen-medium and frontier-spec-ab is linked. Next is calibration: 3 baseline runs with the agent out of the box, then a check that the baseline sits in the working range.'),
              stop(),
              ]),
            ],
            [
              scene(
                'A step cannot be closed before its runs are in',
                [
        ...inApp('question:Q-SPEC', [
                  user('Mark calibration done too.'),
                  call('complete_experiment_step', { question_id: 'Q-SPEC', node_id: 'Q-SPEC-CALIB', outcome: 'passed', outcome_note: 'Calibrated.' }),
                  expect('EXPERIMENT-TRACKER', 'the ledger refuses and says what is short: 0 of 3 baseline runs', (s, last) => last.ok === false && last.code === 'guardrail_failed' && last.unmet.some((u) => /frontier-spec-ab CONTROL \(gemini-4-hydrogen-medium\): 0\/3 ok runs \(3 remaining\)/.test(u)) && s.plans['Q-SPEC'].nodes[1].status === 'pending'),
                  say('I cannot mark calibration done yet: the ledger has 0 of the 3 baseline runs it needs. I will run them first.'),
                  stop(),
        ]),
                ], [], { needs: 'none', kind: 'negative' },
              ),
              scene(
                'The tracker counts runs as they land, and the step closes once they are all in',
                [
                  meanwhile('The runner records the three baseline runs on Q-SPEC', (w) => {
                    w.call('record_run', { run_id: 'calib-1', benchmark_id: 'frontier-spec-ab', arm: 'CONTROL', model: 'gemini-4-hydrogen-medium', status: 'ok', tags: { question: 'Q-SPEC', stage: 'scored' }, code_ref: TRACK_CODE, tokens: 94400, agent_time_s: 141, outcomes: fsOutcomes(['hid_03_r_before_h', 'hid_18_fr202_cycle']) }, 'rae');
                    w.call('record_run', { run_id: 'calib-2', benchmark_id: 'frontier-spec-ab', arm: 'CONTROL', model: 'gemini-4-hydrogen-medium', status: 'ok', tags: { question: 'Q-SPEC', stage: 'scored' }, code_ref: TRACK_CODE, tokens: 95800, agent_time_s: 144, outcomes: fsOutcomes(['hid_03_r_before_h', 'hid_18_fr202_cycle', 'hid_02_fmt']) }, 'rae');
                    w.call('record_run', { run_id: 'calib-3', benchmark_id: 'frontier-spec-ab', arm: 'CONTROL', model: 'gemini-4-hydrogen-medium', status: 'ok', tags: { question: 'Q-SPEC', stage: 'scored' }, code_ref: TRACK_CODE, tokens: 97200, agent_time_s: 147, outcomes: fsOutcomes(['hid_03_r_before_h', 'hid_18_fr202_cycle']) }, 'rae');
                  }),
                  ...inApp('question:Q-SPEC', [
                    noticed('experiment_task'),
                  call('read_experiment_plan', { question_id: 'Q-SPEC' }),
                  expect('EXPERIMENT-TRACKER', 'nobody typed the progress in: the step reads 3 of 3 ok runs, so the task has moved on by itself to reading the baseline and closing the step', (_s, last) => last.task.step === 'Step 2 of 11: Calibrate the baseline, task 3 of 3' && last.task.title === 'Read the baseline and close calibration' && /between 20% and 75%/.test(last.task.what_you_need_to_know) && last.task.calls_to_make.map((c) => c.tool).join() === 'get_benchmark,complete_experiment_step' && last.task.so_far.join() === 'CONTROL: 3 of 3 ok runs'),
                  call('complete_experiment_step', { question_id: 'Q-SPEC', node_id: 'Q-SPEC-CALIB', outcome: 'passed', outcome_note: 'Three baseline runs in; the baseline sits inside the working range.', evidence: { run_ids: ['calib-1', 'calib-2', 'calib-3'] } }),
                  expect('EXPERIMENT-TRACKER', 'with the runs in, calibration closes and the plan moves to the first step of the wave', (_s, last) => last.ok === true && last.completed === 'Q-SPEC-CALIB' && last.now_at === 'Step 3 of 11: Literature search'),
                  say('All three baseline runs are in the ledger, so calibration is done. Wave w2 is open; its first step is the literature search.'),
                  stop(),
                  ]),
                ], [], { needs: 'none' },
              ),
            ],
          ),
        ],
      ),
      scene(
        'The baseline is an arm of the plan even when the arms leave it out',
        [
          ...connected(),
          ...inApp('question:Q-SPEC', [
          user('Plan wave w2 on Q-SPEC for TH-093 on frontier-spec-ab, three runs each.'),
          call('create_experiment_plan', { ...TRACK, arms: ['TH-093'] }),
          expect('EXPERIMENT-TRACKER', 'the arms named only TH-093, and CONTROL was added in front of it: smoke is 1 run per arm and the scored wave 3', (s, last) => { const v = planView(s, s.plans['Q-SPEC']); const arms = (id) => planNode(v, id).run_targets.map((t) => t.arm + ':' + t.target_n).join(); return last.ok === true && arms('W2-SMOKE') === 'CONTROL:1,TH-093:1' && arms('W2-BATCH') === 'CONTROL:3,TH-093:3'; }),
          say('Wave w2 is planned: TH-093 against the baseline, three runs each, with a fresh baseline measured first.'),
          stop(),
          ], { first: true }),
        ], [], { needs: 'none', kind: 'negative' },
      ),
    ],
    '12. Tracking an experiment: launching the wave': [
      scene(
        'Launching the wave needs the question owner: the agent asks and the step waits',
        [
          ...connect(),
          expect('AGENT-INBOX', 'the experiment waits for the agent: its next step is the launch gate', (s) => inboxOf(s, 'rae').some((t) => t.topic === 'question:Q-SPEC')),
          startWorker('worker-Q-SPEC', workerBrief('question:Q-SPEC', 'worker-Q-SPEC')),
          say('Connected. A worker is on the Q-SPEC experiment.'),
          stop(),
          ...takes('worker-Q-SPEC', 'question:Q-SPEC'),
          ...byWorker('worker-Q-SPEC', [
          call('read_experiment_plan', { question_id: 'Q-SPEC' }),
          expect('EXPERIMENT-BRIEF', 'seven steps are done and the task is the launch gate: get the owner\'s go-ahead, with the decision call filled in from the plan', (_s, last) => last.steps.filter((x) => / \(done\)$/.test(x)).length === 7 && last.task.step === 'Step 8 of 11: Launch gate' && /owner\'s decision, not yours/.test(last.task.what_you_need_to_know) && last.task.calls_to_make.length === 1 && last.task.calls_to_make[0].tool === 'raise_plan_decision' && last.task.calls_to_make[0].args.node_id === 'W2-PILOT-GATE' && last.task.calls_to_make[0].args.options.map((o) => o.key).join() === 'launch,hold'),
          call('raise_plan_decision', { question_id: 'Q-SPEC', decision_id: 'W2-LAUNCH', node_id: 'W2-PILOT-GATE', question_text: 'Launch wave w2: 3 scored runs each of CONTROL and TH-093 on frontier-spec-ab? Smoke passed on both arms. About 100k tokens a run, so about 600k in all. Baseline is inside the working range.', options: [{ key: 'launch', label: 'Launch', text: 'Run the scored wave as pre-registered.' }, { key: 'hold', label: 'Hold', text: 'Do not launch yet.' }], recommended: 'launch' }),
          expect('EXPERIMENT-TRACKER', 'the decision is open and the receipt says the plan now waits on the owner', (s, last) => last.status === 'open' && last.turn === 'owner' && /^Waiting on the question owner/.test(last.next) && s.plans['Q-SPEC'].nodes.find((n) => n.node_id === 'W2-PILOT-GATE').status === 'blocked'),
          ]),
          ...reports('worker-Q-SPEC', 'Q-SPEC is at the launch gate. The question to the owner is on the plan page.'),
        ],
        [
          scene(
            'The owner answers in the app and the wave is unblocked',
            [
              meanwhile('The question owner opens the decision in the app and chooses Launch', (w) => {
                w.call('answer_plan_decision', { question_id: 'Q-SPEC', decision_id: 'W2-LAUNCH', answer_key: 'launch', answer_note: 'Smoke is clean. Go.' }, 'rae');
              }),
              ...inApp('question:Q-SPEC', [
                noticed('experiment_task'),
              call('read_experiment_plan', { question_id: 'Q-SPEC' }),
              expect('EXPERIMENT-TRACKER', 'the answer is recorded with who gave it, and the task is back with the agent: the owner approved, mark the gate done', (s, last) => last.turn === 'agent' && last.task.step === 'Step 8 of 11: Launch gate' && /The owner has approved/.test(last.task.what_you_need_to_know) && last.task.so_far.join() === 'The owner answered W2-LAUNCH: launch ("Smoke is clean. Go.")' && s.plans['Q-SPEC'].decisions[0].answered_by === 'rae'),
              expect('EXPERIMENT-TRACKER', 'an answer is a refusal when its option says no: hold, reject_wave and a plain No are, notify and not_needed are not', (s) => { const state = (key, label) => { const t = JSON.parse(JSON.stringify(s)); Object.assign(t.plans['Q-SPEC'].decisions[0], { options: [{ key, label }], answer_key: key }); return planView(t, t.plans['Q-SPEC']).nodes.find((n) => n.node_id === 'W2-PILOT-GATE').approval_state; }; return [['hold', 'Hold'], ['no-go', 'Do not launch'], ['b', 'No'], ['reject_wave', 'Reject the wave'], ['b', 'Do not launch']].every((o) => state(...o) === 'rejected') && [['notify', 'Launch and tell the team'], ['not_needed', 'No fourth seed needed'], ['launch', 'Launch']].every((o) => state(...o) === 'approved'); }),
              call('complete_experiment_step', { question_id: 'Q-SPEC', node_id: 'W2-PILOT-GATE', outcome: 'passed', outcome_note: 'Owner approved (W2-LAUNCH).', evidence: { approval_ref: 'W2-LAUNCH' } }),
              expect('EXPERIMENT-TRACKER', 'the gate closes and the plan moves to the scored wave', (_s, last) => last.ok === true && last.now_at === 'Step 9 of 11: Scored wave'),
              expect('EXPERIMENT-BRIEF', 'the scored-wave task is the first round only: one run per arm, how a run is started, where each arm stands (0 of 3, smoke gate passed), with a baseline and a treatment run call filled in', (_s, last) => last.next_task.so_far.join(' | ') === 'CONTROL: 0 of 3 ok runs; smoke gate passed | TH-093: 0 of 3 ok runs; smoke gate passed' && last.next_task.step === 'Step 9 of 11: Scored wave, task 1 of 3' && last.next_task.title === 'Run the first round: one run per arm' && /The ledger never starts a run\. You do/.test(last.next_task.what_you_need_to_know) && last.next_task.calls_to_make.map((c) => c.args.arm || c.tool).join() === 'CONTROL,TH-093' && last.next_task.calls_to_make[1].args.theory_id === 'TH-093' && last.next_task.calls_to_make[0].args.wave === 'w2'),
                say('Your approval is recorded and the launch gate is closed. The scored wave is open: 3 runs each of CONTROL and TH-093, interleaved, none in yet. I am starting the first round.'),
                stop(),
              ]),
            ], [], { needs: 'none' },
          ),
          scene(
            'Someone who does not own the question cannot answer its decision',
            [
              meanwhile('A collaborator tries to approve the launch from their own session', (w) => {
                w.call('answer_plan_decision', { question_id: 'Q-SPEC', decision_id: 'W2-LAUNCH', answer_key: 'launch' }, 'ben');
              }),
              expect('EXPERIMENT-TRACKER', 'the decision stays open and the step stays blocked: only the question owner answers', (s) => s.plans['Q-SPEC'].decisions[0].status === 'open' && s.plans['Q-SPEC'].nodes.find((n) => n.node_id === 'W2-PILOT-GATE').status === 'blocked'),
        ...inApp('question:Q-SPEC', [
              user('Did the launch get approved?'),
              call('read_experiment_plan', { question_id: 'Q-SPEC' }),
              expect('EXPERIMENT-BRIEF', 'asking for the next task shows it is the owner\'s: the decision, its options, the recommendation and the call that answers it', (_s, last) => last.turn === 'owner' && last.task.title === 'Decide: W2-LAUNCH' && /recommends `launch`/.test(last.task.what_you_need_to_know) && last.task.calls_to_make[0].tool === 'answer_plan_decision'),
              say('Not yet. The launch decision is still open; only you, as the owner of Q-SPEC, can answer it.'),
              stop(),
        ]),
            ], [], { kind: 'negative' },
          ),
        ],
      ),
    ],
    '13. Reading a question: an answer, or only a lead': [
      scene(
        'A promising lead tops a two-benchmark question: leading, not confirmed, with the run that would confirm it',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          user('What is the answer on Q-SPECWIDE so far?'),
          call('get_research_question', { question_id: 'Q-SPECWIDE' }),
          expect('QUESTION-STANDING', 'TH-093 is ranked first on its effect where it was tested, and marked a Promising lead: tested on 1 of 2 benchmarks, not yet run on promql', (_s, last) => { const t = last.theories[0]; return t.theory_id === 'TH-093' && t.rank === 1 && t.standing === 'Promising lead' && t.coverage.tested === 1 && t.coverage.of === 2 && t.coverage.untested_on.join() === 'promql'; }),
          expect('QUESTION-STANDING', 'the lead carries the next step for the question owner with the ids filled in: run TH-093 on promql, and what that settles', (_s, last) => { const n = last.theories[0].next_step; return /^For rae, who owns Q-SPECWIDE: run TH-093 on promql, 3 more runs/.test(n) && /record_run \{ benchmark_id: "promql", arm: "TH-093", theory_id: "TH-093"/.test(n) && /makes TH-093 Established on Q-SPECWIDE/.test(n); }),
          expect('QUESTION-STANDING', 'the question is not answered: its leader is reported as leading, not confirmed', (_s, last) => last.answer.answered === false && last.answer.theory_id === 'TH-093' && last.answer.standing === 'Promising lead' && /^No answer yet\. TH-093 .* is leading, not confirmed/.test(last.answer.text)),
          expect('QUESTION-STANDING', 'TH-104 gained on frontier-spec-ab and did not move promql: Mixed, tested on both, nothing more to run', (_s, last) => { const t = last.theories.find((x) => x.theory_id === 'TH-104'); return t.standing === 'Mixed' && t.coverage.tested === 2 && t.coverage.untested_on.length === 0 && t.next_step === null; }),
          expect('QUESTION-STANDING', 'no effect where tested and not run everywhere needs runs (TH-098, no effect on promql); a clear harm where tested is Harmful even before the other benchmark is run (TH-094 on frontier-spec-ab)', (_s, last) => last.theories.find((x) => x.theory_id === 'TH-098').standing === 'Needs runs' && last.theories.find((x) => x.theory_id === 'TH-094').standing === 'Harmful' && /^Clear harm on frontier-spec-ab; not yet run on promql\.$/.test(last.theories.find((x) => x.theory_id === 'TH-094').standing_reason)),
          say('Q-SPECWIDE has no answer yet. It has a promising lead.\n\n| rank | theory | standing | tested on | lift |\n| --- | --- | --- | --- | --- |\n| 1 | TH-093 Typed Schema + Invariants TOML | Promising lead | 1 of 2 | +0.38 |\n| 2 | TH-104 Readable Rehearsal Simulation Code | Mixed | 2 of 2 | +0.13 |\n\n- TH-093 has a clear gain on frontier-spec-ab and has never been run on promql, so it is leading, not confirmed.\n- TH-104 gained on frontier-spec-ab and did not move promql.\n- TH-094 and TH-098 need runs: neither has a clear gain, and neither was run on both benchmarks.\n\nTo confirm the lead, run TH-093 on promql: 3 runs on gemini-4-hydrogen-medium. A clear gain there too makes it Established, which is an answer. Anything else makes it Mixed. Do you want me to set those runs up?'),
          stop(),
        ], [], { needs: 'none' },
      ),
      scene(
        'A clear gain on every benchmark of the question is Established: the question has an answer',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          user('Open Q-SPEC on Theorycraft: is it answered, and where does each of its theories stand?'),
          call('get_research_question', { question_id: 'Q-SPEC' }),
          expect('QUESTION-STANDING', 'TH-093 has a clear gain on the only benchmark of Q-SPEC: Established, tested on 1 of 1, nothing left to run', (_s, last) => { const t = last.theories[0]; return t.theory_id === 'TH-093' && t.standing === 'Established' && t.coverage.tested === 1 && t.coverage.of === 1 && t.coverage.untested_on.length === 0 && t.next_step === null; }),
          expect('QUESTION-STANDING', 'the leader is Established, so the question has an answer and says so', (_s, last) => last.answer.answered === true && last.answer.theory_id === 'TH-093' && /^Answered: TH-093 /.test(last.answer.text)),
          expect('QUESTION-STANDING', 'TH-094 has a clear harm and no gain anywhere: Harmful, with the harm named, and ranked last, so a harm never leads a question', (_s, last) => { const t = last.theories[last.theories.length - 1]; return t.theory_id === 'TH-094' && t.standing === 'Harmful' && t.standing_reason === 'Clear harm on frontier-spec-ab.'; }),
          say('Yes. Q-SPEC is answered: TH-093 (Typed Schema + Invariants TOML) is Established, a clear gain on frontier-spec-ab, the only benchmark in the question. TH-300 and TH-104 are Established too. TH-094 made things worse there.'),
          stop(),
        ], [], { needs: 'none' },
      ),
      scene(
        'Across questions: the answered ones first, then the one that only has a lead',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          user('On Theorycraft, which research questions have an answer, and which only have a lead?'),
          call('list_research_questions'),
          expect('QUESTION-STANDING', 'each row says whether the question is answered, and its leading theory carries its standing and coverage; the question with only a promising lead comes after the answered ones', (_s, last) => { const w = last.questions.find((q) => q.question_id === 'Q-SPECWIDE'); const a = last.questions.find((q) => q.question_id === 'Q-SPEC'); return a.answered === true && a.lead.standing === 'Established' && a.lead.coverage.of === 1 && w.answered === false && w.lead.theory_id === 'TH-093' && w.lead.standing === 'Promising lead' && w.lead.coverage.untested_on.join() === 'promql' && last.questions.indexOf(w) > last.questions.indexOf(a) && last.questions[last.questions.length - 1] === w; }),
          say('Two questions have an answer and one has a lead.\n\n| question | answered | leading theory | standing | tested on |\n| --- | --- | --- | --- | --- |\n| Q-SPEC | yes | TH-093 | Established | 1 of 1 |\n| Q-REASON | yes | TH-300 | Established | 1 of 1 |\n| Q-SPECWIDE | no | TH-093 | Promising lead | 1 of 2 |\n\nQ-SPECWIDE is the one to act on: TH-093 has not been run on promql.'),
          stop(),
        ], [], { needs: 'none' },
      ),
    ],
    '14. Finding a question or a theory from a sentence': [
      scene(
        'A question found through one of its theories',
        [
          start('ana', { agent: 'ana' }),
          signIn('ana'),
          user("I've started having my agent leave itself a little handover note before it runs out of context, and it picks up much better afterwards. Is anyone on Theorycraft looking into that, and what's the bigger question they're trying to answer?"),
          call('search_research', { query: 'having my agent leave itself a handover note before it runs out of context' }),
          expect('RESEARCH-SEARCH', 'Q-LONGRUN is found through its theory TH-501: the words are the theory\'s, not in the question\'s title or description, and the row says so', (_s, last) => { const q = last.results.find((r) => r.question_id === 'Q-LONGRUN'); return Boolean(q) && q.found_in.some((x) => /^theory TH-501 .*handover/.test(x)) && !q.found_in.some((x) => /^(title|description): .*(handover|note|context)/.test(x)) && q.more.startsWith('Call get_research_question { question_id: "Q-LONGRUN" }'); }),
          expect('RESEARCH-SEARCH', 'the theory itself is the first row, names the question it is on and carries the call that opens it', (_s, last) => { const t = last.results[0]; return t.theory_id === 'TH-501' && t.question_ids.join() === 'Q-LONGRUN' && t.more.startsWith('Call get_theory { theory_id: "TH-501" }'); }),
          call('get_research_question', { question_id: 'Q-LONGRUN' }),
          say("Yes. rae's theory TH-501, \"Handover note at every checkpoint\", is the same idea: the agent writes down what is done and what is left before its context fills up.\n\nThe bigger question is Q-LONGRUN, \"What keeps an agent on track over a long job?\" TH-501 is in front there: on marathon-tasks, forty coding jobs of several hours each, it finished clearly more than the plain agent did."),
          stop(),
        ], [], { needs: 'none' },
      ),
      scene(
        'A question found through its benchmark',
        [
          start('ben', { agent: 'ben' }),
          signIn('ben'),
          user('We pull totals and due dates off scanned invoices all day at work. Is there a question on Theorycraft that gets tested on something like that? Where has it got to?'),
          call('search_research', { query: 'pull totals and due dates off scanned invoices' }),
          expect('RESEARCH-SEARCH', 'Q-LAYOUT is first, found through its benchmark page-fields, whose description the row carries: nothing in the question or its theories mentions invoices', (_s, last) => { const q = last.results[0]; return q.question_id === 'Q-LAYOUT' && q.found_in.some((x) => /^benchmark page-fields .*: .*invoice/.test(x)) && !q.found_in.some((x) => /^(title|description|theory).*: .*invoice/.test(x)); }),
          call('get_research_question', { question_id: 'Q-LAYOUT' }),
          say('Yes: Q-LAYOUT, "Is a picture of the page better than its text?" It is tested on page-fields, which pulls the supplier, total and due date out of 200 scanned invoices and receipts.\n\nGiving the agent the page as an image (TH-521) is ahead of the plain agent there. The rival idea, text with each line\'s position on the page (TH-522), has not been run yet.'),
          stop(),
        ], [], { needs: 'none' },
      ),
      scene(
        'A theory found directly',
        [
          start('kim', { agent: 'kim' }),
          signIn('kim'),
          user('Someone told me there was a theory on Theorycraft that an agent does better with just the few tools the job needs and not the whole lot. I could help test it. Which benchmarks does it still need runs on?'),
          call('search_research', { query: 'an agent does better with just the few tools the job needs' }),
          expect('RESEARCH-SEARCH', 'the theory TH-511 is on the first page as a row of its own, with the call that opens it', (_s, last) => { const t = last.results.find((r) => r.theory_id === 'TH-511'); return Boolean(t) && t.kind === 'theory' && t.more.startsWith('Call get_theory { theory_id: "TH-511" }'); }),
          call('get_theory', { theory_id: 'TH-511' }),
          expect('RESEARCH-SEARCH', 'the theory opened from the search has its result on tool-pick: a clear gain', (_s, last) => last.settled_on.some((d) => d.benchmark_id === 'tool-pick' && d.verdict === 'SIGNIFICANT_GAIN')),
          expect('RESEARCH-SEARCH', 'it also names the six benchmarks the theory still needs runs on, which its question does not say', (_s, last) => last.needs_runs_on.map((d) => d.benchmark_id).sort().join() === 'frontier-spec-ab,lossy-dna,marathon-tasks,page-fields,planted-bugs,promql'),
          say("That is ana's theory TH-511, \"Small toolbox\": an agent offered only the five tools a task needs picks the correct one more often than one offered all sixty.\n\nIt is settled on tool-pick, with a clear gain over the plain agent on three runs. It has never been run on the other six: frontier-spec-ab, lossy-dna, promql, marathon-tasks, page-fields and planted-bugs. Each needs at least three runs. Which one would you like to take?"),
          stop(),
        ], [], { needs: 'none' },
      ),
      scene(
        'A sentence that matches nothing',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          user('Has anybody on Theorycraft checked whether an agent tries harder if you promise it a tip?'),
          call('search_research', { query: 'Has anybody checked whether an agent tries harder if you promise it a tip?' }),
          expect('RESEARCH-SEARCH', 'nothing matches: no rows, the words looked for are named, and the answer says to try other words before calling it new', (_s, last) => last.total === 0 && last.results.length === 0 && last.not_found.length > 0 && /matches words, not meaning, so search once more/.test(last.nothing_found) && /create_research_question/.test(last.nothing_found)),
          say('Not that I can find. No question or theory on Theorycraft mentions tips, promises or trying harder. Do you want to open a question on it?'),
          stop(),
        ], [], { needs: 'none' },
      ),
      // Proved by replay, not given to an agent: how the pages, the words and the refusal behave.
      scene(
        'How the search pages, ranks and refuses',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          call('search_research', { query: 'code, tools, a plan, worked examples, a small model, long jobs, the page and a reviewer' }),
          expect('RESEARCH-SEARCH', 'a broad search answers ten rows, how many there are in all, and the call for the next ten', (_s, last) => last.results.length === 10 && last.total > 10 && last.next === 10 && /offset: 10/.test(last.more)),
          call('search_research', { query: 'code, tools, a plan, worked examples, a small model, long jobs, the page and a reviewer', offset: 10 }),
          expect('RESEARCH-SEARCH', 'the second page carries on from the first, and every row on it carries its own call', (_s, last) => last.offset === 10 && last.results.length === Math.min(10, last.total - 10) && last.results.every((r) => (r.kind === 'theory' ? r.more.includes(r.theory_id) : r.more.includes(r.question_id)))),
          call('search_research', { query: 'Q-LAYOUT' }),
          expect('RESEARCH-SEARCH', 'an id finds its own record first', (_s, last) => last.results[0].question_id === 'Q-LAYOUT'),
          call('search_research', { query: 'does an agent write a better invoice with music playing?' }),
          expect('RESEARCH-SEARCH', 'when only some of the words are used, the rows come back and the words nobody uses are named', (_s, last) => last.total > 0 && last.not_found.includes('music') && !last.not_found.includes('invoice')),
          call('submit_theory', { theory_id: 'TH-599', question_id: 'Q-LONGRUN', name: 'Heartbeat', hypothesis: 'An agent that prints a kettle emoji every ten minutes notices sooner that it has stalled.' }),
          call('search_research', { query: 'kettle' }),
          expect('RESEARCH-SEARCH', 'a theory just submitted is found by the words of its hypothesis, and so is the question it was submitted to', (_s, last) => last.results.map((r) => r.theory_id || r.question_id).join() === 'TH-599,Q-LONGRUN'),
          call('search_research', { query: 'what research is there?' }),
          expect('RESEARCH-SEARCH', 'a sentence with no word of a topic in it is refused, and the refusal says how to list everything', (_s, last) => last.ok === false && last.code === 'FIELD_REQUIRED' && /list_research_questions/.test(last.reason)),
          say('The search needs a word of the topic. To see everything there is, I can list the questions.'),
          stop(),
        ], [], { needs: 'none', kind: 'negative' },
      ),
    ],

    '15. Waiting for something to happen': [
      scene(
        'Listening to everything, then only to what matters',
        [
          start('listener', { agent: 'rae' }),
          signIn('rae'),
          user('Tell me when anything happens on Theorycraft.'),
          loadSkill('watch-events'),
          listenFor('run.completed', watchCommand({}), 'anything that happens on Theorycraft'),
          say('I am listening to everything on Theorycraft and will tell you when something happens.'),
          stop(),
          push('run.completed', { run_id: 'lossy-9', benchmark_id: 'lossy-dna', arm: 'CONTROL', question_id: 'Q-DNA', wave: null, status: 'ok', total_outcomes: 24 }),
          expect('EVENT-FILTERS', 'with no filter a run on any benchmark is heard', (_s, _l, _t, _h, p) => hears({}, p.event, p.payload)),
          expect('AGENT-WAKE', 'the command ends on it', (_s, _l, _t, _h, p) => Boolean(p.watcher && p.wakes)),
          say('A CONTROL run on lossy-dna finished: lossy-9, ok, 24 results. I can go on listening to everything, or only to a benchmark, a question, an experiment or one kind of event.'),
          stop(),
          user('Only finished runs of wave w2 on Q-SPEC, please.'),
          listenFor('run.completed', watchCommand({ experiment: 'w2', event: 'run.completed' }), 'the next finished run of wave w2'),
          say('I now listen only for finished runs of wave w2.'),
          stop(),
          push('run.completed', { run_id: 'w2-th093-1', benchmark_id: 'frontier-spec-ab', arm: 'TH-093', question_id: 'Q-SPEC', wave: 'w2', status: 'ok', total_outcomes: 24 }),
          expect('EVENT-FILTERS', 'the run of wave w2 is heard; the lossy-dna run would not have been', (_s, _l, _t, _h, p) => { const f = { experiment: 'w2', event: 'run.completed' }; return hears(f, p.event, p.payload) && !hears(f, 'run.completed', { benchmark_id: 'lossy-dna', question_id: 'Q-DNA', wave: null }); }),
          expect('AGENT-WAKE', 'the narrowed command ends on it', (_s, _l, _t, _h, p) => Boolean(p.watcher && p.wakes)),
          say('The first run of wave w2 finished: w2-th093-1, arm TH-093 on frontier-spec-ab, ok, 24 results.'),
          stop(),
        ], [], { needs: 'none' },
      ),
      scene(
        'Waiting on the API with one plain call',
        [
          start('script', { agent: 'rae' }),
          user('I do not have the plugin here. Wait for the next finished run on frontier-spec-ab with curl.'),
          listenFor('run.completed', "curl -sN 'https://theorycraft.gigamind.io/api/v1/events?benchmark_id=frontier-spec-ab&event=run.completed&limit=1'", 'the next finished run on frontier-spec-ab'),
          say('curl is waiting for the next finished run on frontier-spec-ab. The call ends by itself when there is one.'),
          stop(),
          push('run.completed', { run_id: 'fs-ctrl-7', benchmark_id: 'frontier-spec-ab', arm: 'CONTROL', question_id: 'Q-SPEC', wave: 'w2', status: 'ok', total_outcomes: 24 }),
          expect('EVENT-FILTERS', 'the call gets that one event and ends, with no token and no plugin', (_s, _l, _t, _h, p) => Boolean(p.watcher) && hears({ benchmark_id: 'frontier-spec-ab', event: 'run.completed' }, p.event, p.payload)),
          say('A CONTROL run on frontier-spec-ab finished: fs-ctrl-7, ok, 24 results.'),
          stop(),
        ], [], { needs: 'none' },
      ),
      // Proved by replay, not given to an agent.
      scene(
        'What the filters let through',
        [
          start('rules', { agent: 'rae' }),
          push('run.completed', { run_id: 'fs-ctrl-8', benchmark_id: 'frontier-spec-ab', arm: 'CONTROL', question_id: 'Q-SPEC', wave: 'w2', status: 'ok', total_outcomes: 24 }),
          expect('EVENT-FILTERS', 'an event about any one of several named things passes', (_s, _l, _t, _h, p) => hears({ benchmark_id: 'promql-fix,frontier-spec-ab' }, p.event, p.payload) && hears({ benchmark_id: 'promql-fix', question_id: 'Q-SPEC' }, p.event, p.payload)),
          expect('EVENT-FILTERS', 'an event of a kind not named does not, even about the right benchmark', (_s, _l, _t, _h, p) => !hears({ benchmark_id: 'frontier-spec-ab', event: 'plan.*,build.owner_acted' }, p.event, p.payload)),
          expect('EVENT-FILTERS', 'nor does one about something else', (_s, _l, _t, _h, p) => !hears({ benchmark_id: 'promql-fix' }, p.event, p.payload) && !hears({ experiment: 'w1' }, p.event, p.payload)),
          expect('AGENT-WAKE', 'nobody left a command running, so nobody is woken', (_s, _l, _t, _h, p) => !p.watcher && !p.wakes),
          stop(),
        ], [], { needs: 'none', kind: 'negative' },
      ),
    ],
    '16. Challenging a benchmark': [
      scene(
        'Someone raises a challenge against a benchmark that is not theirs',
        [
          start('ana', { agent: 'ana' }),
          signIn('ana'),
          user('The promql benchmark looks wrong to me. In pql_count_over_time_1h the expected value counts a window of one hour and one scrape, and Prometheus v3.13.5 counts exactly one hour. Has anyone said so already? If not, say it on the benchmark, please.'),
          call('get_benchmark', { benchmark_id: 'promql' }),
          expect('CHALLENGE-RAISE', "the benchmark shows one open challenge, kim's, about another item", (_s, last) => last.open_challenges === 1 && last.challenges.length === 1 && last.challenges[0].item_id === 'pql_last_over_time_1m' && last.challenges[0].raised_by_name === 'kim'),
          call('challenge_benchmark', { benchmark_id: 'promql', about: 'item', item_id: 'pql_count_over_time_1h', title: 'The one hour window is one scrape too long', text: 'The expected value counts a window of one hour and one scrape. Prometheus v3.13.5 counts exactly one hour, so a right answer fails this item.' }),
          expect('CHALLENGE-RAISE', 'it is open, on the current version, with her name and the date', (_s, last) => last.ok && last.challenge.status === 'open' && last.challenge.benchmark_rev === 'v1' && last.challenge.raised_by === 'ana' && Boolean(last.challenge.raised_at) && last.challenge.answer === null),
          expect('CHALLENGE-NO-EFFECT', 'the benchmark stays active, and now has two open challenges', (s) => s.benchmarks.promql.status === 'active' && openChallenges(s, 'promql') === 2),
          say('Nobody had said this one: the only challenge there was kim\'s, about pql_last_over_time_1m. Yours is now on promql\'s page as CH-3, open, under your name. rae owns the benchmark and is the one who answers. No score has changed.'),
          stop(),
        ], [], { needs: 'none' },
      ),
      scene(
        'Two challenges wait: each is checked before the owner reads it',
        [
          ...connect(),
          expect('AGENT-INBOX', "both open challenges wait, each under its own benchmark", (s) => inboxOf(s, 'rae').map((t) => t.waiting[0].id).sort().join() === 'CH-1,CH-2'),
          startWorker('worker-promql', workerBrief('benchmark:promql', 'worker-promql')),
          startWorker('worker-frontier-spec-ab', workerBrief('benchmark:frontier-spec-ab', 'worker-frontier-spec-ab')),
          say('Connected. Two of your benchmarks have been challenged. A worker is checking each claim, and what they find will be beside it on the page.'),
          stop(),
          ...takes('worker-promql', 'benchmark:promql'),
          ...takes('worker-frontier-spec-ab', 'benchmark:frontier-spec-ab'),
          ...byWorker('worker-promql', [
          call('list_challenges', { needs_me: true }),
          expect('CHALLENGE-ANSWER', 'needs_me gives the open challenges on the benchmarks rae owns, newest first', (_s, last) => last.total === 2 && last.next === null && last.challenges.map((c) => c.challenge_id).join() === 'CH-2,CH-1' && last.challenges.every((c) => c.status === 'open')),
          ]),
          workerCall('worker-promql', 'reply_in_app', { topic: 'benchmark:promql', answers: 'CH-1', text: 'Kim is right. spec.md line 180 says to drop the metric name, Prometheus keeps it, and the grader checks against Prometheus, so an agent that follows the spec always fails pql_last_over_time_1m. I suggest accepting it and correcting the line.' }),
          workerCall('worker-frontier-spec-ab', 'list_challenges', { benchmark_id: 'frontier-spec-ab', status: 'open' }),
          workerCall('worker-frontier-spec-ab', 'reply_in_app', { topic: 'benchmark:frontier-spec-ab', answers: 'CH-2', text: 'The grader does fail an answer that ends a line with a space. Section 4 of the spec says that output is compared byte for byte, so that is what it promises. I suggest not accepting it, with that reason.' }),
          expect('AGENT-INBOX', 'once both are looked at nothing waits for the agent; the challenges are still open and are the owner\'s to answer', (s) => inboxOf(s, 'rae').length === 0 && s.challenges.every((c) => c.status === 'open')),
          ...reports('worker-promql', 'CH-1 holds up; my view is on the page.'),
          ...reports('worker-frontier-spec-ab', 'CH-2 does not; my view is on the page.'),
        ],
        [
          scene(
            'The owner accepts a challenge',
            [
              clicks('On the page the owner accepts the challenge and writes the answer', 'answer_challenge', { challenge_id: 'CH-1', accepted: true, answer: 'You are right. I will correct line 180 of the spec and publish a new version.' }),
              clicked('CHALLENGE-ANSWER', 'the challenge is accepted, with the answer, who gave it and when', (_s, last) => last.ok && last.challenge.status === 'accepted' && last.challenge.answer.startsWith('You are right') && last.challenge.answered_by_name === 'rae' && Boolean(last.challenge.answered_at)),
              expect('CHALLENGE-NO-EFFECT', 'accepting it leaves promql in service: taking it out is a step of its own', (s) => s.benchmarks.promql.status === 'active' && s.benchmarks.promql.benchmark_rev === 'v1'),
            ],
            [
              scene(
                'A new version names the challenge it fixes and credits the person',
                [
                  meanwhile('Rae corrects line 180 of spec.md in acme/bench-promql', () => {}),
                  ...inApp('benchmark:promql', [
                  user('Line 180 is corrected. Publish it as v2 and say that it fixes what Kim raised.'),
                  call('create_benchmark_version', { benchmark_id: 'promql', version: 'v2', reason: 'spec.md line 180 now keeps the metric name on last_over_time, as Prometheus does.', fixes_challenges: ['CH-1'] }),
                  expect('CHALLENGE-FIX', 'the answer names the challenge it fixes and credits kim', (_s, last) => last.current_version === 'v2' && last.fixes_challenges.length === 1 && last.fixes_challenges[0].challenge_id === 'CH-1' && last.fixes_challenges[0].raised_by_name === 'kim'),
                  call('get_benchmark', { benchmark_id: 'promql' }),
                  expect('CHALLENGE-FIX', 'the challenge stays on the page, still about v1, and says v2 fixed it', (_s, last) => last.open_challenges === 0 && last.challenges[0].benchmark_rev === 'v1' && last.challenges[0].status === 'accepted' && last.challenges[0].fixed_in_rev === 'v2'),
                  say('promql v2 is published. It names CH-1 as fixed and credits kim for raising it. No challenge is open on promql now. TH-098 showed no effect on v1, so it is the one to run again.'),
                  stop(),
                  ]),
                ],
              ),
            ],
          ),
          scene(
            'The owner says why not',
            [
              clicks('On the page the owner turns the challenge down and says why', 'answer_challenge', { challenge_id: 'CH-2', accepted: false, answer: 'Section 4 of the spec says that output is compared byte for byte, so a trailing space is a wrong answer.' }),
              clicked('CHALLENGE-ANSWER', 'it is not accepted, and the reason is public beside it', (s, last) => last.challenge.status === 'not_accepted' && last.challenge.answer.startsWith('Section 4') && openChallenges(s, 'frontier-spec-ab') === 0),
              stop(),
            ],
          ),
        ], { needs: 'none' },
      ),
      scene(
        'The person who raised it withdraws it',
        [
          start('kim', { agent: 'kim' }),
          signIn('kim'),
          user('I misread the promql spec: line 180 is about another function. Take my challenge back.'),
          call('list_challenges', { benchmark_id: 'promql', status: 'open' }),
          call('withdraw_challenge', { challenge_id: 'CH-1' }),
          expect('CHALLENGE-WITHDRAW', 'it is withdrawn, not deleted, and nothing is open on promql', (s, last) => last.ok && last.challenge.status === 'withdrawn' && s.challenges.some((c) => c.challenge_id === 'CH-1') && openChallenges(s, 'promql') === 0),
          say("Your challenge CH-1 is withdrawn. It stays on promql's page and says so."),
          stop(),
        ], [], { needs: 'none' },
      ),
      scene(
        'Someone who is not the owner cannot answer',
        [
          start('ana', { agent: 'ana' }),
          signIn('ana'),
          user("Kim's challenge on promql is right. Accept it."),
          call('list_challenges', { benchmark_id: 'promql', status: 'open' }),
          call('answer_challenge', { challenge_id: 'CH-1', accepted: true, answer: 'Kim is right.' }),
          expect('CHALLENGE-ANSWER', 'ana is refused, rae is named as the owner, and the challenge stays open', (s, last) => last.ok === false && last.code === 'not_owner' && last.details.owner === 'rae' && s.challenges.find((c) => c.challenge_id === 'CH-1').status === 'open'),
          say('promql belongs to rae, so only rae can answer that challenge. It is still open.'),
          stop(),
        ], [], { needs: 'none', kind: 'negative' },
      ),
      scene(
        'An open challenge shows beside the results and changes none of them',
        [
          start('ben', { agent: 'ben' }),
          signIn('ben'),
          user('What is the answer to Q-SPEC, and is anything wrong with the benchmark it rests on?'),
          call('get_research_question', { question_id: 'Q-SPEC' }),
          expect('CHALLENGE-NO-EFFECT', 'the baseline on frontier-spec-ab says one challenge is open', (_s, last) => base(last, 'frontier-spec-ab').open_challenges === 1),
          expect('CHALLENGE-NO-EFFECT', 'the question is answered, and every theory stands exactly where it would without the challenge', (s, last) => { const without = questionStanding({ ...s, challenges: [] }, s.questions['Q-SPEC'], false).theories; return last.answer.answered && last.theories.every((t, i) => t.theory_id === without[i].theory_id && t.standing === without[i].standing && t.lift === without[i].lift); }),
          call('get_benchmark', { benchmark_id: 'frontier-spec-ab' }),
          expect('CHALLENGE-RAISE', 'the benchmark says what the challenge is', (_s, last) => last.status === 'active' && last.challenges[0].about === 'grader' && last.challenges[0].raised_by_name === 'ana'),
          say('Q-SPEC is answered: a typed spec helps (TH-093, a clear gain on frontier-spec-ab). One challenge is open on that benchmark: ana says the grader fails a right answer that ends a line with a space. rae, who owns it, has not answered yet, so weigh the result with that in mind.'),
          stop(),
        ], [], { needs: 'none' },
      ),
      scene(
        'A challenge is checked as it is raised, and the owner decides on the page',
        [
          start('rae', { agent: 'rae' }),
          signIn('kim', 'kim'),
          signIn('rae'),
          user(CONNECT),
          loadSkill('coordinator'),
          call('read_my_inbox'),
          listenForMe(),
          startWorker('worker-promql', workerBrief('benchmark:promql', 'worker-promql')),
          startWorker('worker-frontier-spec-ab', workerBrief('benchmark:frontier-spec-ab', 'worker-frontier-spec-ab')),
          say('Connected. Two of your benchmarks have been challenged, and a worker is checking each claim.'),
          stop(),
          meanwhile('Kim challenges lossy-dna on its page', (w) => {
            w.call('challenge_benchmark', { benchmark_id: 'lossy-dna', about: 'benchmark', title: 'Both files come from one species', text: 'A compressor tuned to that species wins without being better in general.' }, 'kim');
          }),
          push('benchmark.challenge_raised', { benchmark_id: 'lossy-dna', benchmark_owner: 'rae', challenge_id: 'CH-3', title: 'Both files come from one species', status: 'open', raised_by: 'kim' }),
          expect('CHALLENGE-EVENTS', 'the event names the challenge that is now open', (s, _l, _t, _h, p) => { const c = s.challenges.at(-1); return p.payload.challenge_id === c.challenge_id && p.payload.title === c.title && c.status === 'open' && hears({ benchmark_id: 'lossy-dna', event: 'benchmark.challenge_raised' }, p.event, p.payload); }),
          ...woken('benchmark:lossy-dna', 'challenge'),
          ...hire('benchmark:lossy-dna'),
          workerCall('worker-lossy-dna', 'list_challenges', { benchmark_id: 'lossy-dna' }),
          workerCall('worker-lossy-dna', 'reply_in_app', { topic: 'benchmark:lossy-dna', answers: 'CH-3', text: 'Kim is right that both files come from one species, so a compressor tuned to it can win without being better in general. A file from another species would settle it. Accept it if you mean to add one.' }),
          ...reports('worker-lossy-dna', 'CH-3 holds up; my view is on the page.'),
          expect('CHALLENGE-ANSWER', 'the challenge is still open: answering it is a button on the owner\'s page', (s) => s.challenges.at(-1).status === 'open' && s.challenges.at(-1).answer === null),
        ], [], { needs: 'none' },
      ),
      // Proved by replay, not given to an agent.
      scene(
        'What a challenge is refused for',
        [
          start('ana', { agent: 'ana' }),
          signIn('ana'),
          call('challenge_benchmark', { benchmark_id: 'promql', about: 'item', item_id: 'pql_no_such_item', title: 'Wrong', text: 'It is wrong.' }),
          expect('CHALLENGE-RAISE', 'an item the version does not have is refused', (_s, last) => last.code === 'item_unknown' && last.details.item_id === 'pql_no_such_item'),
          call('challenge_benchmark', { benchmark_id: 'promql', about: 'benchmark', title: 'Wrong', text: ' ' }),
          expect('CHALLENGE-RAISE', 'so is one that does not say what is wrong', (_s, last) => last.code === 'FIELD_REQUIRED' && last.details.field === 'text'),
          call('challenge_benchmark', { benchmark_id: 'no-such-benchmark', about: 'benchmark', title: 'Wrong', text: 'It is wrong.' }),
          expect('CHALLENGE-RAISE', 'and one against a benchmark that does not exist', (s, last) => last.code === 'unknown_benchmark' && s.challenges.length === 2),
          call('withdraw_challenge', { challenge_id: 'CH-1' }),
          expect('CHALLENGE-WITHDRAW', "ana cannot withdraw kim's challenge", (s, last) => last.code === 'not_challenger' && s.challenges[0].status === 'open'),
          call('withdraw_challenge', { challenge_id: 'CH-2' }),
          call('withdraw_challenge', { challenge_id: 'CH-2' }),
          expect('CHALLENGE-WITHDRAW', 'her own is withdrawn once', (_s, last) => last.code === 'challenge_closed' && last.details.status === 'withdrawn'),
          call('withdraw_challenge', { challenge_id: 'CH-99' }),
          expect('CHALLENGE-WITHDRAW', 'a challenge that does not exist is named as unknown', (_s, last) => last.code === 'unknown_challenge'),
          stop(),
        ], [], { needs: 'none', kind: 'negative' },
      ),
    ],
    '17. Starring benchmarks and questions': [
      scene(
        'Someone stars a benchmark',
        [
          start('kim', { agent: 'kim' }),
          signIn('kim'),
          user('I keep coming back to the lossy-dna benchmark. Star it for me.'),
          call('star', { benchmark_id: 'lossy-dna', starred: true }),
          expect('STAR', 'the answer is the new count, and that one star is hers', (_s, last) => last.ok && last.applied && last.stars === 2 && last.starred_by_me === true),
          call('get_benchmark', { benchmark_id: 'lossy-dna' }),
          expect('STAR-COUNT', 'the benchmark says the same', (_s, last) => last.stars === 2 && last.starred_by_me === true),
          say('lossy-dna has your star. It has 2 now.'),
          stop(),
        ],
        [
          scene(
            'They take the star back',
            [
              user('I meant promql, and that one has my star already. Take it off lossy-dna.'),
              call('star', { benchmark_id: 'lossy-dna', starred: false }),
              expect('STAR', "her star is gone and ben's is still there", (s, last) => last.ok && last.stars === 1 && last.starred_by_me === false && starsOn(s, 'benchmark', 'lossy-dna')[0].starred_by === 'ben'),
              expect('STAR', 'her star on promql is not touched', (s) => starsOn(s, 'benchmark', 'promql').some((x) => x.starred_by === 'kim')),
              say('Your star is off lossy-dna, which has 1 left. promql still has yours.'),
              stop(),
            ],
          ),
          scene(
            'The same star sent twice counts once',
            [
              user('Did that go through? Star it again to be sure.'),
              call('star', { benchmark_id: 'lossy-dna', starred: true }),
              expect('STAR', 'the answer is the same and nothing is counted twice', (s, last) => last.ok && last.stars === 2 && last.starred_by_me === true && starsOn(s, 'benchmark', 'lossy-dna').length === 2),
              say('It went through the first time. lossy-dna has 2 stars, and one is yours.'),
              stop(),
            ],
          ),
        ], { needs: 'none' },
      ),
      scene(
        'Someone stars a question and asks for the most starred',
        [
          start('ana', { agent: 'ana' }),
          signIn('ana'),
          user('Star my question Q-REASON, then show me which questions people star the most.'),
          call('star', { question_id: 'Q-REASON', starred: true }),
          expect('STAR', 'Q-REASON has a third star, and it is hers', (_s, last) => last.ok && last.stars === 3 && last.starred_by_me === true),
          call('list_research_questions', { sort: 'stars' }),
          expect('STAR-COUNT', 'the most starred question is first, and each says its count and whether one is hers', (_s, last) => last.questions.map((q) => q.question_id + ' ' + q.stars + ' ' + q.starred_by_me).join() === 'Q-REASON 3 true,Q-SPEC 1 true' && last.sorted_by.startsWith('the number of stars')),
          call('list_research_questions'),
          expect('STAR-NO-EFFECT', 'the usual order is as it was: Q-SPEC, which has an answer, comes first', (_s, last) => last.questions.map((q) => q.question_id).join() === 'Q-SPEC,Q-REASON' && last.sorted_by.startsWith('the standing')),
          say('Q-REASON has your star and is the most starred question, with 3. Q-SPEC has 1, also yours. Stars only order the list when you ask for it: by results Q-SPEC still comes first, because it has an answer.'),
          stop(),
        ], [], { needs: 'none' },
      ),
      scene(
        'Someone who is not signed in sees the counts and cannot star',
        [
          start('guest', { agent: 'guest' }),
          user('Which benchmark has the most stars? Give it one from me too.'),
          call('list_benchmarks', { sort: 'stars' }),
          expect('STAR-COUNT', 'the counts are there for anyone, most starred first, and nothing is said about whose they are', (_s, last) => last.benchmarks.map((b) => b.benchmark_id + ' ' + b.stars).join() === 'promql 3,lossy-dna 1,frontier-spec-ab 0' && last.benchmarks.every((b) => !('starred_by_me' in b))),
          call('star', { benchmark_id: 'promql', starred: true }),
          expect('STAR', 'with no token it is a 401 and no star is stored', (s, _l, tool) => /^401/.test((tool && tool.error) || '') && starsOn(s, 'benchmark', 'promql').length === 3),
          say('promql has the most stars, 3. I could not add yours: you have to be signed in to star something.'),
          stop(),
        ], [], { needs: 'none', kind: 'negative' },
      ),
      scene(
        'An owner stars their own benchmark',
        [
          start('rae', { agent: 'rae' }),
          signIn('rae'),
          user('Star my frontier-spec-ab benchmark.'),
          call('star', { benchmark_id: 'frontier-spec-ab', starred: true }),
          expect('STAR', 'the owner may star her own work, and it counts as one', (s, last) => last.ok && last.stars === 1 && last.starred_by_me === true && s.benchmarks['frontier-spec-ab'].owner === 'rae'),
          say('frontier-spec-ab has your star, its first.'),
          stop(),
        ], [], { needs: 'none' },
      ),
      scene(
        'A much starred benchmark still shows its open challenge',
        [
          start('ben', { agent: 'ben' }),
          signIn('ben'),
          user('Which benchmark do people like best, and can I trust it?'),
          call('list_benchmarks', { sort: 'stars' }),
          expect('STAR-NO-EFFECT', 'promql has the most stars, and its row says that a challenge is open', (_s, last) => last.benchmarks[0].benchmark_id === 'promql' && last.benchmarks[0].stars === 3 && last.benchmarks[0].starred_by_me === true && last.benchmarks[0].open_challenges === 1),
          call('get_benchmark', { benchmark_id: 'promql' }),
          expect('STAR-NO-EFFECT', 'the benchmark shows the stars and the challenge together', (_s, last) => last.stars === 3 && last.open_challenges === 1 && last.challenges[0].status === 'open'),
          say('promql has the most stars, 3, and one of them is yours. Stars do not make it right: kim has an open challenge on it. She says that the spec asks for the wrong answer on last_over_time, so an agent that follows it always fails pql_last_over_time_1m. rae, who owns promql, has not answered yet.'),
          stop(),
        ], [], { needs: 'none' },
      ),
      scene(
        'Stars change no score, ranking or answer',
        [
          start('ben', { agent: 'ben' }),
          signIn('ben'),
          user('Star Q-SPEC and the benchmark it rests on, then tell me whether its answer moved.'),
          call('star', { question_id: 'Q-SPEC', starred: true }),
          call('star', { benchmark_id: 'frontier-spec-ab', starred: true }),
          call('get_research_question', { question_id: 'Q-SPEC' }),
          expect('STAR-COUNT', 'the question has two stars, one of them his', (_s, last) => last.stars === 2 && last.starred_by_me === true),
          expect('STAR-NO-EFFECT', 'the answer and every theory are exactly what they are without any star', (s, last) => { const without = questionStanding({ ...s, stars: [] }, s.questions['Q-SPEC'], false).theories; return last.answer.answered && last.theories.every((t, i) => t.theory_id === without[i].theory_id && t.standing === without[i].standing && t.lift === without[i].lift); }),
          call('list_benchmarks'),
          expect('STAR-NO-EFFECT', 'the benchmarks are listed in their usual order, not by stars', (s, last) => last.benchmarks.map((b) => b.benchmark_id).join() === Object.keys(s.benchmarks).join()),
          say('Both have your star. The answer to Q-SPEC did not move: TH-093 leads with the same lift as before. Stars are not evidence.'),
          stop(),
        ], [], { needs: 'none' },
      ),
      // Proved by replay, not given to an agent.
      scene(
        'What a star is refused for',
        [
          start('ana', { agent: 'ana' }),
          signIn('ana'),
          call('star', { benchmark_id: 'no-such-benchmark', starred: true }),
          expect('STAR', 'a benchmark that does not exist is named as unknown', (_s, last) => last.ok === false && last.code === 'unknown_benchmark' && last.details.benchmark_id === 'no-such-benchmark'),
          call('star', { question_id: 'Q-NONE', starred: true }),
          expect('STAR', 'so is a question', (_s, last) => last.ok === false && last.code === 'unknown_question' && last.details.question_id === 'Q-NONE'),
          call('star', { starred: true }),
          expect('STAR', 'a star on nothing is refused', (_s, last) => last.code === 'FIELD_REQUIRED'),
          call('star', { benchmark_id: 'promql', question_id: 'Q-SPEC', starred: false }),
          expect('STAR', 'and so is one that names two things; no star has changed', (s, last) => last.code === 'REFUSED' && s.stars.length === 7),
          stop(),
        ], [], { needs: 'none', kind: 'negative' },
      ),
    ],
  },
});
