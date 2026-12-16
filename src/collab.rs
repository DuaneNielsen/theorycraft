//! Multi-user collaboration features: question discovery, public Forgejo paper dump
//! (hybrid keyword/TF-IDF + citation genealogy search), notable results, and contributor attribution.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use chrono::Utc;
use emcp::db::Value as DbValue;
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::models::{LedgerError, LedgerResult};
use crate::service::{LedgerService, display_name};

macro_rules! args {
    ($($e:expr),* $(,)?) => { &[$(DbValue::from($e)),*] };
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn default_forgejo_base() -> String {
    std::env::var("THEORYCRAFT_FORGEJO_URL")
        .or_else(|_| std::env::var("FORGEJO_BASE_URL"))
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://git.theorycraft.gigamind.io".to_string())
}

fn default_forgejo_org() -> String {
    std::env::var("THEORYCRAFT_FORGEJO_ORG")
        .ok()
        .map(|s| s.trim().trim_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "questions".to_string())
}

fn default_sso_provider() -> Option<String> {
    std::env::var("THEORYCRAFT_SSO_PROVIDER")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| Some("oidc".to_string()))
}

/// Accepts either a JSON array of strings or a comma-separated string (for REST query params).
fn deserialize_string_or_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        Many(Vec<String>),
        One(String),
        Null,
    }
    match Option::<OneOrMany>::deserialize(deserializer)? {
        None | Some(OneOrMany::Null) => Ok(Vec::new()),
        Some(OneOrMany::Many(v)) => Ok(v.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()),
        Some(OneOrMany::One(s)) => Ok(s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()),
    }
}

// ---- Request / Input DTOs ----

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SearchQuestionsReq {
    /// Topic or keywords to search across open research questions, linked benchmarks, and theories.
    #[serde(default)]
    pub query: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SearchPapersReq {
    pub question_id: String,
    /// Keyword/topic query for `hybrid` search mode.
    #[serde(default)]
    pub query: Option<String>,
    /// Search mode: `hybrid` (default, BM25/TF-IDF keyword scoring) or `genealogy` (BFS citation graph walk).
    #[serde(default)]
    pub mode: Option<String>,
    /// Seed paper IDs for `genealogy` mode (comma-separated string on REST or string array on MCP, e.g. `["arxiv:2405.01102"]`).
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    #[schemars(with = "Option<String>")]
    pub seed_paper_ids: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct FetchPaperReq {
    pub question_id: String,
    pub paper_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PaperInput {
    pub paper_id: String,
    pub title: String,
    #[serde(default)]
    pub arxiv_url: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub methods: Option<String>,
    #[serde(default)]
    pub full_text: Option<String>,
    #[serde(default)]
    pub cites: Vec<String>,
    #[serde(default)]
    pub linked_theory_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct AddPapersReq {
    pub papers: Vec<PaperInput>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ListNotableResultsReq {
    /// When true, restrict results to benchmarks owned by the signed-in caller.
    #[serde(default)]
    pub owned_only: Option<bool>,
    /// Optional filter to a single benchmark.
    #[serde(default)]
    pub benchmark_id: Option<String>,
    /// Optional filter to a single model.
    #[serde(default)]
    pub model: Option<String>,
}

// ---- Internal Records ----

#[derive(Debug, Clone)]
pub struct QuestionRepoRecord {
    pub question_id: String,
    pub repo_url: String,
    pub sso_provider: Option<String>,
    pub default_branch: String,
    pub last_commit: Option<String>,
    pub indexed_at: Option<String>,
}

#[derive(Debug, Clone)]
struct PaperRow {
    paper_id: String,
    title: String,
    arxiv_url: Option<String>,
    summary: String,
    methods: String,
    full_text: String,
    cites: Vec<String>,
    linked_theory_id: Option<String>,
    added_by: Option<String>,
    added_at: String,
    commit_sha: Option<String>,
}

fn tokenize(text: &str) -> Vec<String> {
    let all: Vec<String> = text
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(String::from)
        .collect();
    let long: Vec<String> = all.iter().filter(|t| t.len() >= 3).cloned().collect();
    if long.is_empty() { all } else { long }
}

fn deterministic_commit_sha(qid: &str, added_ids: &[String], ts: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(qid.as_bytes());
    hasher.update(b":");
    for id in added_ids {
        hasher.update(id.as_bytes());
        hasher.update(b",");
    }
    hasher.update(ts.as_bytes());
    let digest = hex::encode(hasher.finalize());
    digest[..12].to_string()
}

/// Optional best-effort push of paper index metadata to a configured Forgejo instance.
/// Returns `Some(commit_sha)` if Forgejo accepted the commit, otherwise `None` (caller falls back to local SHA).
async fn try_push_forgejo(qid: &str, added_papers: &[PaperInput], fallback_sha: &str) -> Option<String> {
    let base = std::env::var("THEORYCRAFT_FORGEJO_URL").ok().map(|s| s.trim().trim_end_matches('/').to_string()).filter(|s| !s.is_empty())?;
    let token = std::env::var("THEORYCRAFT_FORGEJO_TOKEN").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())?;
    let org = default_forgejo_org();
    let path = format!("papers/index-{fallback_sha}.json");
    let url = format!("{base}/api/v1/repos/{org}/{qid}/contents/{path}");
    let payload_bytes = serde_json::to_vec_pretty(added_papers).ok()?;
    let encoded = base64_encode(&payload_bytes);
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(5)).build().ok()?;
    let resp = client
        .post(&url)
        .header("Authorization", format!("token {token}"))
        .json(&json!({
            "content": encoded,
            "message": format!("Add {} paper(s) to {qid} dump", added_papers.len()),
            "branch": "main",
        }))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        tracing::warn!(status = %resp.status(), question_id = qid, "Forgejo paper push returned non-success; using local commit SHA");
        return None;
    }
    let body: Value = resp.json().await.ok()?;
    body.pointer("/commit/sha").and_then(Value::as_str).map(String::from)
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

impl LedgerService {
    /// Ensure a `question_repos` row exists for `qid` (auto-initializing the default public Forgejo metadata).
    pub fn ensure_question_repo(&self, qid: &str) -> LedgerResult<QuestionRepoRecord> {
        let qid = crate::db::normalize_id_case(qid.trim(), "Q");
        if self.db.get_question(&qid)?.is_none() {
            return Err(LedgerError::NotFound(format!("unknown question: {qid}")));
        }
        let db = self.db.raw_db();
        if let Some(row) = db.query_optional(
            "SELECT question_id, repo_url, sso_provider, default_branch, last_commit, indexed_at
             FROM question_repos WHERE question_id = ?",
            args![qid.clone()],
        )? {
            return Ok(QuestionRepoRecord {
                question_id: row.get("question_id")?,
                repo_url: row.get("repo_url")?,
                sso_provider: row.get("sso_provider")?,
                default_branch: row.get("default_branch")?,
                last_commit: row.get("last_commit")?,
                indexed_at: row.get("indexed_at")?,
            });
        }
        let repo_url = format!("{}/{}/{}", default_forgejo_base(), default_forgejo_org(), qid);
        let sso = default_sso_provider();
        let now = now_iso();
        db.execute(
            "INSERT INTO question_repos (question_id, repo_url, sso_provider, default_branch, last_commit, indexed_at)
             VALUES (?, ?, ?, 'main', NULL, ?)",
            args![qid.clone(), repo_url.clone(), sso.clone(), now.clone()],
        )?;
        Ok(QuestionRepoRecord {
            question_id: qid,
            repo_url,
            sso_provider: sso,
            default_branch: "main".into(),
            last_commit: None,
            indexed_at: Some(now),
        })
    }

    /// Returns the Forgejo repository URL for a question (auto-initializing if needed).
    pub fn question_repo_url(&self, qid: &str) -> LedgerResult<String> {
        Ok(self.ensure_question_repo(qid)?.repo_url)
    }

    fn load_question_papers(&self, qid: &str) -> LedgerResult<Vec<PaperRow>> {
        let db = self.db.raw_db();
        let rows = db.query(
            "SELECT paper_id, title, arxiv_url, summary, methods, full_text, cites_json, linked_theory_id, added_by, added_at, commit_sha
             FROM question_papers WHERE question_id = ? ORDER BY added_at ASC, paper_id ASC",
            args![qid.to_string()],
        )?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let cites_raw: String = r.get("cites_json")?;
            let cites: Vec<String> = serde_json::from_str(&cites_raw).unwrap_or_default();
            out.push(PaperRow {
                paper_id: r.get("paper_id")?,
                title: r.get("title")?,
                arxiv_url: r.get("arxiv_url")?,
                summary: r.get("summary")?,
                methods: r.get("methods")?,
                full_text: r.get("full_text")?,
                cites,
                linked_theory_id: r.get("linked_theory_id")?,
                added_by: r.get("added_by")?,
                added_at: r.get("added_at")?,
                commit_sha: r.get("commit_sha")?,
            });
        }
        Ok(out)
    }

    /// `search_questions` (`GET /api/v1/questions/search?query=...`)
    pub async fn search_questions(&self, query: Option<&str>) -> LedgerResult<Value> {
        let q_str = query.unwrap_or("").trim();
        let tokens = tokenize(q_str);
        let all_q = self.list_questions(None)?;
        let questions = all_q["questions"].as_array().cloned().unwrap_or_default();
        let mut scored: Vec<(usize, String, Value)> = Vec::new();

        for q in questions {
            let qid = q["question_id"].as_str().unwrap_or_default().to_string();
            let title = q["title"].as_str().unwrap_or_default().to_string();
            let owner = q["owner"].clone();
            let bids: Vec<String> = q["benchmark_ids"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect();

            let mut haystack = format!("{qid} {title}").to_ascii_lowercase();
            for bid in &bids {
                haystack.push(' ');
                haystack.push_str(&bid.to_ascii_lowercase());
                if let Ok(Some(b)) = self.db.get_benchmark(bid) {
                    haystack.push(' ');
                    haystack.push_str(&b.bench_type.to_ascii_lowercase());
                }
            }
            if let Ok(tids) = self.db.theories_of_question(&qid) {
                for tid in tids {
                    if let Ok(Some(t)) = self.db.get_theory(&tid) {
                        haystack.push(' ');
                        haystack.push_str(&t.name.to_ascii_lowercase());
                        haystack.push(' ');
                        haystack.push_str(&t.hypothesis.to_ascii_lowercase());
                    }
                }
            }

            let score = if tokens.is_empty() {
                1
            } else {
                tokens.iter().filter(|t| haystack.contains(t.as_str())).count()
            };
            if score == 0 {
                continue;
            }

            // Determine lead theory across linked benchmarks if any SIGNIFICANT_GAIN exists.
            let (baseline, scoring) = self.db.question_config(&qid)?;
            let mut lead_theory: Option<Value> = None;
            let mut best_delta = f64::NEG_INFINITY;
            for bid in &bids {
                let Some(b) = self.db.get_benchmark(bid)? else { continue };
                let scorer = scoring.get(bid).map(String::as_str);
                let models: Vec<String> = match &baseline {
                    Some(base) => vec![base.model.clone()],
                    None => self.models_with_data(std::slice::from_ref(&b.benchmark_id))?,
                };
                for m in models {
                    if let Ok(ranked) = self.rank_benchmark_filtered(bid, scorer, &m, None, false).await {
                        for row in ranked.rankings {
                            if row.ci.verdict == "SIGNIFICANT_GAIN" {
                                let d = row.ci.delta_signed.unwrap_or(0.0);
                                if d > best_delta {
                                    best_delta = d;
                                    lead_theory = Some(json!({
                                        "theory_id": row.theory_id,
                                        "name": row.name,
                                        "benchmark_id": bid,
                                        "delta_signed": row.ci.delta_signed,
                                        "certified_runs": row.certified_runs,
                                    }));
                                }
                            }
                        }
                    }
                }
            }

            let repo_url = self
                .question_repo_url(&qid)
                .unwrap_or_else(|_| format!("{}/{}/{}", default_forgejo_base(), default_forgejo_org(), qid));
            scored.push((
                score,
                qid.clone(),
                json!({
                    "question_id": qid,
                    "title": title,
                    "owner": owner,
                    "benchmark_ids": bids,
                    "lead_theory": lead_theory,
                    "summary_evidence": format!("Linked benchmarks: {}", bids.join(", ")),
                    "repo_url": repo_url,
                }),
            ));
        }

        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let matches: Vec<Value> = scored.into_iter().map(|(_, _, v)| v).collect();
        Ok(json!({
            "query": q_str,
            "matches": matches,
        }))
    }

    /// `get_question_repo` (`GET /api/v1/questions/{question_id}/repo`)
    pub fn get_question_repo(&self, question_id: &str) -> LedgerResult<Value> {
        let rec = self.ensure_question_repo(question_id)?;
        let papers = self.load_question_papers(&rec.question_id)?;
        Ok(json!({
            "question_id": rec.question_id,
            "repo_url": rec.repo_url,
            "sso_provider": rec.sso_provider,
            "default_branch": rec.default_branch,
            "last_commit": rec.last_commit,
            "indexed_at": rec.indexed_at,
            "paper_count": papers.len(),
            "branches": [rec.default_branch],
        }))
    }

    /// `search_question_papers` (`GET /api/v1/questions/{question_id}/papers/search`)
    pub fn search_question_papers(&self, req: &SearchPapersReq) -> LedgerResult<Value> {
        let rec = self.ensure_question_repo(&req.question_id)?;
        let papers = self.load_question_papers(&rec.question_id)?;
        let mode = req.mode.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("hybrid");
        if mode != "hybrid" && mode != "genealogy" {
            return Err(LedgerError::BadRequest(format!(
                "invalid search mode '{mode}'; expected 'hybrid' or 'genealogy'"
            )));
        }

        let by_id: HashMap<&str, &PaperRow> = papers.iter().map(|p| (p.paper_id.as_str(), p)).collect();
        let mut cited_by_map: HashMap<&str, Vec<&str>> = HashMap::new();
        for p in &papers {
            for c in &p.cites {
                cited_by_map.entry(c.as_str()).or_default().push(p.paper_id.as_str());
            }
        }

        let mut results: Vec<Value> = Vec::new();
        let mut used_seeds: Vec<String> = Vec::new();

        if mode == "genealogy" {
            let seeds: Vec<String> = if !req.seed_paper_ids.is_empty() {
                req.seed_paper_ids.clone()
            } else {
                papers.first().map(|p| vec![p.paper_id.clone()]).unwrap_or_default()
            };
            used_seeds = seeds.clone();

            let mut dist: HashMap<&str, usize> = HashMap::new();
            let mut queue: VecDeque<&str> = VecDeque::new();
            for s in &seeds {
                if let Some((&k, _)) = by_id.get_key_value(s.as_str()) {
                    if !dist.contains_key(k) {
                        dist.insert(k, 0);
                        queue.push_back(k);
                    }
                }
            }
            while let Some(cur) = queue.pop_front() {
                let cur_d = dist[cur];
                if let Some(p) = by_id.get(cur) {
                    for nxt in &p.cites {
                        if let Some((&k, _)) = by_id.get_key_value(nxt.as_str()) {
                            if !dist.contains_key(k) {
                                dist.insert(k, cur_d + 1);
                                queue.push_back(k);
                            }
                        }
                    }
                }
                if let Some(back) = cited_by_map.get(cur) {
                    for &nxt in back {
                        if !dist.contains_key(nxt) {
                            dist.insert(nxt, cur_d + 1);
                            queue.push_back(nxt);
                        }
                    }
                }
            }
            let mut ordered: Vec<(&str, usize)> = dist.into_iter().collect();
            ordered.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(b.0)));
            for (pid, hops) in ordered {
                if let Some(p) = by_id.get(pid) {
                    results.push(json!({
                        "paper_id": p.paper_id,
                        "title": p.title,
                        "arxiv_url": p.arxiv_url,
                        "summary": p.summary,
                        "citation_hops": hops,
                        "linked_theory_id": p.linked_theory_id,
                    }));
                }
            }
        } else {
            let q_str = req.query.as_deref().unwrap_or("").trim();
            let tokens = tokenize(q_str);
            let n_docs = (papers.len() as f64).max(1.0);
            // Document frequency per query token for IDF weighting.
            let mut df: HashMap<&str, usize> = HashMap::new();
            for tok in &tokens {
                let count = papers
                    .iter()
                    .filter(|p| {
                        let hay = format!("{} {} {} {} {}", p.paper_id, p.title, p.summary, p.methods, p.full_text)
                            .to_ascii_lowercase();
                        hay.contains(tok.as_str())
                    })
                    .count();
                df.insert(tok.as_str(), count);
            }

            let mut scored: Vec<(f64, &PaperRow)> = Vec::new();
            for p in &papers {
                if tokens.is_empty() {
                    scored.push((1.0, p));
                    continue;
                }
                let title_l = p.title.to_ascii_lowercase();
                let summary_l = p.summary.to_ascii_lowercase();
                let methods_l = p.methods.to_ascii_lowercase();
                let full_l = p.full_text.to_ascii_lowercase();
                let id_l = p.paper_id.to_ascii_lowercase();
                let mut score = 0.0;
                for tok in &tokens {
                    let doc_freq = *df.get(tok.as_str()).unwrap_or(&0) as f64;
                    let idf = ((n_docs - doc_freq + 0.5) / (doc_freq + 0.5) + 1.0).ln().max(0.1);
                    let tf = (title_l.matches(tok.as_str()).count() as f64) * 3.0
                        + (id_l.matches(tok.as_str()).count() as f64) * 2.0
                        + (summary_l.matches(tok.as_str()).count() as f64) * 2.0
                        + (methods_l.matches(tok.as_str()).count() as f64) * 1.5
                        + (full_l.matches(tok.as_str()).count() as f64) * 1.0;
                    if tf > 0.0 {
                        score += idf * (tf / (tf + 1.2));
                    }
                }
                if score > 0.0 {
                    scored.push((score, p));
                }
            }
            scored.sort_by(|a, b| {
                b.0.partial_cmp(&a.0)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.1.paper_id.cmp(&b.1.paper_id))
            });
            for (sc, p) in scored {
                results.push(json!({
                    "paper_id": p.paper_id,
                    "title": p.title,
                    "arxiv_url": p.arxiv_url,
                    "summary": p.summary,
                    "score": (sc * 10000.0).round() / 10000.0,
                    "citation_hops": Value::Null,
                    "linked_theory_id": p.linked_theory_id,
                }));
            }
        }

        Ok(json!({
            "question_id": rec.question_id,
            "mode": mode,
            "query": req.query,
            "seed_paper_ids": used_seeds,
            "total_matching": results.len(),
            "papers": results,
        }))
    }

    /// `fetch_paper` (`GET /api/v1/questions/{question_id}/papers/{paper_id}`)
    pub fn fetch_paper(&self, question_id: &str, paper_id: &str) -> LedgerResult<Value> {
        let rec = self.ensure_question_repo(question_id)?;
        let papers = self.load_question_papers(&rec.question_id)?;
        let target = papers
            .iter()
            .find(|p| p.paper_id == paper_id.trim())
            .ok_or_else(|| LedgerError::NotFound(format!("unknown paper {} in {}", paper_id, rec.question_id)))?;
        let cited_by: Vec<String> = papers
            .iter()
            .filter(|other| other.cites.iter().any(|c| c == &target.paper_id))
            .map(|other| other.paper_id.clone())
            .collect();
        Ok(json!({
            "question_id": rec.question_id,
            "paper_id": target.paper_id,
            "title": target.title,
            "arxiv_url": target.arxiv_url,
            "summary": target.summary,
            "methods": target.methods,
            "full_text": target.full_text,
            "cites": target.cites,
            "cited_by": cited_by,
            "linked_theory_id": target.linked_theory_id,
            "added_by": target.added_by,
            "added_at": target.added_at,
            "commit_sha": target.commit_sha,
        }))
    }

    /// `add_papers_to_dump` (`POST /api/v1/questions/{question_id}/papers`)
    pub async fn add_papers_to_dump(
        &self,
        question_id: &str,
        req: AddPapersReq,
        caller: Option<&str>,
    ) -> LedgerResult<Value> {
        let rec = self.ensure_question_repo(question_id)?;
        let existing = self.load_question_papers(&rec.question_id)?;
        let mut existing_ids: HashSet<String> = existing.iter().map(|p| p.paper_id.clone()).collect();

        let mut to_add: Vec<PaperInput> = Vec::new();
        let mut skipped_duplicates: Vec<String> = Vec::new();
        for p in req.papers {
            let pid = p.paper_id.trim().to_string();
            if pid.is_empty() {
                return Err(LedgerError::BadRequest("paper_id must be non-empty".into()));
            }
            if existing_ids.contains(&pid) {
                skipped_duplicates.push(pid);
            } else {
                existing_ids.insert(pid.clone());
                let mut clean = p;
                clean.paper_id = pid;
                to_add.push(clean);
            }
        }

        let now = now_iso();
        let added_ids: Vec<String> = to_add.iter().map(|p| p.paper_id.clone()).collect();
        let fallback_sha = if to_add.is_empty() {
            rec.last_commit.clone().unwrap_or_else(|| deterministic_commit_sha(&rec.question_id, &[], &now))
        } else {
            deterministic_commit_sha(&rec.question_id, &added_ids, &now)
        };

        let commit_sha = if !to_add.is_empty() {
            try_push_forgejo(&rec.question_id, &to_add, &fallback_sha)
                .await
                .unwrap_or(fallback_sha)
        } else {
            fallback_sha
        };

        let who = caller.map(String::from);
        let db = self.db.raw_db();
        for p in &to_add {
            let cites_json = serde_json::to_string(&p.cites).unwrap_or_else(|_| "[]".into());
            db.execute(
                "INSERT INTO question_papers (question_id, paper_id, title, arxiv_url, summary, methods, full_text, cites_json, linked_theory_id, added_by, added_at, commit_sha)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                args![
                    rec.question_id.clone(),
                    p.paper_id.clone(),
                    p.title.clone(),
                    p.arxiv_url.clone(),
                    p.summary.clone().unwrap_or_default(),
                    p.methods.clone().unwrap_or_default(),
                    p.full_text.clone().unwrap_or_default(),
                    cites_json,
                    p.linked_theory_id.clone(),
                    who.clone(),
                    now.clone(),
                    commit_sha.clone(),
                ],
            )?;
        }

        db.execute(
            "UPDATE question_repos SET last_commit = ?, indexed_at = ? WHERE question_id = ?",
            args![commit_sha.clone(), now.clone(), rec.question_id.clone()],
        )?;

        let total_papers = existing.len() + to_add.len();
        self.emit(
            "ledger.updated",
            &rec.question_id,
            json!({
                "entity": "question_papers",
                "question_id": rec.question_id,
                "added_count": to_add.len(),
                "total_papers": total_papers,
                "commit_sha": commit_sha,
            }),
        );

        Ok(json!({
            "ok": true,
            "applied": true,
            "question_id": rec.question_id,
            "added_by": who,
            "added_count": to_add.len(),
            "skipped_duplicates": skipped_duplicates,
            "total_papers": total_papers,
            "commit_sha": commit_sha,
        }))
    }

    /// `list_notable_results` (`GET /api/v1/notable-results?owned_only=true&benchmark_id=...`)
    pub async fn list_notable_results(
        &self,
        req: &ListNotableResultsReq,
        caller: Option<&str>,
    ) -> LedgerResult<Value> {
        let owned_only = req.owned_only.unwrap_or(false);
        let benchmarks = self.db.list_benchmarks(Some("active"), None)?;
        let mut results: Vec<Value> = Vec::new();

        for b in benchmarks {
            if let Some(ref filter_bid) = req.benchmark_id {
                if !filter_bid.trim().is_empty() && b.benchmark_id != filter_bid.trim() {
                    continue;
                }
            }
            let b_owner = self.db.benchmark_owner(&b.benchmark_id)?.flatten();
            if owned_only {
                if let Some(who) = caller {
                    if b_owner.as_deref() != Some(who) {
                        continue;
                    }
                }
            }

            let models: Vec<String> = match req.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(m) => vec![m.to_string()],
                None => self.models_with_data(std::slice::from_ref(&b.benchmark_id))?,
            };
            for m in models {
                let Ok(ranked) = self.rank_benchmark_filtered(&b.benchmark_id, None, &m, None, false).await else {
                    continue;
                };
                for row in ranked.rankings {
                    if !row.notable_result {
                        continue;
                    }
                    let theory_runs = self.db.list_runs(
                        Some(&b.benchmark_id),
                        Some(&b.current_version),
                        Some(&m),
                        None,
                        Some(&row.theory_id),
                        Some("ok"),
                        None,
                    )?;
                    let run_ids: Vec<String> = theory_runs.iter().map(|r| r.run_id.clone()).collect();
                    let code_ref = run_ids
                        .first()
                        .and_then(|rid| self.db.run_provenance(rid).ok().flatten())
                        .and_then(|p| {
                            Some(json!({
                                "repo": p.code_repo?,
                                "commit": p.code_commit?,
                                "path": p.code_path,
                            }))
                        });
                    results.push(json!({
                        "badge": "Notable Result",
                        "theory_id": row.theory_id,
                        "name": row.name,
                        "theory_owner": row.theory_owner,
                        "benchmark_id": b.benchmark_id,
                        "benchmark_owner": b_owner,
                        "model": m,
                        "delta": row.ci.delta_signed,
                        "ci90": row.ci.ci90,
                        "code_ref": code_ref,
                        "run_ids": run_ids,
                    }));
                }
            }
        }

        Ok(json!({
            "caller": caller,
            "owned_only": owned_only,
            "notable_results": results,
        }))
    }

    /// `contributor_leaderboard` (`GET /api/v1/contributors/leaderboard?question_id=...`)
    pub async fn contributor_leaderboard(&self, question_id: &str) -> LedgerResult<Value> {
        let qid = crate::db::normalize_id_case(question_id.trim(), "Q");
        if self.db.get_question(&qid)?.is_none() {
            return Err(LedgerError::NotFound(format!("unknown question: {qid}")));
        }
        let linked = self.db.list_question_benchmarks(&qid)?;
        let (baseline, scoring) = self.db.question_config(&qid)?;
        let names = self.db.user_names()?;

        #[derive(Default)]
        struct ContribStats {
            winning_theories_owned: usize,
            certified_wins: usize,
            reproductions_contributed: usize,
            runs_submitted: usize,
        }

        let mut stats: BTreeMap<String, ContribStats> = BTreeMap::new();
        let mut winning_seen: HashSet<(String, String)> = HashSet::new();
        let mut cert_win_seen: HashSet<(String, String)> = HashSet::new();

        for bid in &linked {
            let Some(b) = self.db.get_benchmark(bid)? else { continue };
            let scorer = scoring.get(bid).map(String::as_str);
            let models: Vec<String> = match &baseline {
                Some(base) => vec![base.model.clone()],
                None => self.models_with_data(std::slice::from_ref(&b.benchmark_id))?,
            };
            for m in &models {
                if let Ok(ranked) = self.rank_benchmark_filtered(bid, scorer, m, None, false).await {
                    for row in ranked.rankings {
                        if row.ci.verdict == "SIGNIFICANT_GAIN" {
                            if let Some(ref owner) = row.theory_owner {
                                let key = (owner.clone(), row.theory_id.clone());
                                if winning_seen.insert(key.clone()) {
                                    stats.entry(owner.clone()).or_default().winning_theories_owned += 1;
                                }
                                if row.certified_runs > 0 && cert_win_seen.insert(key) {
                                    stats.entry(owner.clone()).or_default().certified_wins += 1;
                                }
                            }
                        }
                    }
                }
            }
            let ok_runs = self.db.list_runs(Some(bid), Some(&b.current_version), None, None, None, Some("ok"), None)?;
            let certs = self.db.run_certifications(bid)?;
            for r in ok_runs {
                if let Some(ref who) = r.submitted_by {
                    stats.entry(who.clone()).or_default().runs_submitted += 1;
                }
                if let Some(Some(rep)) = certs.get(&r.run_id).map(|c| &c.1) {
                    stats.entry(rep.clone()).or_default().reproductions_contributed += 1;
                }
            }
        }

        let mut rows: Vec<(String, ContribStats)> = stats.into_iter().collect();
        rows.sort_by(|a, b| {
            b.1.certified_wins
                .cmp(&a.1.certified_wins)
                .then_with(|| b.1.winning_theories_owned.cmp(&a.1.winning_theories_owned))
                .then_with(|| b.1.reproductions_contributed.cmp(&a.1.reproductions_contributed))
                .then_with(|| b.1.runs_submitted.cmp(&a.1.runs_submitted))
                .then_with(|| a.0.cmp(&b.0))
        });

        let contributors: Vec<Value> = rows
            .into_iter()
            .map(|(handle, st)| {
                json!({
                    "contributor": handle,
                    "display_name": display_name(&names, &handle),
                    "winning_theories_owned": st.winning_theories_owned,
                    "certified_wins": st.certified_wins,
                    "reproductions_contributed": st.reproductions_contributed,
                    "runs_submitted": st.runs_submitted,
                })
            })
            .collect();

        Ok(json!({
            "question_id": qid,
            "contributors": contributors,
        }))
    }

    /// Checks whether a theory just achieved an uncertified `SIGNIFICANT_GAIN` on `(benchmark_id, model)`.
    /// If so, emits a `benchmark.notable_result` SSE event and returns the notable event payload.
    pub async fn check_and_emit_notable_result(
        &self,
        benchmark_id: &str,
        model: &str,
        theory_id: &str,
    ) -> Option<Value> {
        let ranked = self.rank_benchmark_filtered(benchmark_id, None, model, None, false).await.ok()?;
        let row = ranked.rankings.into_iter().find(|r| r.theory_id == theory_id)?;
        if !row.notable_result {
            return None;
        }
        let benchmark_owner = self.db.benchmark_owner(benchmark_id).ok().flatten().flatten();
        let payload = json!({
            "benchmark_id": benchmark_id,
            "benchmark_owner": benchmark_owner,
            "theory_id": row.theory_id,
            "theory_owner": row.theory_owner,
            "model": model,
            "delta": row.ci.delta_signed,
            "badge": "Notable Result",
        });
        self.emit("benchmark.notable_result", benchmark_id, payload.clone());
        Some(payload)
    }

    /// Helper for `question_answer`: collects `supporting_evidence`, `contributors`, and `notable_results`
    /// across a question's linked benchmarks.
    pub async fn question_collab_summary(
        &self,
        qid: &str,
        question_owner: Option<&str>,
        benchmark_ids: &[String],
    ) -> LedgerResult<(Vec<Value>, Vec<String>, Vec<Value>)> {
        let (baseline, scoring) = self.db.question_config(qid)?;
        let mut evidence: Vec<Value> = Vec::new();
        let mut notable_results: Vec<Value> = Vec::new();
        let mut contributors: BTreeSet<String> = BTreeSet::new();

        if let Some(o) = question_owner {
            if !o.is_empty() {
                contributors.insert(o.to_string());
            }
        }

        for bid in benchmark_ids {
            let Some(b) = self.db.get_benchmark(bid)? else { continue };
            let b_owner = self.db.benchmark_owner(bid)?.flatten();
            if let Some(ref bo) = b_owner {
                contributors.insert(bo.clone());
            }
            let scorer = scoring.get(bid).map(String::as_str);
            let models: Vec<String> = match &baseline {
                Some(base) => vec![base.model.clone()],
                None => self.models_with_data(std::slice::from_ref(&b.benchmark_id))?,
            };
            for m in models {
                if let Ok(ranked) = self.rank_benchmark_filtered(bid, scorer, &m, None, false).await {
                    for row in ranked.rankings {
                        if let Some(ref to) = row.theory_owner {
                            contributors.insert(to.clone());
                        }
                        for c in &row.contributors {
                            contributors.insert(c.clone());
                        }
                        for rep in &row.reproduced_by {
                            contributors.insert(rep.clone());
                        }
                        if row.ci.verdict == "SIGNIFICANT_GAIN" {
                            evidence.push(json!({
                                "benchmark_id": bid,
                                "model": m,
                                "theory_id": row.theory_id,
                                "name": row.name,
                                "theory_owner": row.theory_owner,
                                "delta_signed": row.ci.delta_signed,
                                "ci90": row.ci.ci90,
                                "certified_runs": row.certified_runs,
                                "notable_result": row.notable_result,
                            }));
                        }
                        if row.notable_result {
                            notable_results.push(json!({
                                "badge": "Notable Result",
                                "theory_id": row.theory_id,
                                "theory_owner": row.theory_owner,
                                "benchmark_id": bid,
                                "benchmark_owner": b_owner,
                                "delta": row.ci.delta_signed,
                            }));
                        }
                    }
                }
            }
        }

        Ok((evidence, contributors.into_iter().collect(), notable_results))
    }
}
