//! Lightweight clarity / jargon-rejecter gate for `submit_theory`, backed by the
//! TypeSafe System One (Jev) API.
//!
//! Evaluates a theory submission's `title` (`name`) and `method` (`hypothesis`) from the
//! perspective of an engineer who has never seen the author's private experiment notes.
//! Rejects unexplained internal lab shorthand (e.g. `Phase 3a`/`Phase 3b`, `v2`/`v5`,
//! wave labels, or bare `Ablation of TH-###`) while accepting plain, self-contained
//! technical English.
//!
//! Configuration via environment variables:
//! - `TYPESAFE_API_KEY` (or `THEORYCRAFT_JEV_API_KEY`): Bearer token for the Jev API.
//!   When unset or blank, the gate is a zero-overhead pass-through (`NoopClarityJudge`).
//! - `THEORYCRAFT_JEV_BASE_URL`: optional base URL (defaults to `https://api.typesafe.ai`).
//! - `THEORYCRAFT_JEV_MODEL`: optional model identifier (defaults to `jev-latest`).
//! - `THEORYCRAFT_JEV_THRESHOLD`: optional probability threshold in `[0.0, 1.0]` (defaults to `0.5`).
//! - `THEORYCRAFT_JEV_TIMEOUT_MS`: optional HTTP timeout in ms (defaults to `10000`).
//!
//! Retries HTTP 429 / 529 up to 2 times with short backoff. Any transient network error,
//! timeout, non-2xx upstream status, or unparseable response fails open (logged via
//! `tracing::warn!` with credentials redacted) so an upstream outage never blocks
//! theory submission.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const ENV_API_KEY: &str = "TYPESAFE_API_KEY";
pub const ENV_API_KEY_FALLBACK: &str = "THEORYCRAFT_JEV_API_KEY";
pub const ENV_BASE_URL: &str = "THEORYCRAFT_JEV_BASE_URL";
pub const ENV_MODEL: &str = "THEORYCRAFT_JEV_MODEL";
pub const ENV_THRESHOLD: &str = "THEORYCRAFT_JEV_THRESHOLD";
pub const ENV_TIMEOUT_MS: &str = "THEORYCRAFT_JEV_TIMEOUT_MS";
pub const ENV_RATE_LIMIT_PER_MIN: &str = "THEORYCRAFT_JEV_RATE_LIMIT_PER_MIN";
pub const ENV_RATE_LIMIT_PER_HOUR: &str = "THEORYCRAFT_JEV_RATE_LIMIT_PER_HOUR";

pub const DEFAULT_BASE_URL: &str = "https://api.typesafe.ai";
pub const DEFAULT_MODEL: &str = "jev-latest";
pub const DEFAULT_THRESHOLD: f64 = 0.5;
pub const DEFAULT_TIMEOUT_MS: u64 = 10_000;
pub const DEFAULT_RATE_LIMIT_PER_MIN: usize = 5;
pub const DEFAULT_RATE_LIMIT_PER_HOUR: usize = 30;

const WINDOW_MIN: Duration = Duration::from_secs(60);
const WINDOW_HOUR: Duration = Duration::from_secs(3600);
const MAX_TRACKED_USERS: usize = 10_000;

pub const CHECK_SELF_CONTAINED: &str = "self_contained";
pub const CHECK_FREE_OF_INTERNAL_JARGON: &str = "free_of_internal_jargon";

pub const INSTRUCTIONS_SELF_CONTAINED: &str = "\
This is a research theory evaluating AI/LLM models, prompts, or agent workflows. \
Can an engineer who has never seen the author's private experiment notes understand what \
this method actually does just from reading the title and method (and any provided context)? \
AI model names, provider names, and benchmark or dataset names (e.g., Claude, Sonnet, Opus, \
Haiku, Fable, Neon, Astra, Gemini, GPT, o1/o3, Llama, Qwen, DeepSeek, Mistral) are ordinary \
external names — do NOT penalize model names, provider names, or benchmark names as \
unexplained references.";

pub const INSTRUCTIONS_FREE_OF_INTERNAL_JARGON: &str = "\
This is a research theory evaluating AI/LLM models, prompts, or agent workflows. \
Is the title and method free of unexplained internal lab shorthand, opaque phase/version \
codes, or bare references (such as undefined Phase 3a/Phase 3b, v2/v5, wave labels, or \
bare 'Ablation of TH-###' without explaining what the method does)? \
AI model names, provider names, and benchmark or dataset names (e.g., Claude, Sonnet, Opus, \
Haiku, Fable, Neon, Astra, Gemini, GPT, o1/o3, Llama, Qwen, DeepSeek, Mistral) are ordinary \
external names — do NOT penalize model names, provider names, or benchmark names as \
internal jargon or unexplained references.";

pub const DEFAULT_REWRITE_GUIDANCE: &str = "\
Rewrite the title and method in plain, self-contained English so a reader who has never \
seen your lab notes can understand what the method does without undefined phase numbers, \
version tags, or bare theory IDs.";

const MAX_RETRIES: usize = 2;
const RETRY_BACKOFF_MS: [u64; MAX_RETRIES] = [200, 500];

/// Text fields of a theory submission inspected by the clarity gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClarityInput {
    pub title: String,
    #[serde(default)]
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
}

impl ClarityInput {
    pub fn new(title: impl Into<String>, method: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            method: method.into(),
            context: None,
        }
    }

    pub fn with_context(mut self, context: impl Into<String>) -> Self {
        let context = context.into();
        let trimmed = context.trim();
        self.context = (!trimmed.is_empty()).then(|| trimmed.to_string());
        self
    }

    pub fn is_empty(&self) -> bool {
        self.title.trim().is_empty() && self.method.trim().is_empty()
    }
}

/// Per-question probabilities returned by the Jev System One classifier.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ClarityScores {
    pub self_contained: f64,
    pub free_of_internal_jargon: f64,
}

/// Structured verdict returned by a `ClarityJudge`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClarityVerdict {
    pub clear: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scores: Option<ClarityScores>,
    pub threshold: f64,
    #[serde(default)]
    pub failed_checks: Vec<String>,
    #[serde(default)]
    pub rewrite_guidance: String,
}

impl ClarityVerdict {
    pub fn pass() -> Self {
        Self {
            clear: true,
            scores: None,
            threshold: DEFAULT_THRESHOLD,
            failed_checks: Vec::new(),
            rewrite_guidance: String::new(),
        }
    }

    /// Evaluates Jev scores against `threshold` to produce a structured verdict.
    pub fn from_scores(scores: ClarityScores, threshold: f64) -> Self {
        let mut failed_checks = Vec::new();
        if scores.self_contained < threshold {
            failed_checks.push(CHECK_SELF_CONTAINED.to_string());
        }
        if scores.free_of_internal_jargon < threshold {
            failed_checks.push(CHECK_FREE_OF_INTERNAL_JARGON.to_string());
        }
        let clear = failed_checks.is_empty();
        Self {
            clear,
            scores: Some(scores),
            threshold,
            failed_checks,
            rewrite_guidance: if clear {
                String::new()
            } else {
                DEFAULT_REWRITE_GUIDANCE.to_string()
            },
        }
    }
}

/// Mockable clarity-evaluation trait wired into `submit_theory`.
pub trait ClarityJudge: Send + Sync {
    /// Returns `false` for pass-through judges (`NoopClarityJudge`) so per-user rate
    /// limiting is only enforced when clarity checking is active.
    fn is_active(&self) -> bool {
        true
    }

    fn evaluate<'a>(&'a self, input: &'a ClarityInput) -> BoxFuture<'a, ClarityVerdict>;
}

/// Pass-through judge used when no Jev API key is configured.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopClarityJudge;

impl ClarityJudge for NoopClarityJudge {
    fn is_active(&self) -> bool {
        false
    }

    fn evaluate<'a>(&'a self, _input: &'a ClarityInput) -> BoxFuture<'a, ClarityVerdict> {
        Box::pin(async { ClarityVerdict::pass() })
    }
}

/// Returned when a caller exceeds the per-user clarity-judge rate limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RateLimitExceeded {
    pub retry_after_secs: u64,
    pub limit_per_min: usize,
    pub limit_per_hour: usize,
}

/// In-memory per-user sliding-window rate limiter for `submit_theory` Jev calls.
///
/// Tracks per-subject timestamps over both 1-minute and 1-hour windows, prunes stale
/// timestamps on every check, and caps total tracked subjects to keep memory bounded.
#[derive(Debug)]
pub struct ClarityRateLimiter {
    limit_per_min: usize,
    limit_per_hour: usize,
    max_users: usize,
    windows: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl ClarityRateLimiter {
    pub fn new(limit_per_min: usize, limit_per_hour: usize) -> Self {
        Self::with_max_users(limit_per_min, limit_per_hour, MAX_TRACKED_USERS)
    }

    fn with_max_users(limit_per_min: usize, limit_per_hour: usize, max_users: usize) -> Self {
        Self {
            limit_per_min,
            limit_per_hour,
            max_users: max_users.max(1),
            windows: Mutex::new(HashMap::new()),
        }
    }

    pub fn from_env() -> Self {
        let limit_per_min = std::env::var(ENV_RATE_LIMIT_PER_MIN)
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_RATE_LIMIT_PER_MIN);
        let limit_per_hour = std::env::var(ENV_RATE_LIMIT_PER_HOUR)
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_RATE_LIMIT_PER_HOUR);
        Self::new(limit_per_min, limit_per_hour)
    }

    pub fn limit_per_min(&self) -> usize {
        self.limit_per_min
    }

    pub fn limit_per_hour(&self) -> usize {
        self.limit_per_hour
    }

    /// Checks and records one Jev clarity call for `subject` at `Instant::now()`.
    pub fn check_and_record(&self, subject: &str) -> Result<(), RateLimitExceeded> {
        self.check_and_record_at(subject, Instant::now())
    }

    /// Deterministic variant of `check_and_record` for unit tests.
    pub fn check_and_record_at(&self, subject: &str, now: Instant) -> Result<(), RateLimitExceeded> {
        let mut map = self.windows.lock().unwrap_or_else(|e| e.into_inner());

        // Bound map size before inserting a brand-new subject.
        if !map.contains_key(subject) && map.len() >= self.max_users {
            map.retain(|_, q| {
                while let Some(&ts) = q.front() {
                    if now.saturating_duration_since(ts) >= WINDOW_HOUR {
                        q.pop_front();
                    } else {
                        break;
                    }
                }
                !q.is_empty()
            });
            if map.len() >= self.max_users {
                if let Some(oldest_key) = map
                    .iter()
                    .min_by_key(|(_, q)| q.back().copied())
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&oldest_key);
                }
            }
        }

        let queue = map.entry(subject.to_string()).or_default();
        while let Some(&ts) = queue.front() {
            if now.saturating_duration_since(ts) >= WINDOW_HOUR {
                queue.pop_front();
            } else {
                break;
            }
        }

        let mut min_count = 0usize;
        let mut oldest_in_min: Option<Instant> = None;
        for &ts in queue.iter() {
            if now.saturating_duration_since(ts) < WINDOW_MIN {
                if oldest_in_min.is_none() {
                    oldest_in_min = Some(ts);
                }
                min_count += 1;
            }
        }

        let mut retry_after_secs: Option<u64> = None;
        if self.limit_per_min > 0 && min_count >= self.limit_per_min {
            if let Some(oldest) = oldest_in_min {
                let rem = WINDOW_MIN.saturating_sub(now.saturating_duration_since(oldest));
                let secs = ceil_secs(rem).max(1);
                retry_after_secs = Some(retry_after_secs.map_or(secs, |cur| cur.max(secs)));
            }
        }
        if self.limit_per_hour > 0 && queue.len() >= self.limit_per_hour {
            if let Some(&oldest) = queue.front() {
                let rem = WINDOW_HOUR.saturating_sub(now.saturating_duration_since(oldest));
                let secs = ceil_secs(rem).max(1);
                retry_after_secs = Some(retry_after_secs.map_or(secs, |cur| cur.max(secs)));
            }
        }

        if let Some(retry_after_secs) = retry_after_secs {
            return Err(RateLimitExceeded {
                retry_after_secs,
                limit_per_min: self.limit_per_min,
                limit_per_hour: self.limit_per_hour,
            });
        }

        queue.push_back(now);
        Ok(())
    }
}

fn ceil_secs(d: Duration) -> u64 {
    d.as_secs() + u64::from(d.subsec_nanos() > 0)
}

/// Normalizes a Jev base URL to the `/v1/systemone` endpoint.
pub fn normalize_endpoint(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1/systemone") {
        trimmed.to_string()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/systemone")
    } else {
        format!("{trimmed}/v1/systemone")
    }
}

/// Builds the TypeSafe System One (Jev) request body for a theory submission.
pub fn build_jev_request(model: &str, input: &ClarityInput) -> Value {
    let mut state = serde_json::Map::new();
    state.insert("title".to_string(), json!(input.title.trim()));
    state.insert("method".to_string(), json!(input.method.trim()));
    if let Some(ctx) = input
        .context
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        state.insert("context".to_string(), json!(ctx));
    }
    json!({
        "model": model,
        "state": Value::Object(state),
        "questions": {
            CHECK_SELF_CONTAINED: {
                "type": "noul",
                "instructions": INSTRUCTIONS_SELF_CONTAINED,
            },
            CHECK_FREE_OF_INTERNAL_JARGON: {
                "type": "noul",
                "instructions": INSTRUCTIONS_FREE_OF_INTERNAL_JARGON,
            }
        }
    })
}

/// Extracts `ClarityScores` from a Jev `/v1/systemone` JSON response.
///
/// Accepts each answer as `{ "type": "noul", "noul": 0.94 }` (live Jev wire format),
/// `{ "p": 0.92, ... }`, `{ "probability": 0.92, ... }`, or a bare float `0.92`.
pub fn parse_jev_scores(payload: &Value) -> Result<ClarityScores, String> {
    let answers = payload
        .get("answers")
        .and_then(Value::as_object)
        .ok_or_else(|| "Jev response missing 'answers' object".to_string())?;
    let self_contained = extract_prob(answers.get(CHECK_SELF_CONTAINED), CHECK_SELF_CONTAINED)?;
    let free_of_internal_jargon = extract_prob(
        answers.get(CHECK_FREE_OF_INTERNAL_JARGON),
        CHECK_FREE_OF_INTERNAL_JARGON,
    )?;
    Ok(ClarityScores {
        self_contained,
        free_of_internal_jargon,
    })
}

fn extract_prob(val: Option<&Value>, key: &str) -> Result<f64, String> {
    let v = val.ok_or_else(|| format!("Jev response missing answer '{key}'"))?;
    let p = v
        .as_f64()
        .or_else(|| v.get("noul").and_then(Value::as_f64))
        .or_else(|| v.get("p").and_then(Value::as_f64))
        .or_else(|| v.get("probability").and_then(Value::as_f64))
        .ok_or_else(|| format!("Jev answer '{key}' missing numeric probability"))?;
    if !p.is_finite() {
        return Err(format!("Jev answer '{key}' probability is not finite"));
    }
    Ok(p)
}

/// HTTP clarity judge backed by the TypeSafe System One (Jev) API.
#[derive(Clone)]
pub struct JevClarityJudge {
    client: reqwest::Client,
    endpoint: String,
    api_key: String,
    model: String,
    threshold: f64,
}

impl fmt::Debug for JevClarityJudge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JevClarityJudge")
            .field("endpoint", &self.endpoint)
            .field("api_key", &"[REDACTED]")
            .field("model", &self.model)
            .field("threshold", &self.threshold)
            .finish()
    }
}

impl JevClarityJudge {
    pub fn new(
        base_url: impl AsRef<str>,
        api_key: impl Into<String>,
        model: Option<String>,
        threshold: f64,
        timeout: Duration,
    ) -> Result<Self, reqwest::Error> {
        let endpoint = normalize_endpoint(base_url.as_ref());
        let model = model
            .and_then(|m| {
                let t = m.trim();
                (!t.is_empty()).then(|| t.to_string())
            })
            .unwrap_or_else(|| DEFAULT_MODEL.to_string());
        let client = reqwest::Client::builder().timeout(timeout).build()?;
        Ok(Self {
            client,
            endpoint,
            api_key: api_key.into(),
            model,
            threshold,
        })
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn threshold(&self) -> f64 {
        self.threshold
    }

    async fn evaluate_inner(
        &self,
        input: &ClarityInput,
    ) -> Result<ClarityVerdict, (crate::metrics::UpstreamErrorReason, String)> {
        let body = build_jev_request(&self.model, input);
        let mut attempt = 0usize;

        loop {
            let resp = self
                .client
                .post(&self.endpoint)
                .bearer_auth(&self.api_key)
                .json(&body)
                .send()
                .await;

            match resp {
                Ok(r) => {
                    let status = r.status();
                    let code = status.as_u16();
                    if (code == 429 || code == 529) && attempt < MAX_RETRIES {
                        let delay_ms = RETRY_BACKOFF_MS[attempt];
                        attempt += 1;
                        tracing::warn!(
                            endpoint = %self.endpoint,
                            status = code,
                            attempt,
                            delay_ms,
                            "Jev clarity judge rate-limited/overloaded; retrying"
                        );
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        continue;
                    }
                    if !status.is_success() {
                        let text = r.text().await.unwrap_or_default();
                        let snippet: String = text.chars().take(200).collect();
                        return Err((
                            crate::metrics::classify_http_status(code),
                            format!("Jev returned HTTP {code}: {snippet}"),
                        ));
                    }
                    let payload: Value = r.json().await.map_err(|e| {
                        (
                            crate::metrics::UpstreamErrorReason::InvalidResponse,
                            format!("Jev response was not valid JSON: {e}"),
                        )
                    })?;
                    let scores = parse_jev_scores(&payload)
                        .map_err(|e| (crate::metrics::UpstreamErrorReason::InvalidResponse, e))?;
                    return Ok(ClarityVerdict::from_scores(scores, self.threshold));
                }
                Err(e) => {
                    return Err((
                        crate::metrics::classify_reqwest_error(&e),
                        format!("Jev HTTP request failed: {e}"),
                    ));
                }
            }
        }
    }
}

impl ClarityJudge for JevClarityJudge {
    fn evaluate<'a>(&'a self, input: &'a ClarityInput) -> BoxFuture<'a, ClarityVerdict> {
        Box::pin(async move {
            if input.is_empty() {
                return ClarityVerdict::pass();
            }
            match self.evaluate_inner(input).await {
                Ok(verdict) => verdict,
                Err((err_reason, err)) => {
                    crate::metrics::record_upstream_error(
                        crate::metrics::UpstreamService::Jev,
                        err_reason,
                    );
                    let reason = if self.api_key.is_empty() {
                        err
                    } else {
                        err.replace(&self.api_key, "[REDACTED]")
                    };
                    tracing::warn!(
                        endpoint = %self.endpoint,
                        model = %self.model,
                        reason = %reason,
                        "Jev clarity judge failed open"
                    );
                    ClarityVerdict::pass()
                }
            }
        })
    }
}

/// Builds a `ClarityJudge` from environment variables.
///
/// Returns `NoopClarityJudge` when neither `TYPESAFE_API_KEY` nor
/// `THEORYCRAFT_JEV_API_KEY` is set to a non-empty value.
pub fn judge_from_env() -> Arc<dyn ClarityJudge> {
    let api_key = std::env::var(ENV_API_KEY)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var(ENV_API_KEY_FALLBACK)
                .ok()
                .filter(|v| !v.trim().is_empty())
        });
    let Some(api_key) = api_key else {
        return Arc::new(NoopClarityJudge);
    };

    let base_url = std::env::var(ENV_BASE_URL)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
    let model = std::env::var(ENV_MODEL).ok();
    let threshold = std::env::var(ENV_THRESHOLD)
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|t| t.is_finite() && (0.0..=1.0).contains(t))
        .unwrap_or(DEFAULT_THRESHOLD);
    let timeout_ms = std::env::var(ENV_TIMEOUT_MS)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .unwrap_or(DEFAULT_TIMEOUT_MS);

    match JevClarityJudge::new(
        &base_url,
        api_key.trim().to_string(),
        model,
        threshold,
        Duration::from_millis(timeout_ms),
    ) {
        Ok(judge) => {
            tracing::info!(
                endpoint = %judge.endpoint(),
                model = %judge.model(),
                threshold = judge.threshold(),
                timeout_ms,
                "Jev clarity judge configured"
            );
            Arc::new(judge)
        }
        Err(err) => {
            tracing::warn!(error = %err, "failed to build Jev clarity judge client; falling back to pass-through");
            Arc::new(NoopClarityJudge)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    use axum::{Json, Router};

    #[test]
    fn normalize_endpoint_handles_base_v1_and_full_url() {
        assert_eq!(
            normalize_endpoint("https://api.typesafe.ai"),
            "https://api.typesafe.ai/v1/systemone"
        );
        assert_eq!(
            normalize_endpoint("https://api.typesafe.ai/"),
            "https://api.typesafe.ai/v1/systemone"
        );
        assert_eq!(
            normalize_endpoint("http://127.0.0.1:9000/v1"),
            "http://127.0.0.1:9000/v1/systemone"
        );
        assert_eq!(
            normalize_endpoint("http://127.0.0.1:9000/v1/systemone"),
            "http://127.0.0.1:9000/v1/systemone"
        );
    }

    #[test]
    fn parse_jev_scores_handles_noul_p_probability_and_bare_float() {
        let live_noul_reject = json!({
            "model": "jev-1.14.0",
            "answers": {
                "self_contained": {"type": "noul", "noul": 0.23},
                "free_of_internal_jargon": {"type": "noul", "noul": 0.02}
            },
            "usage": {"input_tokens": 471, "output_tokens": 43}
        });
        let s = parse_jev_scores(&live_noul_reject).expect("live noul reject shape");
        assert_eq!(s.self_contained, 0.23);
        assert_eq!(s.free_of_internal_jargon, 0.02);

        let live_noul_accept = json!({
            "model": "jev-1.14.0",
            "answers": {
                "self_contained": {"type": "noul", "noul": 0.94},
                "free_of_internal_jargon": {"type": "noul", "noul": 0.94}
            }
        });
        let s = parse_jev_scores(&live_noul_accept).expect("live noul accept shape");
        assert_eq!(s.self_contained, 0.94);
        assert_eq!(s.free_of_internal_jargon, 0.94);

        let p_shape = json!({
            "model": "jev-latest",
            "answers": {
                "self_contained": {"p": 0.92, "logit": 2.4},
                "free_of_internal_jargon": {"p": 0.88}
            }
        });
        let s = parse_jev_scores(&p_shape).expect("p shape");
        assert_eq!(s.self_contained, 0.92);
        assert_eq!(s.free_of_internal_jargon, 0.88);

        let prob_shape = json!({
            "answers": {
                "self_contained": {"probability": 0.41},
                "free_of_internal_jargon": 0.77
            }
        });
        let s = parse_jev_scores(&prob_shape).expect("probability + bare float");
        assert_eq!(s.self_contained, 0.41);
        assert_eq!(s.free_of_internal_jargon, 0.77);

        assert!(parse_jev_scores(&json!({})).is_err());
        assert!(parse_jev_scores(&json!({"answers": {"self_contained": {"p": 0.9}}})).is_err());
        assert!(parse_jev_scores(&json!({"answers": {"self_contained": "bad", "free_of_internal_jargon": 0.9}})).is_err());
    }

    #[test]
    fn verdict_from_scores_checks_both_thresholds() {
        let pass = ClarityVerdict::from_scores(
            ClarityScores {
                self_contained: 0.91,
                free_of_internal_jargon: 0.89,
            },
            0.5,
        );
        assert!(pass.clear);
        assert!(pass.failed_checks.is_empty());
        assert!(pass.rewrite_guidance.is_empty());

        let fail_both = ClarityVerdict::from_scores(
            ClarityScores {
                self_contained: 0.12,
                free_of_internal_jargon: 0.08,
            },
            0.5,
        );
        assert!(!fail_both.clear);
        assert_eq!(
            fail_both.failed_checks,
            vec!["self_contained", "free_of_internal_jargon"]
        );
        assert!(!fail_both.rewrite_guidance.is_empty());

        let fail_one = ClarityVerdict::from_scores(
            ClarityScores {
                self_contained: 0.75,
                free_of_internal_jargon: 0.30,
            },
            0.5,
        );
        assert!(!fail_one.clear);
        assert_eq!(fail_one.failed_checks, vec!["free_of_internal_jargon"]);
    }

    #[test]
    fn debug_redacts_api_key() {
        let judge = JevClarityJudge::new(
            "https://api.typesafe.ai",
            "ts_live_super_secret_key",
            None,
            0.5,
            Duration::from_secs(5),
        )
        .unwrap();
        let dbg = format!("{judge:?}");
        assert!(!dbg.contains("ts_live_super_secret_key"));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[derive(Clone)]
    struct MockJevState {
        responses: Arc<Vec<(StatusCode, Value)>>,
        calls: Arc<AtomicUsize>,
        seen_auth: Arc<Mutex<Option<String>>>,
        seen_body: Arc<Mutex<Option<Value>>>,
    }

    async fn spawn_mock_jev(responses: Vec<(StatusCode, Value)>) -> (String, MockJevState) {
        let state = MockJevState {
            responses: Arc::new(responses),
            calls: Arc::new(AtomicUsize::new(0)),
            seen_auth: Arc::new(Mutex::new(None)),
            seen_body: Arc::new(Mutex::new(None)),
        };
        let app = Router::new()
            .route(
                "/v1/systemone",
                post(
                    |State(st): State<MockJevState>, headers: HeaderMap, Json(body): Json<Value>| async move {
                        let idx = st.calls.fetch_add(1, Ordering::SeqCst);
                        *st.seen_auth.lock().unwrap() = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        *st.seen_body.lock().unwrap() = Some(body);
                        let (status, resp) = st
                            .responses
                            .get(idx)
                            .or_else(|| st.responses.last())
                            .cloned()
                            .unwrap_or((StatusCode::OK, json!({})));
                        (status, Json(resp))
                    },
                ),
            )
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), state)
    }

    #[tokio::test]
    async fn jev_client_sends_bearer_token_and_evaluates_verdict() {
        let (base_url, state) = spawn_mock_jev(vec![(
            StatusCode::OK,
            json!({
                "model": "jev-latest",
                "answers": {
                    "self_contained": {"p": 0.12},
                    "free_of_internal_jargon": {"p": 0.08}
                }
            }),
        )])
        .await;

        let judge = JevClarityJudge::new(
            &base_url,
            "test-jev-token",
            None,
            0.5,
            Duration::from_secs(5),
        )
        .unwrap();
        let input = ClarityInput::new(
            "Ablation of TH-156: Phase 3a without Phase 3b",
            "Run Phase 3a on v5/v2 without Phase 3b.",
        );
        let verdict = judge.evaluate(&input).await;

        assert!(!verdict.clear);
        assert_eq!(
            verdict.scores,
            Some(ClarityScores {
                self_contained: 0.12,
                free_of_internal_jargon: 0.08,
            })
        );
        assert_eq!(
            verdict.failed_checks,
            vec!["self_contained", "free_of_internal_jargon"]
        );
        assert_eq!(
            state.seen_auth.lock().unwrap().as_deref(),
            Some("Bearer test-jev-token")
        );
        let req_body = state.seen_body.lock().unwrap().clone().unwrap();
        assert_eq!(req_body["model"], "jev-latest");
        assert_eq!(
            req_body["state"]["title"],
            "Ablation of TH-156: Phase 3a without Phase 3b"
        );
        assert_eq!(req_body["questions"]["self_contained"]["type"], "noul");
        assert_eq!(
            req_body["questions"]["free_of_internal_jargon"]["type"],
            "noul"
        );
    }

    #[tokio::test]
    async fn jev_client_retries_429_and_529_then_succeeds() {
        let (base_url, state) = spawn_mock_jev(vec![
            (StatusCode::TOO_MANY_REQUESTS, json!({"error": "rate limit"})),
            (
                StatusCode::from_u16(529).unwrap(),
                json!({"error": "overloaded"}),
            ),
            (
                StatusCode::OK,
                json!({
                    "model": "jev-latest",
                    "answers": {
                        "self_contained": {"p": 0.91},
                        "free_of_internal_jargon": {"p": 0.89}
                    }
                }),
            ),
        ])
        .await;

        let judge = JevClarityJudge::new(&base_url, "test-jev-token", None, 0.5, Duration::from_secs(5))
            .unwrap();
        let verdict = judge
            .evaluate(&ClarityInput::new(
                "Self-consistency majority voting (N=4)",
                "Sample 4 independent chain-of-thought completions and take the majority answer.",
            ))
            .await;

        assert!(verdict.clear);
        assert_eq!(state.calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn jev_client_fails_open_on_503_and_malformed_response() {
        let (base_url, _) = spawn_mock_jev(vec![(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "upstream down"}),
        )])
        .await;
        let judge = JevClarityJudge::new(&base_url, "test-jev-token", None, 0.5, Duration::from_secs(5))
            .unwrap();
        let verdict = judge.evaluate(&ClarityInput::new("Phase 3a", "v2")).await;
        assert!(verdict.clear, "503 must fail open");

        let (bad_url, _) = spawn_mock_jev(vec![(
            StatusCode::OK,
            json!({"unexpected": true}),
        )])
        .await;
        let judge = JevClarityJudge::new(&bad_url, "test-jev-token", None, 0.5, Duration::from_secs(5))
            .unwrap();
        let verdict = judge.evaluate(&ClarityInput::new("Phase 3a", "v2")).await;
        assert!(verdict.clear, "malformed Jev payload must fail open");
    }

    #[test]
    fn rate_limiter_enforces_per_user_and_resets_after_window() {
        let limiter = ClarityRateLimiter::new(2, 3);
        let t0 = Instant::now();

        // User A: 2 calls in minute 0 allowed, 3rd rejected.
        assert!(limiter.check_and_record_at("alice", t0).is_ok());
        assert!(limiter.check_and_record_at("alice", t0 + Duration::from_secs(10)).is_ok());
        let err = limiter
            .check_and_record_at("alice", t0 + Duration::from_secs(20))
            .expect_err("3rd call within 1m must be rate-limited");
        assert_eq!(err.limit_per_min, 2);
        assert_eq!(err.limit_per_hour, 3);
        assert_eq!(err.retry_after_secs, 40);

        // User B is unaffected by User A's limit.
        assert!(limiter.check_and_record_at("bob", t0 + Duration::from_secs(20)).is_ok());
        assert!(limiter.check_and_record_at("bob", t0 + Duration::from_secs(25)).is_ok());

        // After 1 minute expires, User A can make 1 more call (reaching hour limit = 3).
        let t1 = t0 + Duration::from_secs(61);
        assert!(limiter.check_and_record_at("alice", t1).is_ok());

        // 4th call within the hour is rejected by the hourly cap.
        let err_hour = limiter
            .check_and_record_at("alice", t1 + Duration::from_secs(1))
            .expect_err("4th call within 1h must hit hourly limit");
        assert!(err_hour.retry_after_secs >= 3500);

        // After 1 hour expires from t0, User A's oldest entry drops off and a new call succeeds.
        let t2 = t0 + Duration::from_secs(3601);
        assert!(limiter.check_and_record_at("alice", t2).is_ok());
    }

    #[test]
    fn build_jev_request_allows_ai_model_names_and_optional_context() {
        let bare = ClarityInput::new(
            "Stock Fable baseline",
            "Evaluate stock Fable with default system prompt and no tool changes.",
        );
        let req_bare = build_jev_request("jev-latest", &bare);
        assert_eq!(req_bare["state"]["title"], "Stock Fable baseline");
        assert!(
            req_bare["state"].get("context").is_none(),
            "context must be omitted when None"
        );

        let blank_ctx = bare.clone().with_context("   ");
        assert!(blank_ctx.context.is_none());
        assert!(build_jev_request("jev-latest", &blank_ctx)["state"]
            .get("context")
            .is_none());

        let with_ctx = bare.with_context("  Research question (Q4): Compare coding models  ");
        let req_ctx = build_jev_request("jev-latest", &with_ctx);
        assert_eq!(
            req_ctx["state"]["context"],
            "Research question (Q4): Compare coding models"
        );

        // Both check instructions must explain the AI/LLM research domain and explicitly
        // allow external model names (including Fable, Neon, Astra, Sonnet, Claude).
        for check in [CHECK_SELF_CONTAINED, CHECK_FREE_OF_INTERNAL_JARGON] {
            let instr = req_ctx["questions"][check]["instructions"]
                .as_str()
                .expect("instructions string");
            assert!(
                instr.contains("AI/LLM"),
                "{check} instructions should state AI/LLM research domain"
            );
            for name in ["Fable", "Neon", "Astra", "Sonnet", "Claude"] {
                assert!(
                    instr.contains(name),
                    "{check} instructions should allow model name {name}"
                );
            }
            assert!(
                instr.contains("do NOT penalize"),
                "{check} instructions should instruct not to penalize model/benchmark names"
            );
        }

        // Backwards-compatible JSON deserialization when `context` is omitted.
        let parsed: ClarityInput =
            serde_json::from_value(json!({"title": "T", "method": "M"})).unwrap();
        assert_eq!(parsed.context, None);
        let serialized = serde_json::to_value(&parsed).unwrap();
        assert!(serialized.get("context").is_none());
    }

    #[test]
    fn rate_limiter_caps_tracked_users_and_prunes_stale() {
        let limiter = ClarityRateLimiter::with_max_users(5, 30, 2);
        let t0 = Instant::now();
        assert!(limiter.check_and_record_at("u1", t0).is_ok());
        assert!(limiter.check_and_record_at("u2", t0 + Duration::from_secs(1)).is_ok());
        assert!(limiter.check_and_record_at("u3", t0 + Duration::from_secs(2)).is_ok());
        assert_eq!(limiter.windows.lock().unwrap().len(), 2);
    }
}
