//! Colleague result-sharing projection (`ShareSummary`), OpenGraph `<meta>` rendering,
//! and plain-English Markdown summaries.
//!
//! Single source of truth: composes `LedgerService::question_answer`, `rule_advice`, and
//! `question_pooled_lift` without recomputing any statistics, so REST `/api/v1/share/*`,
//! SSR OpenGraph tags (`src/ui.rs`), and the viewer's Copy Summary / Hero Card never drift.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::models::{CodeRef, LedgerError, LedgerResult};
use crate::service::LedgerService;

/// Default canonical origin used when `app.public_origin` is not configured.
pub const DEFAULT_PUBLIC_ORIGIN: &str = "https://theorycraft.gigamind.io";

/// Relative path of the static PNG image served for OpenGraph / Twitter previews.
pub const OG_IMAGE_PATH: &str = "/assets/og-theorycraft.png";

const OG_TITLE_MAX_CHARS: usize = 70;
const OG_DESC_MAX_CHARS: usize = 200;
const SHARE_CACHE_TTL: Duration = Duration::from_secs(60);
const SHARE_CACHE_MAX_ENTRIES: usize = 512;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ShareSummary {
    pub kind: String,
    pub id: String,
    pub canonical_path: String,
    pub canonical_url: String,
    pub title: String,
    pub question_id: Option<String>,
    pub question_title: Option<String>,
    pub question_text: Option<String>,
    pub verdict_tier: String,
    pub verdict_label: String,
    pub headline: String,
    pub lead: Option<ShareLead>,
    pub evidence: Option<ShareEvidence>,
    pub caveats: Vec<String>,
    pub og: ShareOg,
    pub copy_summary_markdown: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ShareLead {
    pub theory_id: String,
    pub title: String,
    pub hypothesis: String,
    pub reference_url: Option<String>,
    pub code_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ShareEvidence {
    pub lift_label: String,
    pub studies: u64,
    pub benchmarks_count: usize,
    pub theories_considered: usize,
    pub runs_summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ShareOg {
    pub title: String,
    pub description: String,
    pub image_url: String,
    pub url: String,
}

/// Short-TTL in-memory cache for SSR OpenGraph lookups (`src/ui.rs`).
#[derive(Default)]
pub struct ShareCache {
    entries: Mutex<HashMap<String, (Instant, ShareSummary)>>,
}

impl ShareCache {
    pub fn get(&self, key: &str) -> Option<ShareSummary> {
        let Ok(mut map) = self.entries.lock() else {
            return None;
        };
        if let Some((at, summary)) = map.get(key) {
            if at.elapsed() < SHARE_CACHE_TTL {
                return Some(summary.clone());
            }
            map.remove(key);
        }
        None
    }

    pub fn put(&self, key: String, summary: ShareSummary) {
        let Ok(mut map) = self.entries.lock() else {
            return;
        };
        if map.len() >= SHARE_CACHE_MAX_ENTRIES {
            map.retain(|_, (at, _)| at.elapsed() < SHARE_CACHE_TTL);
            if map.len() >= SHARE_CACHE_MAX_ENTRIES {
                map.clear();
            }
        }
        map.insert(key, (Instant::now(), summary));
    }
}

/// Normalizes an origin string (strips trailing slashes; falls back to `DEFAULT_PUBLIC_ORIGIN`).
pub fn normalize_origin(origin: Option<&str>) -> String {
    match origin.map(str::trim).filter(|s| !s.is_empty()) {
        Some(o) => o.trim_end_matches('/').to_string(),
        None => DEFAULT_PUBLIC_ORIGIN.to_string(),
    }
}

/// Unicode-safe truncation to at most `max_chars` characters, appending `…` when truncated.
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if max_chars == 0 {
        return String::new();
    }
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = trimmed.chars().take(max_chars - 1).collect();
    while out.ends_with(char::is_whitespace) {
        out.pop();
    }
    out.push('…');
    out
}

/// Strictly escapes a string for safe inclusion inside HTML text nodes and attribute values.
pub fn escape_html_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Renders OpenGraph, Twitter Card, description, and canonical `<link>` tags for a `ShareSummary`.
pub fn render_og_head_tags(summary: &ShareSummary) -> String {
    let url = escape_html_attr(&summary.og.url);
    let title = escape_html_attr(&summary.og.title);
    let desc = escape_html_attr(&summary.og.description);
    let image = escape_html_attr(&summary.og.image_url);
    format!(
        "<link rel=\"canonical\" href=\"{url}\">\n  \
         <meta name=\"description\" content=\"{desc}\">\n  \
         <meta property=\"og:type\" content=\"article\">\n  \
         <meta property=\"og:site_name\" content=\"Theorycraft\">\n  \
         <meta property=\"og:url\" content=\"{url}\">\n  \
         <meta property=\"og:title\" content=\"{title}\">\n  \
         <meta property=\"og:description\" content=\"{desc}\">\n  \
         <meta property=\"og:image\" content=\"{image}\">\n  \
         <meta name=\"twitter:card\" content=\"summary\">\n  \
         <meta name=\"twitter:title\" content=\"{title}\">\n  \
         <meta name=\"twitter:description\" content=\"{desc}\">\n  \
         <meta name=\"twitter:image\" content=\"{image}\">"
    )
}

/// Renders default fallback OpenGraph tags for `/` or 404 unknown share targets.
pub fn render_fallback_og_head_tags(origin: &str, canonical_path: &str, noindex: bool) -> String {
    let origin = normalize_origin(Some(origin));
    let url = escape_html_attr(&format!("{origin}{canonical_path}"));
    let title = escape_html_attr("Theorycraft — Research Experiment Ledger");
    let desc = escape_html_attr(
        "Evidence-backed answers to AI engineering research questions, ranked by controlled benchmark lift.",
    );
    let image = escape_html_attr(&format!("{origin}{OG_IMAGE_PATH}"));
    let robots = if noindex {
        "\n  <meta name=\"robots\" content=\"noindex\">"
    } else {
        ""
    };
    format!(
        "<link rel=\"canonical\" href=\"{url}\">\n  \
         <meta name=\"description\" content=\"{desc}\">\n  \
         <meta property=\"og:type\" content=\"website\">\n  \
         <meta property=\"og:site_name\" content=\"Theorycraft\">\n  \
         <meta property=\"og:url\" content=\"{url}\">\n  \
         <meta property=\"og:title\" content=\"{title}\">\n  \
         <meta property=\"og:description\" content=\"{desc}\">\n  \
         <meta property=\"og:image\" content=\"{image}\">\n  \
         <meta name=\"twitter:card\" content=\"summary\">\n  \
         <meta name=\"twitter:title\" content=\"{title}\">\n  \
         <meta name=\"twitter:description\" content=\"{desc}\">\n  \
         <meta name=\"twitter:image\" content=\"{image}\">{robots}"
    )
}

/// Injects `<title>` and OG `<meta>` tags into `index.html`.
pub fn inject_html_meta(index_html: &str, page_title: &str, meta_tags: &str) -> String {
    let escaped_title = escape_html_attr(page_title);
    let with_title = if let (Some(start), Some(end)) =
        (index_html.find("<title>"), index_html.find("</title>"))
    {
        if end > start {
            format!(
                "{}<title>{}</title>{}",
                &index_html[..start],
                escaped_title,
                &index_html[end + "</title>".len()..]
            )
        } else {
            index_html.to_string()
        }
    } else {
        index_html.to_string()
    };

    if with_title.contains("<!-- TC_OG_META -->") {
        with_title.replace("<!-- TC_OG_META -->", meta_tags)
    } else if let Some(head_end) = with_title.find("</head>") {
        format!(
            "{}  {}\n{}",
            &with_title[..head_end],
            meta_tags,
            &with_title[head_end..]
        )
    } else {
        with_title
    }
}

/// Maps pooled Hedges g verdict, pooled logit lift verdict, and caveats into a plain-English tier.
/// Enforces the honesty rule: never claim `established_winner` when caveats exist or pooled != ACCEPT.
pub fn classify_verdict(
    has_scored_data: bool,
    pooled_verdict: Option<&str>,
    lift_verdict: Option<&str>,
    has_caveats: bool,
) -> (&'static str, &'static str) {
    if !has_scored_data {
        return ("no_data", "No scored runs yet");
    }
    if pooled_verdict == Some("ACCEPT")
        && lift_verdict != Some("SIGNIFICANT_HARM")
        && !has_caveats
    {
        return ("established_winner", "Established winner");
    }
    if pooled_verdict == Some("ACCEPT") || lift_verdict == Some("SIGNIFICANT_GAIN") {
        return ("promising_lead", "Promising lead (needs more runs)");
    }
    if pooled_verdict == Some("REJECT")
        || lift_verdict == Some("NOISE")
        || lift_verdict == Some("SIGNIFICANT_HARM")
    {
        return ("no_gain", "No gain over baseline yet");
    }
    ("inconclusive", "Inconclusive (needs more runs)")
}

fn format_lift_label(lift: Option<&Value>, pooled: Option<&Value>, cells: &[Value]) -> String {
    if let Some(l) = lift.filter(|v| v.is_object()) {
        if let (Some(delta), Some(lo), Some(hi)) = (
            l["delta"].as_f64(),
            l["ci90"][0].as_f64(),
            l["ci90"][1].as_f64(),
        ) {
            return format!("{delta:+.2} logit lift [{lo:.2}, {hi:.2}] (90% CI)");
        }
    }
    if let Some(p) = pooled.filter(|v| v.is_object()) {
        if let (Some(g), Some(lo), Some(hi)) = (
            p["g"].as_f64(),
            p["g_ci90"][0].as_f64(),
            p["g_ci90"][1].as_f64(),
        ) {
            return format!("{g:+.2} Hedges g [{lo:.2}, {hi:.2}] (90% CI)");
        }
    }
    let best_delta = cells
        .iter()
        .filter_map(|c| c["delta_signed"].as_f64())
        .fold(None, |acc: Option<f64>, v| Some(acc.map_or(v, |a| a.max(v))));
    if let Some(d) = best_delta {
        format!("{d:+.2} signed delta (ungated/unpooled)")
    } else {
        "Scored runs recorded (unpooled)".to_string()
    }
}

fn summarize_runs_from_cells(cells: &[Value]) -> (u64, u64, String) {
    let mut n_treat = 0u64;
    let mut n_ctrl = 0u64;
    for c in cells {
        n_treat += c["n_treatment"].as_u64().unwrap_or(0)
            + c["n_treatment_ungated"].as_u64().unwrap_or(0);
        n_ctrl +=
            c["n_control"].as_u64().unwrap_or(0) + c["n_control_ungated"].as_u64().unwrap_or(0);
    }
    let summary = format!("{n_treat} treatment / {n_ctrl} control runs");
    (n_treat, n_ctrl, summary)
}

fn collect_advice_caveats(advice: &Value, cells: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    let pooled = &advice["pooled"];
    if pooled["verdict"].is_null() {
        out.push("No pooled verdict yet: no cell is gated and powered enough to pool.".to_string());
    } else {
        let k = pooled["studies"].as_u64().unwrap_or(0);
        if k <= 1 {
            out.push(format!(
                "Single study ({k} benchmark x model cell)."
            ));
        }
        if let (Some(lo), Some(hi)) = (pooled["g_ci90"][0].as_f64(), pooled["g_ci90"][1].as_f64()) {
            if lo <= 0.0 && hi >= 0.0 {
                out.push(format!(
                    "Pooled Hedges g 90% CI [{lo:.2}, {hi:.2}] includes 0."
                ));
            }
            if hi - lo > 1.0 {
                out.push(format!(
                    "Pooled Hedges g 90% CI [{lo:.2}, {hi:.2}] is wide (> 1.0)."
                ));
            }
        }
        if pooled["verdict"] != "ACCEPT" {
            out.push(format!(
                "Pooled verdict is {}, not ACCEPT.",
                pooled["verdict"].as_str().unwrap_or("unknown")
            ));
        }
    }
    let ungated = cells.iter().filter(|c| c["verdict"] == "ungated").count();
    if ungated > 0 {
        out.push(format!(
            "{ungated} ungated cell(s) have no covering passed gate and are not counted."
        ));
    }
    let underpowered = cells
        .iter()
        .filter(|c| c["verdict"] != "ungated" && c["powered"] == false)
        .count();
    if underpowered > 0 {
        out.push(format!(
            "{underpowered} cell(s) are underpowered (fewer than 6 runs in the smaller arm)."
        ));
    }
    if let Some(flags) = advice["flags"].as_array() {
        let mut unique: Vec<&str> = flags.iter().filter_map(Value::as_str).collect();
        unique.dedup();
        if !unique.is_empty() {
            let shown: Vec<&str> = unique.iter().take(4).copied().collect();
            out.push(format!("Validity flags: {}.", shown.join("; ")));
        }
    }
    out
}

impl LedgerService {
    fn latest_code_url_for_theory(&self, theory_id: &str) -> Option<String> {
        let runs = self
            .db
            .list_runs(None, None, None, None, Some(theory_id), Some("ok"), None)
            .ok()?;
        for run in runs.iter().rev() {
            if let Ok(Some(prov)) = self.db.run_provenance(&run.run_id) {
                if let (Some(repo), Some(commit)) = (prov.code_repo, prov.code_commit) {
                    let cref = CodeRef {
                        repo,
                        commit,
                        path: prov.code_path,
                        host: None,
                    };
                    if cref.repo_commit().is_some() {
                        if let Some(url) = self.code_json(&cref)["url"].as_str() {
                            if !url.is_empty() {
                                return Some(url.to_string());
                            }
                        }
                    }
                }
            }
        }
        None
    }

    /// Builds a `ShareSummary` for a research question from `LedgerService::question_answer`.
    pub async fn share_question(
        &self,
        question_id: &str,
        origin: Option<&str>,
    ) -> LedgerResult<ShareSummary> {
        let origin = normalize_origin(origin);
        let qa = self.question_answer(Some(question_id)).await?;
        let ans = qa["answers"]
            .as_array()
            .and_then(|a| a.first())
            .ok_or_else(|| LedgerError::NotFound(format!("unknown question: {question_id}")))?;

        let qid = ans["question_id"].as_str().unwrap_or(question_id).to_string();
        let title = ans["title"].as_str().unwrap_or(&qid).to_string();
        let question_text = ans["question"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);

        let canonical_path = format!("/questions/{qid}");
        let canonical_url = format!("{origin}{canonical_path}");
        let image_url = format!("{origin}{OG_IMAGE_PATH}");

        let benchmarks_count = ans["benchmarks"].as_array().map_or(0, Vec::len);
        let theories_considered = ans["theories_considered"].as_u64().unwrap_or(0) as usize;
        let caveats: Vec<String> = ans["caveats"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["detail"].as_str().map(String::from))
            .collect();

        let lead_val = ans.get("lead").filter(|v| v.is_object());
        let (verdict_tier, verdict_label, headline, lead, evidence, og_desc) = match lead_val {
            Some(lv) => {
                let lead_tid = lv["theory_id"].as_str().unwrap_or_default().to_string();
                let lead_title = lv["title"].as_str().unwrap_or(&lead_tid).to_string();
                let lead_hyp = lv["hypothesis"].as_str().unwrap_or_default().to_string();
                let reference_url = lv["reference_url"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                let code_url = self.latest_code_url_for_theory(&lead_tid);

                let lift_obj = lv.get("lift").filter(|v| v.is_object());
                let pooled_obj = lv.get("pooled").filter(|v| v.is_object());
                let cells = ans["evidence_for_lead"]["cells"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();

                let pooled_verdict = pooled_obj.and_then(|p| p["verdict"].as_str());
                let lift_verdict = lift_obj.and_then(|l| l["verdict"].as_str());
                let (tier, label) =
                    classify_verdict(true, pooled_verdict, lift_verdict, !caveats.is_empty());

                let lift_label = format_lift_label(lift_obj, pooled_obj, &cells);
                let studies = lift_obj
                    .and_then(|l| l["k"].as_u64())
                    .or_else(|| pooled_obj.and_then(|p| p["studies"].as_u64()))
                    .unwrap_or(cells.len() as u64);
                let (_, _, runs_summary) = summarize_runs_from_cells(&cells);

                let headline = format!(
                    "{lead_title} ({lead_tid}) leads with {lift_label} across {benchmarks_count} benchmark(s)."
                );

                let og_desc_raw = match tier {
                    "established_winner" => format!(
                        "Winner: {lead_title} ({lift_label}, {studies} study/studies). {theories_considered} theories tested across {benchmarks_count} benchmark(s)."
                    ),
                    "promising_lead" | "inconclusive" => {
                        let caveat_short = caveats
                            .first()
                            .map(|c| truncate_chars(c, 60))
                            .unwrap_or_else(|| "needs more runs".to_string());
                        format!(
                            "Current lead: {lead_title} ({lift_label}; {caveat_short}). {theories_considered} theories tested across {benchmarks_count} benchmark(s)."
                        )
                    }
                    _ => format!(
                        "No winning method yet ({theories_considered} theories tested across {benchmarks_count} benchmark(s))."
                    ),
                };

                (
                    tier.to_string(),
                    label.to_string(),
                    headline,
                    Some(ShareLead {
                        theory_id: lead_tid,
                        title: lead_title,
                        hypothesis: lead_hyp,
                        reference_url,
                        code_url,
                    }),
                    Some(ShareEvidence {
                        lift_label,
                        studies,
                        benchmarks_count,
                        theories_considered,
                        runs_summary,
                    }),
                    truncate_chars(&og_desc_raw, OG_DESC_MAX_CHARS),
                )
            }
            None => {
                let (tier, label) = classify_verdict(false, None, None, !caveats.is_empty());
                let headline = format!(
                    "No scored runs yet ({theories_considered} theories attached across {benchmarks_count} benchmark(s))."
                );
                let og_desc_raw = format!(
                    "No scored runs yet ({theories_considered} theories attached across {benchmarks_count} benchmark(s))."
                );
                (
                    tier.to_string(),
                    label.to_string(),
                    headline,
                    None,
                    None,
                    truncate_chars(&og_desc_raw, OG_DESC_MAX_CHARS),
                )
            }
        };

        let og_title = truncate_chars(&format!("{title} ({qid})"), OG_TITLE_MAX_CHARS);
        let copy_summary_markdown = build_question_markdown(
            &qid,
            &title,
            &verdict_label,
            lead.as_ref(),
            evidence.as_ref(),
            &caveats,
            &canonical_url,
        );

        Ok(ShareSummary {
            kind: "question".to_string(),
            id: qid.clone(),
            canonical_path,
            canonical_url: canonical_url.clone(),
            title: title.clone(),
            question_id: Some(qid),
            question_title: Some(title),
            question_text,
            verdict_tier,
            verdict_label,
            headline,
            lead,
            evidence,
            caveats,
            og: ShareOg {
                title: og_title,
                description: og_desc,
                image_url,
                url: canonical_url,
            },
            copy_summary_markdown,
        })
    }

    /// Builds a `ShareSummary` for a theory, optionally scoped to a specific linked question.
    /// Returns `404 NOT_FOUND` if the theory is unknown, if `question_id` is unknown, or if the
    /// theory is not linked to `question_id`.
    pub async fn share_theory(
        &self,
        theory_id: &str,
        question_id: Option<&str>,
        origin: Option<&str>,
    ) -> LedgerResult<ShareSummary> {
        let origin = normalize_origin(origin);
        let tid = crate::db::normalize_id_case(theory_id.trim(), "TH");
        let rec = self
            .db
            .get_theory(&tid)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown theory: {tid}")))?;

        let linked_qids = self
            .db
            .questions_of_theory(&tid, rec.owner_question_id.as_deref())?;

        let explicit_qid = question_id
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(|q| crate::db::normalize_id_case(q, "Q"));

        let (canonical_path, context_qid) = if let Some(qid) = explicit_qid {
            let _qrec = self
                .db
                .get_question(&qid)?
                .ok_or_else(|| LedgerError::NotFound(format!("unknown question: {qid}")))?;
            if !linked_qids.iter().any(|linked| linked == &qid) {
                return Err(LedgerError::NotFound(format!(
                    "theory {tid} is not linked to question {qid}"
                )));
            }
            (format!("/questions/{qid}/theories/{tid}"), Some(qid))
        } else {
            let primary_qid = rec
                .owner_question_id
                .clone()
                .filter(|q| !q.trim().is_empty())
                .or_else(|| linked_qids.first().cloned());
            (format!("/theories/{tid}"), primary_qid)
        };

        let canonical_url = format!("{origin}{canonical_path}");
        let image_url = format!("{origin}{OG_IMAGE_PATH}");

        let (question_title, question_text, question_benchmarks, theories_considered) =
            if let Some(ref qid) = context_qid {
                let qrec = self.db.get_question(qid)?;
                let q_list = self.list_questions(None)?;
                let q_entry = q_list["questions"]
                    .as_array()
                    .and_then(|a| a.iter().find(|r| r["question_id"] == qid.as_str()));
                let q_bids: Vec<String> = q_entry
                    .and_then(|e| e["benchmark_ids"].as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect();
                let t_count = self.db.theories_of_question(qid)?.len();
                (
                    qrec.as_ref().map(|q| q.title.clone()),
                    qrec.and_then(|q| {
                        let t = q.question.trim();
                        (!t.is_empty()).then(|| t.to_string())
                    }),
                    Some(q_bids),
                    t_count,
                )
            } else {
                (None, None, None, 1)
            };

        let advice = self.rule_advice(&tid).await?;
        let all_cells = advice["cells"].as_array().cloned().unwrap_or_default();
        let cells: Vec<Value> = if let Some(ref q_bids) = question_benchmarks {
            if q_bids.is_empty() {
                all_cells
            } else {
                all_cells
                    .into_iter()
                    .filter(|c| {
                        c["benchmark_id"]
                            .as_str()
                            .is_some_and(|b| q_bids.iter().any(|qb| qb == b))
                    })
                    .collect()
            }
        } else {
            all_cells
        };

        let lift_obj = if let Some(ref qid) = context_qid {
            self.question_pooled_lift(qid, false)
                .await
                .ok()
                .and_then(|pl| {
                    pl["theories"]
                        .as_array()
                        .and_then(|arr| arr.iter().find(|t| t["theory_id"] == tid.as_str()))
                        .and_then(|t| t.get("pooled").cloned())
                        .filter(|v| v.is_object())
                })
        } else {
            None
        };

        let pooled_obj = advice.get("pooled").filter(|v| v.is_object());
        let (n_treat, _, runs_summary) = summarize_runs_from_cells(&cells);
        let has_scored_data = lift_obj.is_some() || n_treat > 0;

        let mut caveats = if has_scored_data {
            collect_advice_caveats(&advice, &cells)
        } else {
            vec!["No scored treatment runs recorded for this theory yet.".to_string()]
        };
        if let Some(ref l) = lift_obj {
            if l["verdict"] != "SIGNIFICANT_GAIN" {
                caveats.push(format!(
                    "Pooled logit lift verdict is {}: not a significant gain over CONTROL.",
                    l["verdict"].as_str().unwrap_or("unknown")
                ));
            }
        }

        let pooled_verdict = pooled_obj.and_then(|p| p["verdict"].as_str());
        let lift_verdict = lift_obj.as_ref().and_then(|l| l["verdict"].as_str());
        let (tier, label) =
            classify_verdict(has_scored_data, pooled_verdict, lift_verdict, !caveats.is_empty());

        let unique_benchmarks: std::collections::BTreeSet<&str> = cells
            .iter()
            .filter_map(|c| c["benchmark_id"].as_str())
            .collect();
        let benchmarks_count = if !unique_benchmarks.is_empty() {
            unique_benchmarks.len()
        } else {
            question_benchmarks.as_ref().map_or(0, Vec::len)
        };

        let (lead, evidence, headline, og_desc) = if has_scored_data {
            let lift_label = format_lift_label(lift_obj.as_ref(), pooled_obj, &cells);
            let studies = lift_obj
                .as_ref()
                .and_then(|l| l["k"].as_u64())
                .or_else(|| pooled_obj.and_then(|p| p["studies"].as_u64()))
                .unwrap_or(cells.len() as u64);
            let code_url = self.latest_code_url_for_theory(&tid);
            let reference_url = (!rec.reference_url.trim().is_empty())
                .then(|| rec.reference_url.clone());

            let context_label = question_title
                .as_deref()
                .unwrap_or("linked benchmarks");
            let headline = format!(
                "{} ({tid}): {label} — {lift_label} ({runs_summary}).",
                rec.name
            );
            let short_hyp = truncate_chars(&rec.hypothesis, 80);
            let og_desc_raw = if short_hyp.is_empty() {
                format!("{label} on {context_label}: {lift_label} ({runs_summary}).")
            } else {
                format!("{label} on {context_label}: {lift_label} ({runs_summary}). {short_hyp}")
            };

            (
                Some(ShareLead {
                    theory_id: tid.clone(),
                    title: rec.name.clone(),
                    hypothesis: rec.hypothesis.clone(),
                    reference_url,
                    code_url,
                }),
                Some(ShareEvidence {
                    lift_label,
                    studies,
                    benchmarks_count,
                    theories_considered,
                    runs_summary,
                }),
                headline,
                truncate_chars(&og_desc_raw, OG_DESC_MAX_CHARS),
            )
        } else {
            let headline = format!("{} ({tid}) has no scored runs yet.", rec.name);
            let short_hyp = truncate_chars(&rec.hypothesis, 110);
            let og_desc_raw = if short_hyp.is_empty() {
                format!("No scored runs yet for {} ({tid}).", rec.name)
            } else {
                format!("No scored runs yet for {} ({tid}). {short_hyp}", rec.name)
            };
            (
                None,
                None,
                headline,
                truncate_chars(&og_desc_raw, OG_DESC_MAX_CHARS),
            )
        };

        let og_title = truncate_chars(
            &format!("{} ({tid}) — Theorycraft", rec.name),
            OG_TITLE_MAX_CHARS,
        );
        let copy_summary_markdown = build_theory_markdown(
            &tid,
            &rec.name,
            &rec.hypothesis,
            label,
            context_qid.as_deref(),
            question_title.as_deref(),
            evidence.as_ref(),
            &caveats,
            &canonical_url,
        );

        Ok(ShareSummary {
            kind: "theory".to_string(),
            id: tid,
            canonical_path,
            canonical_url: canonical_url.clone(),
            title: rec.name,
            question_id: context_qid,
            question_title,
            question_text,
            verdict_tier: tier.to_string(),
            verdict_label: label.to_string(),
            headline,
            lead,
            evidence,
            caveats,
            og: ShareOg {
                title: og_title,
                description: og_desc,
                image_url,
                url: canonical_url,
            },
            copy_summary_markdown,
        })
    }
}

fn build_question_markdown(
    qid: &str,
    title: &str,
    verdict_label: &str,
    lead: Option<&ShareLead>,
    evidence: Option<&ShareEvidence>,
    caveats: &[String],
    canonical_url: &str,
) -> String {
    let mut lines = Vec::new();
    lines.push(format!("**Question:** {title} ({qid})"));
    match lead {
        Some(l) => lines.push(format!(
            "**Best method:** {} ({}) — {verdict_label}",
            l.title, l.theory_id
        )),
        None => lines.push(format!("**Best method:** None yet — {verdict_label}")),
    }
    if let Some(ev) = evidence {
        lines.push(format!(
            "**Evidence:** {} across {} benchmark(s) ({})",
            ev.lift_label, ev.benchmarks_count, ev.runs_summary
        ));
    } else {
        lines.push("**Evidence:** No scored runs yet".to_string());
    }
    if !caveats.is_empty() {
        lines.push(format!("**Caveats:** {}", caveats.join("; ")));
    }
    lines.push(format!("**Full results:** {canonical_url}"));
    lines.join("\n")
}

#[allow(clippy::too_many_arguments)]
fn build_theory_markdown(
    tid: &str,
    theory_title: &str,
    hypothesis: &str,
    verdict_label: &str,
    question_id: Option<&str>,
    question_title: Option<&str>,
    evidence: Option<&ShareEvidence>,
    caveats: &[String],
    canonical_url: &str,
) -> String {
    let mut lines = Vec::new();
    lines.push(format!("**Result:** {theory_title} ({tid}) — {verdict_label}"));
    if let (Some(qid), Some(qtitle)) = (question_id, question_title) {
        lines.push(format!("**Question:** {qtitle} ({qid})"));
    }
    let hyp = hypothesis.trim();
    if !hyp.is_empty() {
        lines.push(format!("**What it does:** {}", truncate_chars(hyp, 160)));
    }
    if let Some(ev) = evidence {
        lines.push(format!(
            "**Evidence:** {} ({} across {} benchmark(s))",
            ev.lift_label, ev.runs_summary, ev.benchmarks_count
        ));
    } else {
        lines.push("**Evidence:** No scored runs yet".to_string());
    }
    if !caveats.is_empty() {
        lines.push(format!("**Caveats:** {}", caveats.join("; ")));
    }
    lines.push(format!("**Full results:** {canonical_url}"));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdict_classification_enforces_honesty_rule() {
        assert_eq!(
            classify_verdict(false, None, None, false),
            ("no_data", "No scored runs yet")
        );
        assert_eq!(
            classify_verdict(true, Some("ACCEPT"), Some("SIGNIFICANT_GAIN"), false),
            ("established_winner", "Established winner")
        );
        // Caveats prevent claiming an established winner even with ACCEPT
        assert_eq!(
            classify_verdict(true, Some("ACCEPT"), Some("SIGNIFICANT_GAIN"), true),
            ("promising_lead", "Promising lead (needs more runs)")
        );
        // SIGNIFICANT_GAIN without ACCEPT is a promising lead, not established
        assert_eq!(
            classify_verdict(true, Some("INCONCLUSIVE"), Some("SIGNIFICANT_GAIN"), false),
            ("promising_lead", "Promising lead (needs more runs)")
        );
        assert_eq!(
            classify_verdict(true, Some("REJECT"), Some("NOISE"), true),
            ("no_gain", "No gain over baseline yet")
        );
        assert_eq!(
            classify_verdict(true, Some("INCONCLUSIVE"), None, true),
            ("inconclusive", "Inconclusive (needs more runs)")
        );
    }

    #[test]
    fn html_attribute_escaping_blocks_xss() {
        let evil = r#"Foo "bar" <script>alert('x')</script> & baz"#;
        let escaped = escape_html_attr(evil);
        assert_eq!(
            escaped,
            "Foo &quot;bar&quot; &lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt; &amp; baz"
        );
        assert!(!escaped.contains('<'));
        assert!(!escaped.contains('>'));
        assert!(!escaped.contains('"'));
        assert!(!escaped.contains('\''));
    }

    #[test]
    fn inject_html_meta_replaces_title_and_placeholder_safely() {
        let html = "<!DOCTYPE html><html><head><title>Theorycraft — Experiment Ledger</title>\n  <!-- TC_OG_META -->\n</head><body></body></html>";
        let summary = ShareSummary {
            kind: "question".into(),
            id: "Q5".into(),
            canonical_path: "/questions/Q5".into(),
            canonical_url: "https://theorycraft.gigamind.io/questions/Q5".into(),
            title: "Can <script> \"prompt\" win?".into(),
            question_id: Some("Q5".into()),
            question_title: Some("Can <script> \"prompt\" win?".into()),
            question_text: None,
            verdict_tier: "no_data".into(),
            verdict_label: "No scored runs yet".into(),
            headline: "No scored runs yet.".into(),
            lead: None,
            evidence: None,
            caveats: vec![],
            og: ShareOg {
                title: "Can <script> \"prompt\" win? (Q5)".into(),
                description: "Desc with 'quotes' & <tags>".into(),
                image_url: "https://theorycraft.gigamind.io/assets/og-theorycraft.png".into(),
                url: "https://theorycraft.gigamind.io/questions/Q5".into(),
            },
            copy_summary_markdown: String::new(),
        };
        let meta = render_og_head_tags(&summary);
        let rendered = inject_html_meta(html, "Q5: Can <script> \"prompt\" win? — Theorycraft", &meta);
        assert!(rendered.contains("<title>Q5: Can &lt;script&gt; &quot;prompt&quot; win? — Theorycraft</title>"));
        assert!(rendered.contains("property=\"og:title\" content=\"Can &lt;script&gt; &quot;prompt&quot; win? (Q5)\""));
        assert!(rendered.contains("property=\"og:description\" content=\"Desc with &#39;quotes&#39; &amp; &lt;tags&gt;\""));
        assert!(rendered.contains("property=\"og:image\" content=\"https://theorycraft.gigamind.io/assets/og-theorycraft.png\""));
        assert!(!rendered.contains("<script>"));
        assert!(!rendered.contains("<!-- TC_OG_META -->"));
    }

    #[test]
    fn truncate_chars_is_unicode_safe() {
        assert_eq!(truncate_chars("short", 10), "short");
        assert_eq!(truncate_chars("hello world", 6), "hello…");
        assert_eq!(truncate_chars("αβγδεζηθ", 4), "αβγ…");
    }
}
