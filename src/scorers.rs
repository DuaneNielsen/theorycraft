use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::db::{now_iso8601, LedgerDb};
use crate::models::{
    BenchmarkRecord, CachedScore, ItemPrior, LedgerError, LedgerResult, RunRecord, RunWithOutcomes,
    ScorerRecord,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginMetadata {
    #[serde(alias = "scorer_id")]
    pub id: String,
    pub direction: String,
    #[serde(default)]
    pub unit: String,
    #[serde(default)]
    pub applies_to: Vec<String>,
    #[serde(default)]
    pub description: String,
    /// How the score is calculated, in plain prose, shown on the viewer's Scorers tab.
    #[serde(default)]
    pub explanation: String,
    /// The structured page the viewer draws for this scorer: tagline, inputs, steps, outputs, edge cases and an editable
    /// example the viewer can run through the plugin. Free-form JSON owned by the plugin.
    #[serde(default)]
    pub doc: Value,
    /// The scorer's meaningful zero: "fixed" (floor + ceiling below), "data_dependent" (every score carries its own
    /// floor and ceiling) or "none" (the default: no progress scale).
    #[serde(default = "crate::models::default_floor_kind")]
    pub floor_kind: String,
    #[serde(default)]
    pub floor: Option<f64>,
    #[serde(default)]
    pub ceiling: Option<f64>,
}

impl PluginMetadata {
    /// Refuse a contract that does not add up (an unknown kind, a fixed scale with a missing or empty span).
    pub fn check_bounds(&self) -> LedgerResult<()> {
        check_bounds_contract(&self.id, &self.floor_kind, self.floor, self.ceiling)
    }
}

pub fn check_bounds_contract(id: &str, kind: &str, floor: Option<f64>, ceiling: Option<f64>) -> LedgerResult<()> {
    match (kind, floor, ceiling) {
        ("none" | "data_dependent", _, _) => Ok(()),
        ("fixed", Some(f), Some(c)) if f.is_finite() && c.is_finite() && f != c => Ok(()),
        ("fixed", _, _) => Err(LedgerError::BadRequest(format!(
            "scorer {id}: floor_kind fixed needs a finite floor and ceiling that differ"
        ))),
        (other, _, _) => Err(LedgerError::BadRequest(format!(
            "scorer {id}: floor_kind must be fixed, data_dependent or none, not {other}"
        ))),
    }
}

/// The floor and ceiling a score is measured between: the run's own (data_dependent), else the scorer's fixed pair.
pub fn score_bounds(scorer: &ScorerRecord, score: &CachedScore) -> Option<(f64, f64)> {
    let own = &score.details["bounds"];
    if let (Some(f), Some(c)) = (own["floor"].as_f64(), own["ceiling"].as_f64()) {
        return Some((f, c));
    }
    match (scorer.floor_kind.as_str(), scorer.floor, scorer.ceiling) {
        ("fixed", Some(f), Some(c)) => Some((f, c)),
        _ => None,
    }
}

/// Progress of `value` from the floor (0) to the ceiling (1); may fall outside [0, 1].
pub fn progress_of(value: f64, bounds: (f64, f64)) -> f64 {
    (value - bounds.0) / (bounds.1 - bounds.0)
}

#[derive(Debug, Deserialize)]
struct PluginBatchOutput {
    scores: HashMap<String, PluginScoreEntry>,
}

#[derive(Debug, Deserialize)]
struct PluginScoreEntry {
    value: f64,
    #[serde(default)]
    details: Value,
    #[serde(default)]
    floor: Option<f64>,
    #[serde(default)]
    ceiling: Option<f64>,
}

/// The kinds of file a plugin can be, besides one with no extension.
pub const PLUGIN_EXTENSIONS: &[&str] = &["mjs", "js", "py", "sh"];

/// What plugins have already printed, so that the same question does not start the plugin again. A describe is asked of
/// a file with the same content; a scoring run also with the same input. Only answers that parsed are kept.
#[derive(Default)]
pub struct PluginAnswers {
    /// By plugin path and content hash.
    describes: Mutex<HashMap<(PathBuf, String), PluginMetadata>>,
    /// By plugin path, and content hash with input hash: what the scoring run printed.
    batches: Mutex<HashMap<(PathBuf, String), Vec<u8>>>,
}

pub struct ScorerEngine {
    scorers_dir: PathBuf,
    plugin_spawns: AtomicUsize,
    /// This engine's own unless shared.
    answers: Arc<PluginAnswers>,
    /// Whether scoring runs are answered from `answers` too. Saved scores are otherwise the ledger's business.
    reuse_batches: bool,
}

impl ScorerEngine {
    pub fn new<P: AsRef<Path>>(scorers_dir: P) -> Self {
        Self {
            scorers_dir: scorers_dir.as_ref().to_path_buf(),
            plugin_spawns: AtomicUsize::new(0),
            answers: Arc::default(),
            reuse_batches: false,
        }
    }

    /// Shares `answers` with other engines, scoring runs included. For a caller that seeds many ledgers with the same
    /// runs, whose plugins are pure functions of their input (the sim world tests).
    pub fn sharing(mut self, answers: Arc<PluginAnswers>) -> Self {
        self.answers = answers;
        self.reuse_batches = true;
        self
    }

    pub fn scorers_dir(&self) -> &Path {
        &self.scorers_dir
    }

    pub fn plugin_spawn_count(&self) -> usize {
        self.plugin_spawns.load(Ordering::SeqCst)
    }

    /// Whether `path` names a file in the scorers folder, found as `resolve_plugin_path` finds it and with symlinks and
    /// `..` followed. The folder itself, a file that is not there and one anywhere else are not.
    pub fn in_scorers_dir(&self, path: &str) -> bool {
        let given = PathBuf::from(path);
        let file = if given.is_file() { given } else { self.scorers_dir.join(path) };
        match (file.canonicalize(), self.scorers_dir.canonicalize()) {
            (Ok(file), Ok(dir)) => file.is_file() && file.starts_with(dir),
            _ => false,
        }
    }

    /// Resolve a scorer's executable plugin path on disk.
    pub fn resolve_plugin_path(&self, scorer: &ScorerRecord) -> LedgerResult<PathBuf> {
        if let Some(ref explicit) = scorer.plugin_path {
            let p = PathBuf::from(explicit);
            if p.is_file() {
                return Ok(p);
            }
            let rel = self.scorers_dir.join(explicit);
            if rel.is_file() {
                return Ok(rel);
            }
        }

        self.installed(&scorer.scorer_id).ok_or_else(|| {
            LedgerError::NotFound(format!("scorer plugin not found for '{}' in {}", scorer.scorer_id, self.scorers_dir.display()))
        })
    }

    /// The plugin installed in the scorers folder under this id. The id is a name, never a path out of the folder.
    pub fn installed(&self, scorer_id: &str) -> Option<PathBuf> {
        if scorer_id.is_empty() || scorer_id.starts_with('.') || scorer_id.contains(['/', '\\']) {
            return None;
        }
        // Exact match or common extensions in scorers_dir
        std::iter::once(self.scorers_dir.join(scorer_id))
            .chain(PLUGIN_EXTENSIONS.iter().map(|x| self.scorers_dir.join(format!("{scorer_id}.{x}"))))
            .find(|c| c.is_file())
            .or_else(|| {
                // Scan scorers_dir for any file whose stem matches scorer_id
                let entries = std::fs::read_dir(&self.scorers_dir).ok()?;
                entries.flatten().map(|e| e.path()).find(|p| p.is_file() && p.file_stem().and_then(|s| s.to_str()) == Some(scorer_id))
            })
    }

    /// Whether the plugin of a registered scorer is on this server, so that it can score runs.
    pub fn can_score(&self, scorer: &ScorerRecord) -> bool {
        self.resolve_plugin_path(scorer).is_ok()
    }

    pub fn hash_file(path: &Path) -> LedgerResult<String> {
        let bytes = std::fs::read(path).map_err(|e| {
            LedgerError::Internal(format!("failed to read plugin {}: {e}", path.display()))
        })?;
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        Ok(hex::encode(hasher.finalize()))
    }

    /// Run a plugin once on an arbitrary batch payload and return what it printed. Used by the viewer's "try it" widget,
    /// so a small bounded run with a timeout: nothing is stored or cached.
    pub async fn run_raw(&self, path: &Path, payload: &Value) -> LedgerResult<Value> {
        let bytes = serde_json::to_vec(payload)?;
        let mut child = Command::new(path)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| LedgerError::Internal(format!("failed to spawn scorer plugin {}: {e}", path.display())))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(&bytes).await.map_err(|e| LedgerError::Internal(format!("failed writing stdin to plugin: {e}")))?;
            drop(stdin);
        }
        let output = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait_with_output())
            .await
            .map_err(|_| LedgerError::BadRequest("the scorer took longer than 10 s on this input".into()))?
            .map_err(|e| LedgerError::Internal(format!("failed waiting on scorer plugin: {e}")))?;
        if !output.status.success() {
            return Err(LedgerError::BadRequest(format!(
                "the scorer exited with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        serde_json::from_slice(&output.stdout).map_err(|e| LedgerError::BadRequest(format!("the scorer printed invalid JSON: {e}")))
    }

    /// The plugin's `--describe`. A file is asked once for each content it has had.
    pub async fn describe_plugin(&self, path: &Path) -> LedgerResult<PluginMetadata> {
        let key = (path.to_path_buf(), Self::hash_file(path)?);
        if let Some(meta) = self.answers.describes.lock().unwrap().get(&key) {
            return Ok(meta.clone());
        }
        let output = Command::new(path)
            .arg("--describe")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .map_err(|e| {
                LedgerError::Internal(format!(
                    "failed to spawn plugin {} --describe: {e}",
                    path.display()
                ))
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(LedgerError::Internal(format!(
                "plugin {} --describe failed ({}): {}",
                path.display(),
                output.status,
                stderr
            )));
        }
        let meta: PluginMetadata = serde_json::from_slice(&output.stdout).map_err(|e| {
            LedgerError::Internal(format!(
                "invalid --describe JSON from {}: {e}",
                path.display()
            ))
        })?;
        self.answers.describes.lock().unwrap().insert(key, meta.clone());
        Ok(meta)
    }

    /// The saved scores of these runs, read without a single outcome; None when one of them has still to be scored.
    pub(crate) fn saved_scores(
        &self,
        db: &LedgerDb,
        benchmark: &BenchmarkRecord,
        scorer: &ScorerRecord,
        runs: &[RunRecord],
    ) -> LedgerResult<Option<HashMap<String, CachedScore>>> {
        if runs.is_empty() || !self.can_score(scorer) {
            return Ok(Some(HashMap::new()));
        }
        let plugin_sha256 = Self::hash_file(&self.resolve_plugin_path(scorer)?)?;
        let ids: Vec<String> = runs.iter().map(|r| r.run_id.clone()).collect();
        let scores = db.get_cached_scores(&scorer.scorer_id, &plugin_sha256, &ids)?;
        // as in score_batch: a timeout with no output has the ledger's own score, and a saved score must be of that kind
        let official = scorer.scorer_id == benchmark.official_scorer;
        let timed_out: Vec<&str> = runs.iter().filter(|r| official && r.status == "ok" && r.timed_out).map(|r| r.run_id.as_str()).collect();
        let outcomes = db.outcome_counts(&timed_out)?;
        let all_saved = runs.iter().all(|r| {
            let empty_timeout = outcomes.get(&r.run_id) == Some(&0);
            scores.get(&r.run_id).is_some_and(|s| empty_timeout == (s.details["ledger_score"] == "empty_timeout"))
        });
        Ok(all_saved.then_some(scores))
    }

    /// Score a batch of runs using content-hash caching in `run_scores`.
    /// Spawns the plugin AT MOST ONCE per batch for all uncached runs.
    pub async fn score_runs_batch(
        &self,
        db: &LedgerDb,
        benchmark: &BenchmarkRecord,
        scorer: &ScorerRecord,
        priors: &BTreeMap<String, ItemPrior>,
        control_runs: &[RunWithOutcomes],
        runs: &[RunWithOutcomes],
    ) -> LedgerResult<HashMap<String, CachedScore>> {
        self.score_batch(Some(db), benchmark, scorer, priors, control_runs, runs).await
    }

    // The run-score cache identifies the official model-wide control baseline. Advice
    // with a different baseline must neither read those scores nor replace them.
    pub(crate) async fn score_batch(
        &self,
        cache: Option<&LedgerDb>,
        benchmark: &BenchmarkRecord,
        scorer: &ScorerRecord,
        priors: &BTreeMap<String, ItemPrior>,
        control_runs: &[RunWithOutcomes],
        runs: &[RunWithOutcomes],
    ) -> LedgerResult<HashMap<String, CachedScore>> {
        // A scorer registered from its owner's repo scores nothing until its plugin is installed here.
        if runs.is_empty() || !self.can_score(scorer) {
            return Ok(HashMap::new());
        }

        let plugin_path = self.resolve_plugin_path(scorer)?;
        let plugin_sha256 = Self::hash_file(&plugin_path)?;

        let run_ids: Vec<String> = runs.iter().map(|r| r.run.run_id.clone()).collect();
        let mut scores = match cache {
            Some(db) => db.get_cached_scores(&scorer.scorer_id, &plugin_sha256, &run_ids)?,
            None => HashMap::new(),
        };

        // An official no-output timeout has a ledger-defined score. Check this on cache hits
        // too: a run can be completed again, or the benchmark can change its official scorer.
        let mut uncached = Vec::new();
        let mut zeros = Vec::new();
        for r in runs {
            let id = &r.run.run_id;
            let zero = scorer.scorer_id == benchmark.official_scorer && r.run.status == "ok"
                && r.run.timed_out && r.outcomes.is_empty();
            if let Some(cached) = scores.get(id) {
                if zero == (cached.details["ledger_score"] == "empty_timeout") {
                    continue;
                }
                scores.remove(id);
            }
            if zero {
                let score = CachedScore {
                    run_id: id.clone(), scorer_id: scorer.scorer_id.clone(),
                    plugin_sha256: plugin_sha256.clone(), value: 0.0,
                    details: json!({"ledger_score": "empty_timeout"}), computed_at: now_iso8601(),
                };
                scores.insert(id.clone(), score.clone());
                zeros.push(score);
            } else {
                uncached.push(r);
            }
        }
        if let Some(db) = cache { db.put_cached_scores(&zeros)?; }

        if uncached.is_empty() {
            return Ok(scores);
        }

        let payload = json!({
            "benchmark": {
                "benchmark_id": benchmark.benchmark_id,
                "type": benchmark.bench_type,
                "official_scorer": benchmark.official_scorer,
                "measurement_class": benchmark.measurement_class,
                "current_version": benchmark.current_version,
            },
            "priors": priors,
            "control_runs": control_runs,
            "runs": uncached,
        });
        let input_bytes = serde_json::to_vec(&payload)?;

        let key = self.reuse_batches.then(|| {
            (plugin_path.clone(), format!("{plugin_sha256}:{}", hex::encode(Sha256::digest(&input_bytes))))
        });
        let saved = key.as_ref().and_then(|k| self.answers.batches.lock().unwrap().get(k).cloned());
        let stdout = match saved {
            Some(stdout) => stdout,
            None => {
                // Spawn plugin ONCE for all uncached runs
                self.plugin_spawns.fetch_add(1, Ordering::SeqCst);
                let mut child = Command::new(&plugin_path)
                    .kill_on_drop(true)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|e| {
                        LedgerError::Internal(format!(
                            "failed to spawn scorer plugin {}: {e}",
                            plugin_path.display()
                        ))
                    })?;

                if let Some(mut stdin) = child.stdin.take() {
                    stdin.write_all(&input_bytes).await.map_err(|e| {
                        LedgerError::Internal(format!("failed writing stdin to plugin: {e}"))
                    })?;
                    drop(stdin);
                }

                let output = child.wait_with_output().await.map_err(|e| {
                    LedgerError::Internal(format!("failed waiting on scorer plugin: {e}"))
                })?;

                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    return Err(LedgerError::Internal(format!(
                        "scorer plugin {} exited with {}: {}",
                        plugin_path.display(),
                        output.status,
                        stderr
                    )));
                }

                output.stdout
            }
        };

        let parsed: PluginBatchOutput = serde_json::from_slice(&stdout).map_err(|e| {
            let stdout = String::from_utf8_lossy(&stdout);
            LedgerError::Internal(format!(
                "invalid JSON from scorer plugin {}: {e} (stdout={stdout})",
                plugin_path.display()
            ))
        })?;
        if let Some(key) = key {
            self.answers.batches.lock().unwrap().insert(key, stdout);
        }

        let now = now_iso8601();
        let mut to_cache = Vec::with_capacity(parsed.scores.len());
        for (run_id, entry) in parsed.scores {
            let mut details = entry.details;
            match (entry.floor, entry.ceiling) {
                (Some(f), Some(c)) if f.is_finite() && c.is_finite() && f != c => {
                    if !details.is_object() {
                        details = if details.is_null() { json!({}) } else { json!({ "details": details }) };
                    }
                    details["bounds"] = json!({ "floor": f, "ceiling": c });
                }
                (None, None) if scorer.floor_kind != "data_dependent" => {}
                _ => {
                    return Err(LedgerError::Internal(format!(
                        "scorer plugin {} (floor_kind {}) returned floor {:?} ceiling {:?} for run {run_id}; \
                         a data_dependent scorer must return a finite floor and a different ceiling with every score",
                        plugin_path.display(), scorer.floor_kind, entry.floor, entry.ceiling
                    )));
                }
            }
            let cs = CachedScore {
                run_id: run_id.clone(),
                scorer_id: scorer.scorer_id.clone(),
                plugin_sha256: plugin_sha256.clone(),
                value: entry.value,
                details,
                computed_at: now.clone(),
            };
            scores.insert(run_id, cs.clone());
            to_cache.push(cs);
        }

        if let Some(db) = cache { db.put_cached_scores(&to_cache)?; }
        Ok(scores)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// A plugin that notes every start in `starts` beside it, and says `unit` when asked to describe itself.
    fn write_plugin(dir: &Path, unit: &str) -> PathBuf {
        let path = dir.join("counted.sh");
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> \"$0.starts\"\nif [ \"$1\" = --describe ]; then\n\
             echo '{{\"id\": \"counted\", \"direction\": \"higher\", \"unit\": \"{unit}\", \"floor_kind\": \"none\"}}'\n\
             else\ncat > /dev/null\necho '{{\"scores\": {{}}}}'\nfi\n"
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn starts(plugin: &Path) -> usize {
        std::fs::read_to_string(format!("{}.starts", plugin.display())).unwrap().lines().count()
    }

    #[tokio::test]
    async fn a_plugin_is_asked_to_describe_itself_once_for_each_content() {
        let dir = tempfile::tempdir().unwrap();
        let engine = ScorerEngine::new(dir.path());
        let plugin = write_plugin(dir.path(), "first");
        for _ in 0..2 {
            assert_eq!(engine.describe_plugin(&plugin).await.unwrap().unit, "first");
        }
        assert_eq!(starts(&plugin), 1);
        write_plugin(dir.path(), "second");
        assert_eq!(engine.describe_plugin(&plugin).await.unwrap().unit, "second");
        assert_eq!(starts(&plugin), 2);
    }
}
