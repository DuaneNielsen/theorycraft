//! Multi-user collaboration features: question discovery, public Forgejo paper dump
//! (hybrid keyword/TF-IDF + citation genealogy search), notable results, and contributor attribution.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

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
    crate::clock::now_rfc3339_millis()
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

/// Where a question's repo is when none is recorded for it.
pub(crate) fn default_question_repo_url(question_id: &str) -> String {
    format!("{}/{}/{question_id}", default_forgejo_base(), default_forgejo_org())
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
    source: String,
    fork_owner: Option<String>,
    repo_url: String,
    default_branch: String,
    path: Option<String>,
    url: String,
}

/// Summary metadata for a Forgejo fork of a question repository.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForkSummary {
    pub owner: String,
    pub repo_url: String,
    pub default_branch: String,
    pub commit: Option<String>,
    pub updated_at: Option<String>,
    pub extra_files_count: usize,
}

/// A new or modified research file discovered in a Forgejo fork (never duplicating unchanged main files).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForkFileEntry {
    pub path: String,
    pub sha: String,
    /// `"added"` if absent from main, or `"modified"` if the git blob SHA differs from main.
    pub status: String,
    pub source: String,
    pub fork_owner: String,
    pub repo_url: String,
    pub default_branch: String,
    pub commit: Option<String>,
    pub url: String,
}

/// A paper or research note parsed from a new or modified file in a Forgejo fork.
#[derive(Debug, Clone)]
pub struct ForkPaperRow {
    pub paper_id: String,
    pub title: String,
    pub arxiv_url: Option<String>,
    pub summary: String,
    pub methods: String,
    pub full_text: String,
    pub cites: Vec<String>,
    pub linked_theory_id: Option<String>,
    pub added_by: Option<String>,
    pub added_at: String,
    pub commit_sha: Option<String>,
    pub fork_owner: String,
    pub repo_url: String,
    pub default_branch: String,
    pub path: String,
    pub blob_sha: String,
    pub url: String,
}

/// Aggregated result of querying Forgejo for forks of a question repository.
#[derive(Debug, Clone, Default)]
pub struct ForkDiscovery {
    pub forks: Vec<ForkSummary>,
    pub fork_files: Vec<ForkFileEntry>,
    pub fork_papers: Vec<ForkPaperRow>,
}

const FORGEJO_FORKS_PAGE_LIMIT: usize = 50;
const FORGEJO_HTTP_TIMEOUT_SECS: u64 = 5;
const MAX_FORK_FILE_BYTES: usize = 256 * 1024;
const MAX_FORK_FILES_PER_FORK: usize = 100;
const MAX_FORK_FULL_TEXT_BYTES: usize = 64 * 1024;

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

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.is_empty() {
        return Some(Vec::new());
    }
    if clean.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for chunk in clean.chunks(4) {
        let a = val(chunk[0])? as u32;
        let b = val(chunk[1])? as u32;
        let c_pad = chunk[2] == b'=';
        let d_pad = chunk[3] == b'=';
        let c = if c_pad { 0 } else { val(chunk[2])? as u32 };
        let d = if d_pad { 0 } else { val(chunk[3])? as u32 };
        let triple = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((triple >> 16) & 0xff) as u8);
        if !c_pad {
            out.push(((triple >> 8) & 0xff) as u8);
        }
        if !d_pad {
            out.push((triple & 0xff) as u8);
        }
    }
    Some(out)
}

fn encode_url_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for b in seg.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn encode_url_path(path: &str) -> String {
    path.split('/').map(encode_url_segment).collect::<Vec<_>>().join("/")
}

pub(crate) fn configured_forgejo_base() -> Option<String> {
    std::env::var("THEORYCRAFT_FORGEJO_URL")
        .or_else(|_| std::env::var("FORGEJO_BASE_URL"))
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .map(|s| s.strip_suffix("/api/v1").unwrap_or(&s).trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
}

fn configured_forgejo_token() -> Option<String> {
    std::env::var("THEORYCRAFT_FORGEJO_TOKEN")
        .or_else(|_| std::env::var("THEORYCRAFT_FORGEJO_ADMIN_TOKEN"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Parses `{base}/{owner}/{repo}[.git]` against `configured_base`, returning `Some((owner, repo))`
/// when `repo_url` points at that Forgejo instance.
pub fn parse_forgejo_repo_url(repo_url: &str, configured_base: &str) -> Option<(String, String)> {
    let base = configured_base.trim().trim_end_matches('/');
    let url = repo_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return None;
    }
    let rest = url.strip_prefix(base)?.strip_prefix('/')?;
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let mut parts = rest.split('/');
    let owner = parts.next()?.trim();
    let repo = parts.next()?.trim();
    if parts.next().is_some() || owner.is_empty() || repo.is_empty() {
        return None;
    }
    if owner.contains("..")
        || repo.contains("..")
        || owner.contains('?')
        || repo.contains('?')
        || owner.contains('#')
        || repo.contains('#')
    {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

fn is_hidden_path(path: &str) -> bool {
    path.split('/').any(|seg| seg.is_empty() || seg.starts_with('.'))
}

fn is_paper_or_research_file(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    if lower.starts_with("papers/") || lower.starts_with("research/") || lower.starts_with("notes/") {
        return true;
    }
    lower.ends_with(".json") || lower.ends_with(".md") || lower.ends_with(".txt") || lower.ends_with(".rst") || lower.ends_with(".pdf")
}

fn is_text_research_ext(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".json") || lower.ends_with(".md") || lower.ends_with(".txt") || lower.ends_with(".rst")
}

async fn forgejo_get_json(client: &reqwest::Client, url: &str, token: Option<&str>) -> Option<Value> {
    let mut req = client.get(url);
    if let Some(tok) = token {
        req = req.header("Authorization", format!("token {tok}"));
    }
    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(url = %url, error = %e, "Forgejo fork-aware GET failed; falling back gracefully");
            return None;
        }
    };
    if !resp.status().is_success() {
        if resp.status() != reqwest::StatusCode::NOT_FOUND {
            tracing::warn!(url = %url, status = %resp.status(), "Forgejo fork-aware GET returned non-success");
        }
        return None;
    }
    resp.json::<Value>().await.ok()
}

struct TreeBlob {
    path: String,
    sha: String,
    size: usize,
}

async fn fetch_repo_tree(
    client: &reqwest::Client,
    base_url: &str,
    owner: &str,
    repo: &str,
    branch: &str,
    token: Option<&str>,
) -> (Option<String>, Vec<TreeBlob>) {
    let url = format!(
        "{}/api/v1/repos/{}/{}/git/trees/{}?recursive=1",
        base_url.trim_end_matches('/'),
        encode_url_segment(owner),
        encode_url_segment(repo),
        encode_url_segment(branch),
    );
    let Some(body) = forgejo_get_json(client, &url, token).await else {
        return (None, Vec::new());
    };
    let commit_sha = body["sha"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    let mut blobs = Vec::new();
    if let Some(entries) = body["tree"].as_array() {
        for entry in entries {
            let kind = entry["type"].as_str().unwrap_or("blob");
            if kind != "blob" {
                continue;
            }
            let Some(path) = entry["path"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            if is_hidden_path(path) {
                continue;
            }
            let Some(sha) = entry["sha"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let size = entry["size"].as_u64().unwrap_or(0) as usize;
            blobs.push(TreeBlob {
                path: path.to_string(),
                sha: sha.to_string(),
                size,
            });
        }
    }
    (commit_sha, blobs)
}

async fn fetch_file_text(
    client: &reqwest::Client,
    base_url: &str,
    owner: &str,
    repo: &str,
    branch: &str,
    path: &str,
    token: Option<&str>,
) -> Option<String> {
    let url = format!(
        "{}/api/v1/repos/{}/{}/contents/{}?ref={}",
        base_url.trim_end_matches('/'),
        encode_url_segment(owner),
        encode_url_segment(repo),
        encode_url_path(path),
        encode_url_segment(branch),
    );
    let body = forgejo_get_json(client, &url, token).await?;
    let content_raw = body["content"].as_str()?;
    let encoding = body["encoding"].as_str().unwrap_or("base64");
    let bytes = if encoding.eq_ignore_ascii_case("base64") {
        base64_decode(content_raw)?
    } else {
        content_raw.as_bytes().to_vec()
    };
    if bytes.len() > MAX_FORK_FILE_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn stem_title(path: &str) -> String {
    let file = path.rsplit('/').next().unwrap_or(path);
    let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
    stem.replace(['-', '_'], " ").trim().to_string()
}

fn parse_fork_file_papers(
    fork_owner: &str,
    repo_url: &str,
    default_branch: &str,
    commit_sha: Option<&str>,
    updated_at: Option<&str>,
    path: &str,
    blob_sha: &str,
    file_url: &str,
    text: Option<&str>,
) -> Vec<ForkPaperRow> {
    let added_at = updated_at.unwrap_or("").to_string();
    let make_from_input = |p: PaperInput| ForkPaperRow {
        paper_id: p.paper_id.trim().to_string(),
        title: p.title,
        arxiv_url: p.arxiv_url,
        summary: p.summary.unwrap_or_default(),
        methods: p.methods.unwrap_or_default(),
        full_text: p.full_text.unwrap_or_default(),
        cites: p.cites,
        linked_theory_id: p.linked_theory_id,
        added_by: Some(fork_owner.to_string()),
        added_at: added_at.clone(),
        commit_sha: commit_sha.map(String::from),
        fork_owner: fork_owner.to_string(),
        repo_url: repo_url.to_string(),
        default_branch: default_branch.to_string(),
        path: path.to_string(),
        blob_sha: blob_sha.to_string(),
        url: file_url.to_string(),
    };

    if let Some(body) = text {
        if path.to_ascii_lowercase().ends_with(".json") {
            if let Ok(list) = serde_json::from_str::<Vec<PaperInput>>(body) {
                let parsed: Vec<ForkPaperRow> = list
                    .into_iter()
                    .filter(|p| !p.paper_id.trim().is_empty())
                    .map(make_from_input)
                    .collect();
                if !parsed.is_empty() {
                    return parsed;
                }
            }
            if let Ok(single) = serde_json::from_str::<PaperInput>(body) {
                if !single.paper_id.trim().is_empty() {
                    return vec![make_from_input(single)];
                }
            }
            #[derive(Deserialize)]
            struct PapersWrapper {
                papers: Vec<PaperInput>,
            }
            if let Ok(wrapped) = serde_json::from_str::<PapersWrapper>(body) {
                let parsed: Vec<ForkPaperRow> = wrapped
                    .papers
                    .into_iter()
                    .filter(|p| !p.paper_id.trim().is_empty())
                    .map(make_from_input)
                    .collect();
                if !parsed.is_empty() {
                    return parsed;
                }
            }
        }

        // Markdown / text / fallback research note
        let mut title = String::new();
        let mut summary_lines = Vec::new();
        for line in body.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                if !summary_lines.is_empty() {
                    break;
                }
                continue;
            }
            if title.is_empty() && trimmed.starts_with('#') {
                let heading = trimmed.trim_start_matches('#').trim();
                if !heading.is_empty() {
                    title = heading.to_string();
                    continue;
                }
            }
            summary_lines.push(trimmed);
            if summary_lines.iter().map(|l| l.len()).sum::<usize>() >= 320 {
                break;
            }
        }
        if title.is_empty() {
            title = stem_title(path);
        }
        let summary_joined = summary_lines.join(" ");
        let summary: String = summary_joined.chars().take(400).collect();
        let full_text: String = body.chars().take(MAX_FORK_FULL_TEXT_BYTES).collect();
        return vec![ForkPaperRow {
            paper_id: format!("fork:{fork_owner}/{path}"),
            title,
            arxiv_url: None,
            summary,
            methods: String::new(),
            full_text,
            cites: Vec::new(),
            linked_theory_id: None,
            added_by: Some(fork_owner.to_string()),
            added_at,
            commit_sha: commit_sha.map(String::from),
            fork_owner: fork_owner.to_string(),
            repo_url: repo_url.to_string(),
            default_branch: default_branch.to_string(),
            path: path.to_string(),
            blob_sha: blob_sha.to_string(),
            url: file_url.to_string(),
        }];
    }

    // Non-text or unfetched file (e.g. PDF) under papers/ or research/
    vec![ForkPaperRow {
        paper_id: format!("fork:{fork_owner}/{path}"),
        title: stem_title(path),
        arxiv_url: None,
        summary: format!("Unmerged fork contribution at {path} in {fork_owner}'s fork."),
        methods: String::new(),
        full_text: String::new(),
        cites: Vec::new(),
        linked_theory_id: None,
        added_by: Some(fork_owner.to_string()),
        added_at,
        commit_sha: commit_sha.map(String::from),
        fork_owner: fork_owner.to_string(),
        repo_url: repo_url.to_string(),
        default_branch: default_branch.to_string(),
        path: path.to_string(),
        blob_sha: blob_sha.to_string(),
        url: file_url.to_string(),
    }]
}

/// Query Forgejo for forks of `{owner}/{repo}`, compare each fork's file tree against main by
/// `(path, git_blob_sha)`, and return fork summaries, new/modified fork files, and parsed fork papers.
/// Gracefully returns an empty `ForkDiscovery` if Forgejo is unreachable or has no forks.
pub async fn discover_forgejo_forks(
    base_url: &str,
    owner: &str,
    repo: &str,
    main_branch: &str,
    token: Option<&str>,
) -> ForkDiscovery {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return ForkDiscovery::default();
    }
    let Ok(client) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(FORGEJO_HTTP_TIMEOUT_SECS))
        .build()
    else {
        return ForkDiscovery::default();
    };

    let forks_url = format!(
        "{base}/api/v1/repos/{}/{}/forks?limit={FORGEJO_FORKS_PAGE_LIMIT}&page=1",
        encode_url_segment(owner),
        encode_url_segment(repo),
    );
    let Some(forks_json) = forgejo_get_json(&client, &forks_url, token).await else {
        return ForkDiscovery::default();
    };
    let Some(raw_forks) = forks_json.as_array() else {
        return ForkDiscovery::default();
    };
    if raw_forks.is_empty() {
        return ForkDiscovery::default();
    }

    // Fetch main repo tree once so identical (path, blob_sha) files in forks are deduplicated cleanly.
    let (_main_sha, main_blobs_vec) = fetch_repo_tree(&client, base, owner, repo, main_branch, token).await;
    let main_blobs: HashMap<String, String> = main_blobs_vec.into_iter().map(|b| (b.path, b.sha)).collect();

    struct ParsedFork {
        owner: String,
        name: String,
        repo_url: String,
        default_branch: String,
        updated_at: Option<String>,
    }

    let mut parsed_forks: Vec<ParsedFork> = raw_forks
        .iter()
        .take(FORGEJO_FORKS_PAGE_LIMIT)
        .filter_map(|f| {
            let f_owner = f
                .pointer("/owner/login")
                .or_else(|| f.pointer("/owner/username"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?
                .to_string();
            let f_name = f["name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(repo)
                .to_string();
            let f_url = f["html_url"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.trim_end_matches('/').to_string())
                .unwrap_or_else(|| format!("{base}/{f_owner}/{f_name}"));
            let f_branch = f["default_branch"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(main_branch)
                .to_string();
            let updated_at = f["updated_at"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
            Some(ParsedFork {
                owner: f_owner,
                name: f_name,
                repo_url: f_url,
                default_branch: f_branch,
                updated_at,
            })
        })
        .collect();
    parsed_forks.sort_by(|a, b| a.owner.cmp(&b.owner).then_with(|| a.name.cmp(&b.name)));

    let mut discovery = ForkDiscovery::default();
    for fk in parsed_forks {
        let (fork_commit, fork_blobs) = fetch_repo_tree(&client, base, &fk.owner, &fk.name, &fk.default_branch, token).await;
        let mut extra_blobs: Vec<(TreeBlob, &'static str)> = Vec::new();
        for blob in fork_blobs {
            match main_blobs.get(&blob.path) {
                Some(main_sha) if main_sha == &blob.sha => {
                    // Identical to main (same path + git blob SHA) -> do not duplicate!
                    continue;
                }
                Some(_) => extra_blobs.push((blob, "modified")),
                None => extra_blobs.push((blob, "added")),
            }
        }
        extra_blobs.sort_by(|a, b| a.0.path.cmp(&b.0.path));

        discovery.forks.push(ForkSummary {
            owner: fk.owner.clone(),
            repo_url: fk.repo_url.clone(),
            default_branch: fk.default_branch.clone(),
            commit: fork_commit.clone(),
            updated_at: fk.updated_at.clone(),
            extra_files_count: extra_blobs.len(),
        });

        for (blob, status) in extra_blobs.into_iter().take(MAX_FORK_FILES_PER_FORK) {
            let file_url = format!(
                "{}/src/branch/{}/{}",
                fk.repo_url.trim_end_matches('/'),
                encode_url_segment(&fk.default_branch),
                encode_url_path(&blob.path),
            );
            discovery.fork_files.push(ForkFileEntry {
                path: blob.path.clone(),
                sha: blob.sha.clone(),
                status: status.to_string(),
                source: "fork".to_string(),
                fork_owner: fk.owner.clone(),
                repo_url: fk.repo_url.clone(),
                default_branch: fk.default_branch.clone(),
                commit: fork_commit.clone(),
                url: file_url.clone(),
            });

            if is_paper_or_research_file(&blob.path) {
                let text = if is_text_research_ext(&blob.path) && blob.size <= MAX_FORK_FILE_BYTES {
                    fetch_file_text(&client, base, &fk.owner, &fk.name, &fk.default_branch, &blob.path, token).await
                } else {
                    None
                };
                let parsed = parse_fork_file_papers(
                    &fk.owner,
                    &fk.repo_url,
                    &fk.default_branch,
                    fork_commit.as_deref(),
                    fk.updated_at.as_deref(),
                    &blob.path,
                    &blob.sha,
                    &file_url,
                    text.as_deref(),
                );
                discovery.fork_papers.extend(parsed);
            }
        }
    }

    discovery
}

async fn discover_forks_for_question_repo(rec: &QuestionRepoRecord) -> ForkDiscovery {
    let Some(base) = configured_forgejo_base() else {
        return ForkDiscovery::default();
    };
    let Some((owner, repo)) = parse_forgejo_repo_url(&rec.repo_url, &base) else {
        return ForkDiscovery::default();
    };
    let token = configured_forgejo_token();
    discover_forgejo_forks(&base, &owner, &repo, &rec.default_branch, token.as_deref()).await
}

impl LedgerService {
    /// The question's repo as recorded, or as it would be recorded now. Writes nothing: `indexed_at` is none when no row is there.
    pub fn question_repo_record(&self, qid: &str) -> LedgerResult<QuestionRepoRecord> {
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
        Ok(QuestionRepoRecord {
            repo_url: default_question_repo_url(&qid),
            question_id: qid,
            sso_provider: default_sso_provider(),
            default_branch: "main".into(),
            last_commit: None,
            indexed_at: None,
        })
    }

    /// Ensure a `question_repos` row exists for `qid` (auto-initializing the default public Forgejo metadata).
    pub fn ensure_question_repo(&self, qid: &str) -> LedgerResult<QuestionRepoRecord> {
        let mut rec = self.question_repo_record(qid)?;
        // a row always has its time
        if rec.indexed_at.is_none() {
            let now = now_iso();
            self.db.raw_db().execute(
                "INSERT INTO question_repos (question_id, repo_url, sso_provider, default_branch, last_commit, indexed_at)
                 VALUES (?, ?, ?, 'main', NULL, ?)
                 ON CONFLICT (question_id) DO NOTHING",
                args![rec.question_id.clone(), rec.repo_url.clone(), rec.sso_provider.clone(), now.clone()],
            )?;
            rec.indexed_at = Some(now);
        }
        Ok(rec)
    }

    /// Returns the Forgejo repository URL for a question (auto-initializing if needed).
    pub fn question_repo_url(&self, qid: &str) -> LedgerResult<String> {
        Ok(self.ensure_question_repo(qid)?.repo_url)
    }

    fn load_question_papers(&self, rec: &QuestionRepoRecord) -> LedgerResult<Vec<PaperRow>> {
        let db = self.db.raw_db();
        let rows = db.query(
            "SELECT paper_id, title, arxiv_url, summary, methods, full_text, cites_json, linked_theory_id, added_by, added_at, commit_sha
             FROM question_papers WHERE question_id = ? ORDER BY added_at ASC, paper_id ASC",
            args![rec.question_id.clone()],
        )?;
        let default_url = format!(
            "{}/src/branch/{}",
            rec.repo_url.trim_end_matches('/'),
            encode_url_segment(&rec.default_branch)
        );
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let cites_raw: String = r.get("cites_json")?;
            let cites: Vec<String> = serde_json::from_str(&cites_raw).unwrap_or_default();
            let commit_sha: Option<String> = r.get("commit_sha")?;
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
                commit_sha: commit_sha.or_else(|| rec.last_commit.clone()),
                source: "main".to_string(),
                fork_owner: None,
                repo_url: rec.repo_url.clone(),
                default_branch: rec.default_branch.clone(),
                path: None,
                url: default_url.clone(),
            });
        }
        Ok(out)
    }

    fn merge_fork_papers(main_papers: &[PaperRow], fork_papers: Vec<ForkPaperRow>) -> Vec<PaperRow> {
        let mut merged = main_papers.to_vec();
        for fp in fork_papers {
            // Avoid duplicating a paper already identical to main (same paper_id & content).
            let duplicate_of_main = main_papers.iter().any(|mp| {
                mp.paper_id == fp.paper_id
                    && mp.title == fp.title
                    && mp.summary == fp.summary
                    && mp.methods == fp.methods
                    && mp.full_text == fp.full_text
            });
            if duplicate_of_main {
                continue;
            }
            merged.push(PaperRow {
                paper_id: fp.paper_id,
                title: fp.title,
                arxiv_url: fp.arxiv_url,
                summary: fp.summary,
                methods: fp.methods,
                full_text: fp.full_text,
                cites: fp.cites,
                linked_theory_id: fp.linked_theory_id,
                added_by: fp.added_by,
                added_at: fp.added_at,
                commit_sha: fp.commit_sha,
                source: "fork".to_string(),
                fork_owner: Some(fp.fork_owner),
                repo_url: fp.repo_url,
                default_branch: fp.default_branch,
                path: Some(fp.path),
                url: fp.url,
            });
        }
        merged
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
            if let Ok(tids) = self.db.ranked_theories(&qid) {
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
            let own = self.db.ranked_theories(&qid)?;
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
                        for row in ranked.rankings.into_iter().filter(|r| own.contains(&r.theory_id)) {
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
                .unwrap_or_else(|_| default_question_repo_url(&qid));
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
    pub async fn get_question_repo(&self, question_id: &str) -> LedgerResult<Value> {
        let rec = self.question_repo_record(question_id)?;
        let papers = self.load_question_papers(&rec)?;
        let (discovery, (exists, note)) = tokio::join!(discover_forks_for_question_repo(&rec), crate::question_repo::look(&rec));
        let fork_papers_count = discovery.fork_papers.len();
        let mut out = json!({
            "question_id": rec.question_id,
            "repo_url": rec.repo_url,
            "repo_exists": exists,
            "sso_provider": rec.sso_provider,
            "default_branch": rec.default_branch,
            "last_commit": rec.last_commit,
            "indexed_at": rec.indexed_at,
            "paper_count": papers.len(),
            "branches": [rec.default_branch],
            "forks": discovery.forks,
            "fork_files": discovery.fork_files,
            "fork_papers_count": fork_papers_count,
        });
        if let Some(note) = note {
            out["repo_note"] = json!(note);
        }
        Ok(out)
    }

    /// `search_question_papers` (`GET /api/v1/questions/{question_id}/papers/search`)
    pub async fn search_question_papers(&self, req: &SearchPapersReq) -> LedgerResult<Value> {
        let rec = self.ensure_question_repo(&req.question_id)?;
        let main_papers = self.load_question_papers(&rec)?;
        let mode = req.mode.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("hybrid");
        if mode != "hybrid" && mode != "genealogy" {
            return Err(LedgerError::BadRequest(format!(
                "invalid search mode '{mode}'; expected 'hybrid' or 'genealogy'"
            )));
        }

        let discovery = discover_forks_for_question_repo(&rec).await;
        let papers = Self::merge_fork_papers(&main_papers, discovery.fork_papers);

        let mut by_id: HashMap<&str, Vec<usize>> = HashMap::new();
        let mut cited_by_map: HashMap<&str, Vec<usize>> = HashMap::new();
        for (idx, p) in papers.iter().enumerate() {
            by_id.entry(p.paper_id.as_str()).or_default().push(idx);
            for c in &p.cites {
                cited_by_map.entry(c.as_str()).or_default().push(idx);
            }
        }

        let mut results: Vec<Value> = Vec::new();
        let mut used_seeds: Vec<String> = Vec::new();
        let mut main_matching: usize = 0;
        let mut fork_matching: usize = 0;

        if mode == "genealogy" {
            let seeds: Vec<String> = if !req.seed_paper_ids.is_empty() {
                req.seed_paper_ids.clone()
            } else {
                papers.first().map(|p| vec![p.paper_id.clone()]).unwrap_or_default()
            };
            used_seeds = seeds.clone();

            let mut dist: HashMap<usize, usize> = HashMap::new();
            let mut queue: VecDeque<usize> = VecDeque::new();
            for s in &seeds {
                if let Some(idxs) = by_id.get(s.as_str()) {
                    for &idx in idxs {
                        if !dist.contains_key(&idx) {
                            dist.insert(idx, 0);
                            queue.push_back(idx);
                        }
                    }
                }
            }
            while let Some(cur) = queue.pop_front() {
                let cur_d = dist[&cur];
                let p = &papers[cur];
                for nxt in &p.cites {
                    if let Some(idxs) = by_id.get(nxt.as_str()) {
                        for &n_idx in idxs {
                            if !dist.contains_key(&n_idx) {
                                dist.insert(n_idx, cur_d + 1);
                                queue.push_back(n_idx);
                            }
                        }
                    }
                }
                if let Some(back) = cited_by_map.get(p.paper_id.as_str()) {
                    for &n_idx in back {
                        if !dist.contains_key(&n_idx) {
                            dist.insert(n_idx, cur_d + 1);
                            queue.push_back(n_idx);
                        }
                    }
                }
            }
            let mut ordered: Vec<(usize, usize)> = dist.into_iter().collect();
            ordered.sort_by(|a, b| {
                a.1.cmp(&b.1)
                    .then_with(|| papers[a.0].source.cmp(&papers[b.0].source).reverse())
                    .then_with(|| papers[a.0].paper_id.cmp(&papers[b.0].paper_id))
                    .then_with(|| papers[a.0].fork_owner.cmp(&papers[b.0].fork_owner))
            });
            for (idx, hops) in ordered {
                let p = &papers[idx];
                if p.source == "fork" {
                    fork_matching += 1;
                } else {
                    main_matching += 1;
                }
                results.push(json!({
                    "paper_id": p.paper_id,
                    "title": p.title,
                    "arxiv_url": p.arxiv_url,
                    "summary": p.summary,
                    "citation_hops": hops,
                    "linked_theory_id": p.linked_theory_id,
                    "source": p.source,
                    "fork_owner": p.fork_owner,
                    "repo_url": p.repo_url,
                    "default_branch": p.default_branch,
                    "commit": p.commit_sha,
                    "path": p.path,
                    "url": p.url,
                }));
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
                    .then_with(|| b.1.source.cmp(&a.1.source))
                    .then_with(|| a.1.paper_id.cmp(&b.1.paper_id))
                    .then_with(|| a.1.fork_owner.cmp(&b.1.fork_owner))
            });
            for (sc, p) in scored {
                if p.source == "fork" {
                    fork_matching += 1;
                } else {
                    main_matching += 1;
                }
                results.push(json!({
                    "paper_id": p.paper_id,
                    "title": p.title,
                    "arxiv_url": p.arxiv_url,
                    "summary": p.summary,
                    "score": (sc * 10000.0).round() / 10000.0,
                    "citation_hops": Value::Null,
                    "linked_theory_id": p.linked_theory_id,
                    "source": p.source,
                    "fork_owner": p.fork_owner,
                    "repo_url": p.repo_url,
                    "default_branch": p.default_branch,
                    "commit": p.commit_sha,
                    "path": p.path,
                    "url": p.url,
                }));
            }
        }

        Ok(json!({
            "question_id": rec.question_id,
            "mode": mode,
            "query": req.query,
            "seed_paper_ids": used_seeds,
            "total_matching": results.len(),
            "main_matching": main_matching,
            "fork_matching": fork_matching,
            "papers": results,
            "forks": discovery.forks,
            "fork_files": discovery.fork_files,
        }))
    }

    /// `fetch_paper` (`GET /api/v1/questions/{question_id}/papers/{paper_id}`)
    pub async fn fetch_paper(&self, question_id: &str, paper_id: &str) -> LedgerResult<Value> {
        let rec = self.ensure_question_repo(question_id)?;
        let main_papers = self.load_question_papers(&rec)?;
        let pid = paper_id.trim();
        let all_papers = if main_papers.iter().any(|p| p.paper_id == pid) {
            main_papers
        } else {
            let discovery = discover_forks_for_question_repo(&rec).await;
            Self::merge_fork_papers(&main_papers, discovery.fork_papers)
        };
        let target = all_papers
            .iter()
            .find(|p| p.paper_id == pid)
            .ok_or_else(|| LedgerError::NotFound(format!("unknown paper {} in {}", paper_id, rec.question_id)))?;
        let cited_by: Vec<String> = all_papers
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
            "source": target.source,
            "fork_owner": target.fork_owner,
            "repo_url": target.repo_url,
            "default_branch": target.default_branch,
            "commit": target.commit_sha,
            "path": target.path,
            "url": target.url,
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
        let existing = self.load_question_papers(&rec)?;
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
        let own = self.db.ranked_theories(&qid)?;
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
                    for row in ranked.rankings.into_iter().filter(|r| own.contains(&r.theory_id)) {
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
            // the controls serve every question; a theory's runs only those that rank it
            for r in ok_runs.into_iter().filter(|r| r.theory_id.as_ref().is_none_or(|t| own.contains(t))) {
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
        let own = self.db.ranked_theories(qid)?;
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
                    for row in ranked.rankings.into_iter().filter(|r| own.contains(&r.theory_id)) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_roundtrip_and_multiline_decode() {
        for sample in ["", "a", "ab", "abc", "hello fork-aware research!\n{\"ok\":true}"] {
            let enc = base64_encode(sample.as_bytes());
            let dec = base64_decode(&enc).expect("decode valid base64");
            assert_eq!(dec, sample.as_bytes());
            // Forgejo wraps base64 lines with '\n'
            let wrapped = format!("{}\n", enc);
            assert_eq!(base64_decode(&wrapped).unwrap(), sample.as_bytes());
        }
        assert!(base64_decode("not!valid").is_none());
    }

    #[test]
    fn parse_forgejo_repo_url_extracts_owner_and_repo() {
        let base = "https://git.theorycraft.gigamind.io";
        assert_eq!(
            parse_forgejo_repo_url("https://git.theorycraft.gigamind.io/questions/Q4", base),
            Some(("questions".to_string(), "Q4".to_string()))
        );
        assert_eq!(
            parse_forgejo_repo_url("https://git.theorycraft.gigamind.io/questions/Q4.git", base),
            Some(("questions".to_string(), "Q4".to_string()))
        );
        assert_eq!(
            parse_forgejo_repo_url("https://github.com/other/Q4", base),
            None
        );
        assert_eq!(
            parse_forgejo_repo_url("https://git.theorycraft.gigamind.io/questions/../secret", base),
            None
        );
        assert_eq!(
            parse_forgejo_repo_url("https://git.theorycraft.gigamind.io/questions/Q4/extra", base),
            None
        );
    }

    #[test]
    fn parse_fork_file_papers_handles_json_array_single_and_markdown() {
        let arr_json = r#"[{"paper_id":"arxiv:2601.11111","title":"Fork Paper","summary":"New idea","cites":["arxiv:2405.01102"]}]"#;
        let rows = parse_fork_file_papers(
            "alice",
            "https://git.example.com/alice/Q4",
            "main",
            Some("deadbeef"),
            Some("2026-12-17T00:00:00Z"),
            "papers/index-alice.json",
            "blob1",
            "https://git.example.com/alice/Q4/src/branch/main/papers/index-alice.json",
            Some(arr_json),
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].paper_id, "arxiv:2601.11111");
        assert_eq!(rows[0].fork_owner, "alice");
        assert_eq!(rows[0].cites, vec!["arxiv:2405.01102"]);

        let md = "# Adaptive Spec Pruning\n\nPrunes redundant clauses from coding specs.\n";
        let md_rows = parse_fork_file_papers(
            "alice",
            "https://git.example.com/alice/Q4",
            "main",
            Some("deadbeef"),
            None,
            "papers/pruning.md",
            "blob2",
            "https://git.example.com/alice/Q4/src/branch/main/papers/pruning.md",
            Some(md),
        );
        assert_eq!(md_rows.len(), 1);
        assert_eq!(md_rows[0].paper_id, "fork:alice/papers/pruning.md");
        assert_eq!(md_rows[0].title, "Adaptive Spec Pruning");
        assert!(md_rows[0].summary.contains("Prunes redundant clauses"));
    }
}
