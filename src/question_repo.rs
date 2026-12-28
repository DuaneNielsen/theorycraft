//! The Forgejo repo of a research question: made when the question is created, or later by the first push token asked for
//! it; and whether it is there, which a read says without making it. The calls to Forgejo are in src/forgejo_push.rs.
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::collab::{QuestionRepoRecord, default_question_repo_url};
use crate::forgejo_push::{
    ForgejoPushConfig, ForgejoPushError, ForgejoPushProvisioner, FoundRepo, QuestionRepo, forgejo_http_timeout_from_env, parse_forgejo_repo_url,
    parse_upstream_repo,
};
use crate::models::{LedgerError, LedgerResult};
use crate::service::LedgerService;

const README: &str = include_str!("../templates/question-repo/README.md.tmpl");

/// The longest that creating or reading a question waits for Forgejo.
const LONGEST_WAIT: Duration = Duration::from_secs(5);

const PRIVATE: &str = "A private repo has this name, so not everyone can read or fork it. It was left as it is; whoever runs this Forgejo can make it public.";

/// The first README of a question's repo: templates/question-repo with what the ledger knows of a new question.
fn readme(repo: &str, question_id: &str, title: &str, text: &str, status: &str, benchmark_ids: &[String]) -> String {
    let statement = if text.trim().is_empty() { title } else { text.trim() };
    let benchmarks = match benchmark_ids {
        [] => "_No benchmarks linked yet._".to_string(),
        ids => ids.iter().map(|id| format!("- `{id}`")).collect::<Vec<_>>().join("\n"),
    };
    let template = README.replace("theorycraft/{{QUESTION_ID}}", "{{REPO}}");
    // One pass, so that braces in what people typed stay as they are.
    let mut out = String::new();
    let mut rest = template.as_str();
    while let Some((before, after)) = rest.split_once("{{") {
        let (name, tail) = after.split_once("}}").unwrap_or((after, ""));
        out += before;
        out += match name {
            "REPO" => repo,
            "QUESTION_ID" => question_id,
            "TITLE" => title,
            "STATUS" => status,
            "BASELINE_MODEL" => "not set yet",
            "STATEMENT" => statement,
            "BENCHMARKS_SECTION" => &benchmarks,
            "PAPER_INDEX_SECTION" => "_No papers yet. Add the first ones in `papers/index.json`._",
            _ => "",
        };
        rest = tail;
    }
    out + rest
}

/// The question's repo, if its address is in the organization this server makes repos in.
fn repo_of(s: &LedgerService, cfg: &ForgejoPushConfig, rec: &QuestionRepoRecord) -> LedgerResult<Option<QuestionRepo>> {
    let Some((owner, repo)) = parse_forgejo_repo_url(&rec.repo_url, &cfg.host()).filter(|(owner, _)| owner.eq_ignore_ascii_case(&cfg.org)) else {
        return Ok(None);
    };
    let id = &rec.question_id;
    let q = s.db.get_question(id)?.ok_or_else(|| LedgerError::NotFound(format!("unknown question: {id}")))?;
    let title = q.title.split_whitespace().collect::<Vec<_>>().join(" ");
    let readme = readme(&format!("{owner}/{repo}"), id, &title, &q.question, &q.status, &s.db.list_question_benchmarks(id)?);
    Ok(Some(QuestionRepo { owner, repo, default_branch: rec.default_branch.clone(), title, readme }))
}

/// The question's repo that `upstream_repo` names. None when it names anything else.
pub(crate) fn named(s: &LedgerService, cfg: &ForgejoPushConfig, upstream_repo: &str) -> LedgerResult<Option<QuestionRepo>> {
    let Ok((owner, repo, _)) = parse_upstream_repo(Some(upstream_repo), &cfg.org, &cfg.repo) else { return Ok(None) };
    let host = cfg.host();
    for (id, _, url) in s.db.question_repos_with_owners()? {
        let url = url.unwrap_or_else(|| default_question_repo_url(&id));
        if parse_forgejo_repo_url(&url, &host).is_some_and(|(o, r)| o.eq_ignore_ascii_case(&owner) && r.eq_ignore_ascii_case(&repo)) {
            return repo_of(s, cfg, &s.question_repo_record(&id)?);
        }
    }
    Ok(None)
}

fn how_to_make(full_name: &str) -> String {
    format!("To have it made, call get_repo_push_token {{ upstream_repo: \"{full_name}\" }}, signed in with a Forgejo account.")
}

fn longest_wait() -> Duration {
    forgejo_http_timeout_from_env().min(LONGEST_WAIT)
}

/// Makes the repo of a question that was just created and adds where it is to the answer: `repo_url`, `repo_exists` and,
/// when there is something to know, `repo_note`. Never fails: the question is there whatever Forgejo does.
pub(crate) async fn add_to_new_question(s: Arc<LedgerService>, answer: &mut Value) {
    let id = answer["question_id"].as_str().unwrap_or_default().to_string();
    let not_there = |why: &str, how: &str| format!("The repo is not there yet: {why}. The question is saved. {how}").trim_end().to_string();
    let rec = match s.ensure_question_repo(&id) {
        Ok(rec) => rec,
        Err(e) => {
            tracing::warn!(question_id = %id, error = ?e, "could not record a new question's repo");
            answer["repo_exists"] = json!(false);
            answer["repo_note"] = json!(not_there("the ledger could not record its address", ""));
            return;
        }
    };
    answer["repo_url"] = json!(rec.repo_url);
    let (exists, note) = match make(&s, &rec).await {
        Ok(FoundRepo::Public) => (true, None),
        Ok(FoundRepo::Private) => (true, Some(PRIVATE.to_string())),
        Err(NotMade { why, repo }) => (false, Some(not_there(&why, &repo.map(|r| how_to_make(&r)).unwrap_or_default()))),
    };
    answer["repo_exists"] = json!(exists);
    if let Some(note) = note {
        answer["repo_note"] = json!(note);
    }
}

/// Why a repo was not made, and its name if asking again could help.
struct NotMade {
    why: String,
    repo: Option<String>,
}

async fn make(s: &LedgerService, rec: &QuestionRepoRecord) -> Result<FoundRepo, NotMade> {
    let id = &rec.question_id;
    let never = |why: String| NotMade { why, repo: None };
    let not_set_up = |e: ForgejoPushError| {
        tracing::debug!(question_id = %id, error = %e, "no repo made for a new question");
        never("this server is not set up to make repos on Forgejo".into())
    };
    let cfg = ForgejoPushConfig::from_env().map_err(not_set_up)?;
    let org = cfg.org.clone();
    let repo = repo_of(s, &cfg, rec).map_err(|e| {
        tracing::warn!(question_id = %id, error = ?e, "could not read a new question's repo");
        never("the ledger could not read its address".into())
    })?;
    let repo = repo.ok_or_else(|| never(format!("its address is not in the {org} organization, where this server makes repos")))?;
    let provisioner = ForgejoPushProvisioner::new(cfg).map_err(not_set_up)?;
    let full_name = repo.full_name();
    let later = |why: &str| NotMade { why: why.into(), repo: Some(full_name.clone()) };
    // A task of its own: when the wait ends first, the repo is still finished.
    let work = tokio::spawn(async move { provisioner.ensure_question_repo(&repo).await });
    match tokio::time::timeout(longest_wait(), work).await {
        Ok(Ok(Ok(found))) => Ok(found),
        Err(_) | Ok(Ok(Err(ForgejoPushError::UpstreamTimeout { .. }))) => {
            tracing::warn!(question_id = %id, "Forgejo was too slow to make a new question's repo");
            Err(later("Forgejo did not answer in time"))
        }
        Ok(Ok(Err(e))) => {
            tracing::warn!(question_id = %id, error = %e, "Forgejo did not make a new question's repo");
            Err(later("Forgejo did not make it"))
        }
        Ok(Err(e)) => {
            tracing::error!(question_id = %id, error = %e, "making a new question's repo stopped");
            Err(later("Forgejo did not make it"))
        }
    }
}

/// Whether the question's repo is there (null: it cannot be told) and what to know about that. Only looks.
pub(crate) async fn look(rec: &QuestionRepoRecord) -> (Value, Option<String>) {
    let unknown = |why: &str| (Value::Null, Some(format!("It is not known whether this repo exists: {why}.")));
    let Ok(cfg) = ForgejoPushConfig::from_env_optional_admin() else { return unknown("this server is not connected to Forgejo") };
    let can_make = cfg.admin_token.is_some() || cfg.admin_basic.is_some();
    // the address of the public Forgejo is a default: without a setting that names it, do not call it
    if !can_make && crate::collab::configured_forgejo_base().is_none() {
        return unknown("this server is not connected to Forgejo");
    }
    let Some((owner, repo)) = parse_forgejo_repo_url(&rec.repo_url, &cfg.host()) else {
        return unknown("its address is not on this server's Forgejo");
    };
    let can_make = can_make && owner.eq_ignore_ascii_case(&cfg.org);
    let Ok(provisioner) = ForgejoPushProvisioner::new(cfg) else { return unknown("this server is not connected to Forgejo") };
    match tokio::time::timeout(longest_wait(), provisioner.look_up_repo(&owner, &repo)).await {
        Ok(Ok(Some(FoundRepo::Public))) => (json!(true), None),
        Ok(Ok(Some(FoundRepo::Private))) => (json!(true), Some(PRIVATE.to_string())),
        Ok(Ok(None)) if can_make => (json!(false), Some(format!("This repo does not exist yet. {}", how_to_make(&format!("{owner}/{repo}"))))),
        Ok(Ok(None)) => (json!(false), Some("This repo does not exist yet, and this server cannot make it.".to_string())),
        Ok(Err(_)) | Err(_) => unknown("Forgejo did not answer"),
    }
}
