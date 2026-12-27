//! Phase 1 code check (multi-user): the repo and commit a benchmark,
//! a scorer or a submitted run names must exist on its code host: GitHub, or a GitLab/Forgejo configured in `app.code_hosts`
//! (docs/code-hosts.md), and a path inside the repo, when one is given, must exist at that commit. One API call
//! each (two for a file on GitLab), nothing is cloned or run. Each check sits behind [`CodeHost`] so
//! tests stub it and never reach a real host; the v2 server installs [`GitHub`] and one [`GitLab`] or [`Forgejo`] per configured host.
use std::time::Duration;

use futures::future::BoxFuture;

use crate::models::{LedgerError, LedgerResult};

/// Where code lives. `exists` answers whether `repo` (the path on that host: "owner/name" on GitHub, "group/.../name" on
/// GitLab) exists and, when `commit` is given, has it. `path_exists` answers whether `path` (a folder or a file, relative
/// to the repo root) exists in `repo` at `commit`; it is asked only after `exists` found the repo and commit. A host
/// that checks nothing (`Unchecked`, a test stub that does not care) keeps the default, which finds every path.
pub trait CodeHost: Send + Sync {
    fn exists<'a>(&'a self, repo: &'a str, commit: Option<&'a str>) -> BoxFuture<'a, LedgerResult<bool>>;

    fn path_exists<'a>(&'a self, _repo: &'a str, _commit: &'a str, _path: &'a str) -> BoxFuture<'a, LedgerResult<bool>> {
        Box::pin(async { Ok(true) })
    }

    /// The text of the file `path` in `repo` at `commit`. None when there is no such file, or nothing here can read it.
    fn read_file<'a>(&'a self, _repo: &'a str, _commit: &'a str, _path: &'a str) -> BoxFuture<'a, LedgerResult<Option<String>>> {
        Box::pin(async { Ok(None) })
    }
}

/// The largest file `read_file` reads: a scorer plugin is far smaller.
const MAX_FILE_BYTES: usize = 1 << 20;

/// The text a file request answers with; None when the file is not there, is too large or is not text.
async fn read_text(rq: reqwest::RequestBuilder, what: String) -> LedgerResult<Option<String>> {
    let failed = |e: reqwest::Error| LedgerError::Internal(format!("{what} failed: {}", e.without_url()));
    let mut resp = rq.send().await.map_err(failed)?;
    match resp.status().as_u16() {
        200 => {}
        404 | 422 => return Ok(None),
        s => return Err(LedgerError::Internal(format!("{what} answered HTTP {s}"))),
    }
    let mut bytes = Vec::new();
    while let Some(part) = resp.chunk().await.map_err(failed)? {
        bytes.extend_from_slice(&part);
        if bytes.len() > MAX_FILE_BYTES {
            return Ok(None);
        }
    }
    Ok(String::from_utf8(bytes).ok())
}

/// A code path as recorded: trimmed, no leading "./", no leading or trailing slash; None for the repo root (absent,
/// empty, "/" or ".").
pub fn clean_code_path(path: Option<&str>) -> Option<String> {
    let p = path?.trim();
    let p = p.strip_prefix("./").unwrap_or(p).trim_matches('/');
    (!p.is_empty() && p != ".").then(|| p.to_string())
}

/// A cleaned code path is usable: every segment non-empty, not "." or "..", and free of backslashes and control
/// characters. Anything else is refused (code_not_found) before a host is asked.
pub fn code_path_ok(path: &str) -> bool {
    path.split('/').all(|s| !s.is_empty() && s != "." && s != ".." && !s.chars().any(|c| c == '\\' || c.is_control()))
}

/// A code path for a URL: each segment percent-encoded, the slashes kept ("theories/TH 1" -> "theories/TH%201").
pub fn encode_code_path(path: &str) -> String {
    path.split('/').map(encode_project_path).collect::<Vec<_>>().join("/")
}

/// Kind of configured non-GitHub code host (`app.code_hosts[].kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CodeHostKind {
    #[default]
    GitLab,
    Forgejo,
}

/// A legacy repo reference rewritten to a canonical repo path on its owning [`NamedCodeHost`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoAlias {
    /// Source host name (port ignored on match, case-insensitive), e.g. "legacy-git:8929".
    pub from_host: String,
    /// Source repo path (trimmed, no leading/trailing slash or ".git"), e.g. "oldorg/research".
    pub from_path: String,
    /// Canonical repo path on the owning host, e.g. "org/research".
    pub to_path: String,
}

impl RepoAlias {
    /// Parses a `(from, to)` repo alias entry from config, e.g.
    /// `("legacy-git:8929/oldorg/research", "org/research")` or `("legacy-git/oldorg/research", "org/research")`.
    pub fn parse(from: &str, to: &str) -> Result<Self, String> {
        let from_trimmed = from.trim();
        let (from_host, from_path) = match parse_repo(from_trimmed) {
            RepoRef::Other { host, path } => (host, path),
            _ => {
                // Also accept bare "host/owner/repo" (a host without a dot or port).
                if let Some((h, rest)) = from_trimmed.split_once('/') {
                    let h = h.trim().to_ascii_lowercase();
                    let p = clean_path(rest);
                    if !h.is_empty() && path_ok(&p) {
                        (h, p)
                    } else {
                        return Err(format!("invalid repo_aliases source {from:?} (expected host/owner/repo or URL)"));
                    }
                } else {
                    return Err(format!("invalid repo_aliases source {from:?} (expected host/owner/repo or URL)"));
                }
            }
        };
        if !path_ok(&from_path) {
            return Err(format!("invalid repo_aliases source path in {from:?}"));
        }
        let to_path = clean_path(to);
        if !path_ok(&to_path) {
            return Err(format!("invalid repo_aliases target {to:?} (expected owner/repo)"));
        }
        Ok(Self { from_host, from_path, to_path })
    }
}

/// A configured code host other than GitHub (`app.code_hosts`): the names a reference may use for it and its check.
#[derive(Clone)]
pub struct NamedCodeHost {
    /// How refusals and errors name it ("GitLab forge:8929", "Forgejo git.example.com").
    pub label: String,
    /// Host flavor: GitLab (`/-/tree/...`) or Forgejo/Gitea (`/src/commit/...`).
    pub kind: CodeHostKind,
    /// Host names a code_ref may use for it ("forge", "forge:8929"); matched with or without a port, case-insensitive.
    pub aliases: Vec<String>,
    /// The host's web root ("http://forge:8929"), where a commit's page is linked.
    pub web: String,
    /// Optional legacy repo rewrites mapped onto this host's canonical `<web>/<to_path>` URL.
    pub repo_aliases: Vec<RepoAlias>,
    pub host: std::sync::Arc<dyn CodeHost>,
}

/// Rewrites `repo` to a configured host's canonical URL (`<web>/<to_path>`) when it matches one of
/// that host's `repo_aliases`; otherwise returns `repo` unchanged.
pub fn canonicalize_repo(repo: &str, hosts: &[NamedCodeHost]) -> String {
    let mut known: Vec<String> = hosts.iter().flat_map(|h| h.aliases.iter().cloned()).collect();
    known.extend(hosts.iter().flat_map(|h| h.repo_aliases.iter().map(|a| a.from_host.clone())));
    let RepoRef::Other { host, path } = parse_repo_with(repo, &known) else {
        return repo.to_string();
    };
    for h in hosts {
        for alias in &h.repo_aliases {
            if host_matches(&host, std::slice::from_ref(&alias.from_host)) && path.eq_ignore_ascii_case(&alias.from_path) {
                return format!("{}/{}", h.web.trim_end_matches('/'), alias.to_path);
            }
        }
    }
    repo.to_string()
}

fn env_forgejo_base() -> Option<String> {
    std::env::var("THEORYCRAFT_FORGEJO_URL")
        .or_else(|_| std::env::var("FORGEJO_BASE_URL"))
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
}

fn url_host_of(url: &str) -> String {
    let u = url.trim();
    let rest = u.split_once("://").map_or(u, |(_, r)| r);
    let authority = rest.split('/').next().unwrap_or("");
    authority.rsplit_once('@').map_or(authority, |(_, h)| h).to_ascii_lowercase()
}

fn matching_forgejo_web(host: &str, forgejo_base: Option<&str>) -> Option<String> {
    let base = forgejo_base.map(|s| s.trim().trim_end_matches('/')).filter(|s| !s.is_empty())?;
    let env_host = url_host_of(base);
    if !env_host.is_empty() && host_matches(host, &[env_host]) {
        Some(base.to_string())
    } else {
        None
    }
}

fn format_forgejo_url(web: &str, repo_path: &str, commit: Option<&str>, path: Option<&str>) -> String {
    let web = web.trim_end_matches('/');
    match (commit, path) {
        (None, None) => format!("{web}/{repo_path}"),
        (Some(c), None) => format!("{web}/{repo_path}/src/commit/{c}"),
        (c, Some(p)) => format!("{web}/{repo_path}/src/commit/{}/{}", c.unwrap_or("HEAD"), encode_code_path(p)),
    }
}

/// The web page of `commit` in `repo` (at `path`, a folder or file in it, when given), for a link:
/// github.com/owner/name/tree/commit[/path] on GitHub, <web root>/group/name/-/tree/commit[/path] on a configured
/// GitLab, and <web root>/owner/name/src/commit/commit[/path] on Forgejo. With no
/// commit (a benchmark that named only its repo) the repo's own page, or the path at HEAD. None for a repo on an
/// unconfigured host, a malformed repo, a commit that is not a plain ref name or a malformed path.
pub fn code_url(repo: &str, commit: Option<&str>, path: Option<&str>, hosts: &[NamedCodeHost]) -> Option<String> {
    code_url_with_forgejo_base(repo, commit, path, hosts, env_forgejo_base().as_deref())
}

fn code_url_with_forgejo_base(
    repo: &str,
    commit: Option<&str>,
    path: Option<&str>,
    hosts: &[NamedCodeHost],
    forgejo_base: Option<&str>,
) -> Option<String> {
    let commit = commit.map(str::trim).filter(|c| !c.is_empty());
    if commit.is_some_and(|c| !c.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))) {
        return None;
    }
    let path = clean_code_path(path);
    if path.as_deref().is_some_and(|p| !code_path_ok(p)) {
        return None;
    }
    let repo = canonicalize_repo(repo, hosts);
    let tail = match (commit, path.as_deref()) {
        (None, None) => String::new(),
        (c, None) => format!("/tree/{}", c.unwrap_or("HEAD")),
        (c, Some(p)) => format!("/tree/{}/{}", c.unwrap_or("HEAD"), encode_code_path(p)),
    };
    let known: Vec<String> = hosts.iter().flat_map(|h| h.aliases.iter().cloned()).collect();
    match parse_repo_with(&repo, &known) {
        RepoRef::GitHub(r) => Some(format!("https://github.com/{r}{tail}")),
        RepoRef::Other { host, path: repo_path } => {
            if let Some(h) = hosts.iter().find(|h| host_matches(&host, &h.aliases)) {
                if h.kind == CodeHostKind::Forgejo || matching_forgejo_web(&host, forgejo_base).is_some() {
                    return Some(format_forgejo_url(&h.web, &repo_path, commit, path.as_deref()));
                }
                let tail = if tail.is_empty() { tail } else { format!("/-{tail}") };
                Some(format!("{}/{repo_path}{tail}", h.web.trim_end_matches('/')))
            } else if let Some(forgejo_web) = matching_forgejo_web(&host, forgejo_base) {
                Some(format_forgejo_url(&forgejo_web, &repo_path, commit, path.as_deref()))
            } else {
                None
            }
        }
        RepoRef::Malformed => None,
    }
}

/// No code host configured (library use, tests): every reference is recorded unchecked.
pub struct Unchecked;

impl CodeHost for Unchecked {
    fn exists<'a>(&'a self, _repo: &'a str, _commit: Option<&'a str>) -> BoxFuture<'a, LedgerResult<bool>> {
        Box::pin(async { Ok(true) })
    }
}

/// What a repo reference names.
#[derive(Debug, PartialEq, Eq)]
pub enum RepoRef {
    /// A github.com repo, as "owner/name": checked on GitHub.
    GitHub(String),
    /// A repo on another host: `host` (lower case, with any port, e.g. "forge:8929" or "forge") and the repo's `path`
    /// there (no leading or trailing slash, no ".git"). Checked when the host is configured, otherwise not checked.
    Other { host: String, path: String },
    /// Not a repo reference.
    Malformed,
}

fn name_ok(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// A repo path on a non-GitHub host is usable for a check: at least "group/name", every segment a plain name.
pub fn path_ok(path: &str) -> bool {
    let segs: Vec<&str> = path.split('/').collect();
    segs.len() >= 2 && segs.iter().all(|s| name_ok(s))
}

/// Whether `host` (as a reference names it, e.g. "forge:8929" or "forge") is one of `aliases`: the same host name, the
/// port ignored on either side (an SSH remote "git@forge:" and the web "http://forge:8929/" are one GitLab).
/// Case-insensitive.
pub fn host_matches(host: &str, aliases: &[String]) -> bool {
    let bare = |s: &str| s.trim().to_ascii_lowercase().split(':').next().unwrap_or("").to_string();
    let h = bare(host);
    !h.is_empty() && aliases.iter().any(|a| bare(a) == h)
}

fn is_github(host: &str) -> bool {
    matches!(host.to_ascii_lowercase().as_str(), "github.com" | "www.github.com")
}

fn clean_path(p: &str) -> String {
    let p = p.trim().trim_matches('/');
    p.strip_suffix(".git").unwrap_or(p).to_string()
}

/// Reads "owner/name", "github.com/owner/name", "https://github.com/owner/name(.git)" or "git@github.com:owner/name" as
/// GitHub; a URL ("http(s)://host/path", "ssh://git@host/path"), an scp-like "user@host:path", or "host/group/name"
/// whose first segment is a host name (has a dot or a port) as [`RepoRef::Other`].
pub fn parse_repo(repo: &str) -> RepoRef {
    parse_repo_with(repo, &[])
}

/// [`parse_repo`], also reading "host/group/name" as that host when `host` is one of `known_hosts` (a configured code
/// host such as "forge", which has neither a dot nor a port).
pub fn parse_repo_with(repo: &str, known_hosts: &[String]) -> RepoRef {
    let r = repo.trim();
    let (host, path): (Option<String>, String) = if let Some((_, rest)) = r.split_once("://") {
        // a URL: drop any user info, the host is up to the first slash
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        (Some(host.to_string()), path.to_string())
    } else if let Some((user_host, path)) = r.split_once(':').filter(|(uh, _)| uh.contains('@') && !uh.contains('/')) {
        // scp-like git@host:path
        let host = user_host.rsplit_once('@').map_or(user_host, |(_, h)| h);
        (Some(host.to_string()), path.to_string())
    } else {
        let first = r.split('/').next().unwrap_or("");
        let is_host = first.contains('.') || first.contains(':') || (!first.is_empty() && host_matches(first, known_hosts));
        if is_host && (r.trim_end_matches('/').matches('/').count() >= 2 || is_github(first)) {
            let (h, p) = r.split_once('/').unwrap_or((r, ""));
            (Some(h.to_string()), p.to_string())
        } else {
            (None, r.to_string())
        }
    };
    let path = clean_path(&path);
    match host {
        Some(h) if !is_github(&h) => {
            if h.is_empty() {
                RepoRef::Malformed
            } else {
                RepoRef::Other { host: h.to_ascii_lowercase(), path }
            }
        }
        _ => match path.split('/').collect::<Vec<_>>().as_slice() {
            [owner, name] if name_ok(owner) && name_ok(name) => RepoRef::GitHub(format!("{owner}/{name}")),
            _ => RepoRef::Malformed,
        },
    }
}

/// The GitHub REST API: `GET /repos/{owner}/{name}` for a repo, `GET /repos/{owner}/{name}/commits/{sha}` for a
/// commit. 200 is found; 404 and 422 are not found; anything else (rate limit, outage) is an error, never a pass.
/// An operator tool that makes many checks in a row (`backfill-run-code`) turns on [`GitHub::wait_on_rate_limit`]:
/// a rate-limited answer then waits for the limit to reset and asks again. The server never waits.
pub struct GitHub {
    client: reqwest::Client,
    api: String,
    token: Option<String>,
    /// The longest single wait for a rate limit to reset; None (the server's default) never waits.
    rate_limit_wait: Option<Duration>,
}

impl GitHub {
    /// `api` is the API root (https://api.github.com); `token` raises the rate limit and reaches private repos.
    pub fn new(api: &str, token: Option<String>) -> LedgerResult<Self> {
        let client = reqwest::Client::builder()
            .user_agent(concat!("emcp-ledger/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| LedgerError::Internal(format!("GitHub client: {e}")))?;
        Ok(Self { client, api: api.trim_end_matches('/').to_string(), token: token.filter(|t| !t.trim().is_empty()), rate_limit_wait: None })
    }

    /// Wait (up to `max` per wait) when GitHub answers 403 or 429 for a rate limit (`x-ratelimit-remaining: 0` or
    /// `retry-after`), then ask again, instead of failing the check. Each wait is reported on stderr.
    pub fn wait_on_rate_limit(mut self, max: Duration) -> Self {
        self.rate_limit_wait = Some(max);
        self
    }

    /// GETs `url` and answers its status, waiting out rate limits when [`GitHub::wait_on_rate_limit`] is on.
    async fn status(&self, url: &str, accept: &str, what: &str) -> LedgerResult<u16> {
        loop {
            let mut rq = self.client.get(url).header("Accept", accept).header("X-GitHub-Api-Version", "2022-11-28");
            if let Some(t) = &self.token {
                rq = rq.bearer_auth(t);
            }
            let resp = rq.send().await.map_err(|e| LedgerError::Internal(format!("GitHub check of {what} failed: {e}")))?;
            let status = resp.status().as_u16();
            if let (Some(max), 403 | 429) = (self.rate_limit_wait, status) {
                if let Some(wait) = rate_limit_wait(resp.headers()) {
                    let wait = wait.min(max);
                    eprintln!("GitHub rate limit reached (checking {what}): waiting {}s for it to reset", wait.as_secs());
                    tokio::time::sleep(wait).await;
                    continue;
                }
            }
            return Ok(status);
        }
    }
}

/// How long a rate-limited GitHub answer asks to wait: `retry-after` seconds, or until `x-ratelimit-reset` (epoch
/// seconds) when `x-ratelimit-remaining` is 0, plus a second. None when the answer is not a rate limit (a 403 for a
/// private repo, say).
pub fn rate_limit_wait(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let num = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok());
    if let Some(s) = num("retry-after") {
        return Some(Duration::from_secs(s + 1));
    }
    if num("x-ratelimit-remaining") != Some(0) {
        return None;
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    Some(Duration::from_secs(num("x-ratelimit-reset").map_or(60, |reset| reset.saturating_sub(now)) + 1))
}

impl CodeHost for GitHub {
    fn exists<'a>(&'a self, repo: &'a str, commit: Option<&'a str>) -> BoxFuture<'a, LedgerResult<bool>> {
        Box::pin(async move {
            let url = match commit {
                Some(c) => format!("{}/repos/{repo}/commits/{c}", self.api),
                None => format!("{}/repos/{repo}", self.api),
            };
            match self.status(&url, "application/vnd.github+json", repo).await? {
                200 => Ok(true),
                404 | 422 => Ok(false),
                s => Err(LedgerError::Internal(format!("GitHub check of {repo} answered HTTP {s}"))),
            }
        })
    }

    /// `GET /repos/{owner}/{name}/contents/{path}?ref={commit}`: 200 for a file or a folder, 404 when there is none.
    fn path_exists<'a>(&'a self, repo: &'a str, commit: &'a str, path: &'a str) -> BoxFuture<'a, LedgerResult<bool>> {
        Box::pin(async move {
            let url = format!("{}/repos/{repo}/contents/{}?ref={}", self.api, encode_code_path(path), encode_project_path(commit));
            let what = format!("{repo}/{path}");
            match self.status(&url, "application/vnd.github.object+json", &what).await? {
                200 => Ok(true),
                404 | 422 => Ok(false),
                s => Err(LedgerError::Internal(format!("GitHub check of {repo}/{path} answered HTTP {s}"))),
            }
        })
    }

    fn read_file<'a>(&'a self, repo: &'a str, commit: &'a str, path: &'a str) -> BoxFuture<'a, LedgerResult<Option<String>>> {
        let url = format!("{}/repos/{repo}/contents/{}?ref={}", self.api, encode_code_path(path), encode_project_path(commit));
        let mut rq = self.client.get(url).header("Accept", "application/vnd.github.raw+json").header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(t) = &self.token {
            rq = rq.bearer_auth(t);
        }
        Box::pin(read_text(rq, format!("GitHub read of {repo}/{path}")))
    }
}

/// A code host whose answers are remembered for the life of the value: each (repo, commit) and (repo, commit, path) is
/// asked once. For an operator tool checking many references that share commits (`backfill-run-code`); errors are not
/// remembered, so the next ask tries again.
pub struct CachedCodeHost {
    inner: std::sync::Arc<dyn CodeHost>,
    repos: std::sync::Mutex<std::collections::HashMap<(String, Option<String>), bool>>,
    paths: std::sync::Mutex<std::collections::HashMap<(String, String, String), bool>>,
}

impl CachedCodeHost {
    pub fn new(inner: std::sync::Arc<dyn CodeHost>) -> Self {
        Self { inner, repos: Default::default(), paths: Default::default() }
    }
}

impl CodeHost for CachedCodeHost {
    fn exists<'a>(&'a self, repo: &'a str, commit: Option<&'a str>) -> BoxFuture<'a, LedgerResult<bool>> {
        Box::pin(async move {
            let key = (repo.to_string(), commit.map(str::to_owned));
            if let Some(&found) = self.repos.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
                return Ok(found);
            }
            let found = self.inner.exists(repo, commit).await?;
            self.repos.lock().unwrap_or_else(|e| e.into_inner()).insert(key, found);
            Ok(found)
        })
    }

    fn path_exists<'a>(&'a self, repo: &'a str, commit: &'a str, path: &'a str) -> BoxFuture<'a, LedgerResult<bool>> {
        Box::pin(async move {
            let key = (repo.to_string(), commit.to_string(), path.to_string());
            if let Some(&found) = self.paths.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
                return Ok(found);
            }
            let found = self.inner.path_exists(repo, commit, path).await?;
            self.paths.lock().unwrap_or_else(|e| e.into_inner()).insert(key, found);
            Ok(found)
        })
    }

    fn read_file<'a>(&'a self, repo: &'a str, commit: &'a str, path: &'a str) -> BoxFuture<'a, LedgerResult<Option<String>>> {
        self.inner.read_file(repo, commit, path)
    }
}

/// Percent-encodes a GitLab project path for `/projects/:id` ("group/name" -> "group%2Fname").
pub fn encode_project_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 8);
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A GitLab instance (a self-hosted GitLab at http://forge:8929, gitlab.com, ...): `GET /api/v4/projects/:path` for a repo,
/// `GET /api/v4/projects/:path/repository/commits/:sha` for a commit, `:path` URL-encoded. 200 is found; 404 is not
/// found (GitLab also answers 404 for a private project without a token that can read it); anything else (401 for a bad
/// token, an outage) is an error, never a pass. The token is sent as `PRIVATE-TOKEN` and never logged or put in an error.
pub struct GitLab {
    client: reqwest::Client,
    url: String,
    label: String,
    token: Option<String>,
}

impl GitLab {
    /// `url` is the instance root (http://forge:8929; a trailing /api/v4 is accepted); `label` names it in errors.
    pub fn new(url: &str, label: &str, token: Option<String>) -> LedgerResult<Self> {
        let client = reqwest::Client::builder()
            .user_agent(concat!("emcp-ledger/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| LedgerError::Internal(format!("GitLab client: {e}")))?;
        let url = url.trim().trim_end_matches('/');
        let url = url.strip_suffix("/api/v4").unwrap_or(url).to_string();
        Ok(Self { client, url, label: label.to_string(), token: token.filter(|t| !t.trim().is_empty()) })
    }
}

impl CodeHost for GitLab {
    fn exists<'a>(&'a self, repo: &'a str, commit: Option<&'a str>) -> BoxFuture<'a, LedgerResult<bool>> {
        Box::pin(async move {
            let project = format!("{}/api/v4/projects/{}", self.url, encode_project_path(repo));
            let url = match commit {
                Some(c) => format!("{project}/repository/commits/{}", encode_project_path(c)),
                None => project,
            };
            let mut rq = self.client.get(url);
            if let Some(t) = &self.token {
                rq = rq.header("PRIVATE-TOKEN", t);
            }
            // without_url: the request error never carries the URL (no secret is in it, but keep errors short)
            let resp = rq.send().await.map_err(|e| LedgerError::Internal(format!("{} check of {repo} failed: {}", self.label, e.without_url())))?;
            match resp.status().as_u16() {
                200 => Ok(true),
                404 => Ok(false),
                s => Err(LedgerError::Internal(format!("{} check of {repo} answered HTTP {s}", self.label))),
            }
        })
    }

    /// A folder is `GET .../repository/tree?path=:path&ref=:sha` (200); GitLab answers a file there with 404 ("not
    /// treeish"), so a 404 is asked again as a file, `GET .../repository/files/:path?ref=:sha` (200 found, 404 not).
    fn path_exists<'a>(&'a self, repo: &'a str, commit: &'a str, path: &'a str) -> BoxFuture<'a, LedgerResult<bool>> {
        Box::pin(async move {
            let project = format!("{}/api/v4/projects/{}/repository", self.url, encode_project_path(repo));
            let (p, c) = (encode_project_path(path), encode_project_path(commit));
            for url in [format!("{project}/tree?path={p}&ref={c}&per_page=1"), format!("{project}/files/{p}?ref={c}")] {
                let mut rq = self.client.get(url);
                if let Some(t) = &self.token {
                    rq = rq.header("PRIVATE-TOKEN", t);
                }
                let resp = rq
                    .send()
                    .await
                    .map_err(|e| LedgerError::Internal(format!("{} check of {repo}/{path} failed: {}", self.label, e.without_url())))?;
                match resp.status().as_u16() {
                    200 => return Ok(true),
                    404 => continue,
                    s => return Err(LedgerError::Internal(format!("{} check of {repo}/{path} answered HTTP {s}", self.label))),
                }
            }
            Ok(false)
        })
    }

    fn read_file<'a>(&'a self, repo: &'a str, commit: &'a str, path: &'a str) -> BoxFuture<'a, LedgerResult<Option<String>>> {
        let project = format!("{}/api/v4/projects/{}/repository", self.url, encode_project_path(repo));
        let mut rq = self.client.get(format!("{project}/files/{}/raw?ref={}", encode_project_path(path), encode_project_path(commit)));
        if let Some(t) = &self.token {
            rq = rq.header("PRIVATE-TOKEN", t);
        }
        Box::pin(read_text(rq, format!("{} read of {repo}/{path}", self.label)))
    }
}

/// Authentication mode for a [`Forgejo`] code host client.
/// Credentials are always redacted in `Debug` and never logged or returned in errors.
enum ForgejoAuth {
    None,
    Token(String),
    Basic { user: String, password: String },
}

impl std::fmt::Debug for ForgejoAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::Token(_) => f.write_str("Token(<redacted>)"),
            Self::Basic { .. } => f.write_str("Basic(<redacted>)"),
        }
    }
}

/// A Forgejo / Gitea instance (`GET /api/v1/repos/{owner}/{repo}` for a repo,
/// `GET /api/v1/repos/{owner}/{repo}/git/commits/{sha}` for a commit,
/// `GET /api/v1/repos/{owner}/{repo}/contents/{path}?ref={sha}` for a path). 200 is found; 404 and 422 are not found;
/// anything else is an error, never a pass. Only HTTP status codes are inspected (file contents are never read or
/// persisted). Credentials are sent via HTTP Basic Auth (admin service account) or `Authorization: token <token>`,
/// redacted in `Debug`, and never logged or returned in errors.
pub struct Forgejo {
    client: reqwest::Client,
    url: String,
    label: String,
    auth: ForgejoAuth,
}

impl std::fmt::Debug for Forgejo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Forgejo")
            .field("url", &self.url)
            .field("label", &self.label)
            .field("auth", &self.auth)
            .finish()
    }
}

impl Forgejo {
    /// `url` is the instance root (https://git.example.com; a trailing /api/v1 is accepted); `label` names it in errors.
    pub fn new(url: &str, label: &str, token: Option<String>) -> LedgerResult<Self> {
        let client = reqwest::Client::builder()
            .user_agent(concat!("emcp-ledger/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| LedgerError::Internal(format!("Forgejo client: {e}")))?;
        let url = url.trim().trim_end_matches('/');
        let url = url.strip_suffix("/api/v1").unwrap_or(url).to_string();
        let auth = match token.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()) {
            Some(t) => ForgejoAuth::Token(t),
            None => ForgejoAuth::None,
        };
        Ok(Self { client, url, label: label.to_string(), auth })
    }

    /// Builds a Forgejo client authenticated with HTTP Basic Auth (e.g. the server-side Forgejo admin service
    /// account so private personal forks can be verified for commit and path existence).
    /// If either `user` or `password` is empty/whitespace, falls back to unauthenticated.
    pub fn with_basic_auth(
        url: &str,
        label: &str,
        user: impl Into<String>,
        password: impl Into<String>,
    ) -> LedgerResult<Self> {
        let mut client = Self::new(url, label, None)?;
        let user = user.into();
        let password = password.into();
        let (u, p) = (user.trim(), password.trim());
        if !u.is_empty() && !p.is_empty() {
            client.auth = ForgejoAuth::Basic { user: u.to_string(), password: p.to_string() };
        }
        Ok(client)
    }

    fn apply_auth(&self, rq: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.auth {
            ForgejoAuth::None => rq,
            ForgejoAuth::Token(t) => rq.header("Authorization", format!("token {t}")),
            ForgejoAuth::Basic { user, password } => rq.basic_auth(user, Some(password)),
        }
    }
}

impl CodeHost for Forgejo {
    fn exists<'a>(&'a self, repo: &'a str, commit: Option<&'a str>) -> BoxFuture<'a, LedgerResult<bool>> {
        Box::pin(async move {
            let url = match commit {
                Some(c) => format!("{}/api/v1/repos/{repo}/git/commits/{}", self.url, encode_project_path(c)),
                None => format!("{}/api/v1/repos/{repo}", self.url),
            };
            let rq = self.apply_auth(self.client.get(url));
            let resp = rq.send().await.map_err(|e| {
                crate::metrics::record_upstream_error(
                    crate::metrics::UpstreamService::Forgejo,
                    crate::metrics::classify_reqwest_error(&e),
                );
                LedgerError::Internal(format!("{} check of {repo} failed: {}", self.label, e.without_url()))
            })?;
            match resp.status().as_u16() {
                200 => Ok(true),
                404 | 422 => Ok(false),
                s => {
                    crate::metrics::record_upstream_error(
                        crate::metrics::UpstreamService::Forgejo,
                        crate::metrics::classify_http_status(s),
                    );
                    Err(LedgerError::Internal(format!("{} check of {repo} answered HTTP {s}", self.label)))
                }
            }
        })
    }

    fn path_exists<'a>(&'a self, repo: &'a str, commit: &'a str, path: &'a str) -> BoxFuture<'a, LedgerResult<bool>> {
        Box::pin(async move {
            let url = format!("{}/api/v1/repos/{repo}/contents/{}?ref={}", self.url, encode_code_path(path), encode_project_path(commit));
            let rq = self.apply_auth(self.client.get(url));
            let resp = rq.send().await.map_err(|e| {
                crate::metrics::record_upstream_error(
                    crate::metrics::UpstreamService::Forgejo,
                    crate::metrics::classify_reqwest_error(&e),
                );
                LedgerError::Internal(format!("{} check of {repo}/{path} failed: {}", self.label, e.without_url()))
            })?;
            match resp.status().as_u16() {
                200 => Ok(true),
                404 | 422 => Ok(false),
                s => {
                    crate::metrics::record_upstream_error(
                        crate::metrics::UpstreamService::Forgejo,
                        crate::metrics::classify_http_status(s),
                    );
                    Err(LedgerError::Internal(format!("{} check of {repo}/{path} answered HTTP {s}", self.label)))
                }
            }
        })
    }

    fn read_file<'a>(&'a self, repo: &'a str, commit: &'a str, path: &'a str) -> BoxFuture<'a, LedgerResult<Option<String>>> {
        let url = format!("{}/api/v1/repos/{repo}/raw/{}?ref={}", self.url, encode_code_path(path), encode_project_path(commit));
        Box::pin(read_text(self.apply_auth(self.client.get(url)), format!("{} read of {repo}/{path}", self.label)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rate_limited_answer_names_its_wait_and_a_plain_403_does_not() {
        let h = |pairs: &[(&'static str, &str)]| {
            let mut m = reqwest::header::HeaderMap::new();
            for (k, v) in pairs {
                m.insert(*k, v.parse().unwrap());
            }
            m
        };
        assert_eq!(rate_limit_wait(&h(&[("retry-after", "30")])), Some(Duration::from_secs(31)));
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let w = rate_limit_wait(&h(&[("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", &(now + 100).to_string())])).unwrap();
        assert!((99..=102).contains(&w.as_secs()), "{w:?}");
        assert_eq!(rate_limit_wait(&h(&[("x-ratelimit-remaining", "12")])), None);
        assert_eq!(rate_limit_wait(&h(&[])), None);
    }

    #[test]
    fn repo_references() {
        let gh = |s: &str| RepoRef::GitHub(s.to_string());
        assert_eq!(parse_repo("kim/th-201"), gh("kim/th-201"));
        assert_eq!(parse_repo(" github.com/kim/th-201/ "), gh("kim/th-201"));
        assert_eq!(parse_repo("https://github.com/kim/th-201.git"), gh("kim/th-201"));
        assert_eq!(parse_repo("git@github.com:kim/th-201.git"), gh("kim/th-201"));
        let other = |h: &str, p: &str| RepoRef::Other { host: h.to_string(), path: p.to_string() };
        assert_eq!(parse_repo("http://forge:8929/acme/monorepo"), other("forge:8929", "acme/monorepo"));
        assert_eq!(parse_repo("https://FORGE:8929/jdoe/research.git/"), other("forge:8929", "jdoe/research"));
        assert_eq!(parse_repo("ssh://git@forge:2222/a/b/c.git"), other("forge:2222", "a/b/c"));
        assert_eq!(parse_repo("gitlab.com/acme/monorepo"), other("gitlab.com", "acme/monorepo"));
        assert_eq!(parse_repo("forge:8929/jdoe/research"), other("forge:8929", "jdoe/research"));
        assert_eq!(parse_repo("git@forge:acme/monorepo.git"), other("forge", "acme/monorepo"));
        assert_eq!(parse_repo("git@forge:jdoe/research"), other("forge", "jdoe/research"));
        assert_eq!(parse_repo("https://github.com/kim/th-201"), gh("kim/th-201"));
        // a bare first segment is a host only when it is configured
        assert_eq!(parse_repo("forge/jdoe/research"), RepoRef::Malformed);
        let known = vec!["forge".to_string()];
        assert_eq!(parse_repo_with("forge/jdoe/research", &known), other("forge", "jdoe/research"));
        assert_eq!(parse_repo_with("kim/th-201", &known), gh("kim/th-201"));
        for bad in ["", "kim", "kim/th-201/x", "kim/th 201", "/th-201"] {
            assert_eq!(parse_repo(bad), RepoRef::Malformed, "{bad}");
        }
    }

    #[test]
    fn code_paths_are_cleaned_checked_and_linked() {
        assert_eq!(clean_code_path(None), None);
        for root in ["", " ", "/", ".", "./"] {
            assert_eq!(clean_code_path(Some(root)), None, "{root:?}");
        }
        assert_eq!(clean_code_path(Some(" ./theories/TH-201/ ")).as_deref(), Some("theories/TH-201"));
        assert_eq!(clean_code_path(Some("/scorers/jeffreys.py")).as_deref(), Some("scorers/jeffreys.py"));
        assert!(code_path_ok("theories/TH-201") && code_path_ok("a b/c.py"));
        for bad in ["a//b", "../x", "a/../b", "a/./b", "a\\b"] {
            assert!(!code_path_ok(bad), "{bad}");
        }
        let gl = NamedCodeHost {
            label: "GitLab forge:8929".into(),
            kind: CodeHostKind::GitLab,
            aliases: vec!["forge:8929".into()],
            web: "http://forge:8929".into(),
            repo_aliases: vec![],
            host: std::sync::Arc::new(Unchecked),
        };
        let fj = NamedCodeHost {
            label: "Forgejo git.example.com".into(),
            kind: CodeHostKind::Forgejo,
            aliases: vec!["git.example.com".into()],
            web: "https://git.example.com".into(),
            repo_aliases: vec![RepoAlias::parse("legacy:8929/oldorg/research", "org/research").unwrap()],
            host: std::sync::Arc::new(Unchecked),
        };
        let hosts = [gl, fj];
        let url = |r: &str, c: Option<&str>, p: Option<&str>| code_url(r, c, p, &hosts);
        assert_eq!(url("kim/lab", Some("abc"), None).as_deref(), Some("https://github.com/kim/lab/tree/abc"));
        assert_eq!(url("kim/lab", Some("abc"), Some("theories/TH 1")).as_deref(), Some("https://github.com/kim/lab/tree/abc/theories/TH%201"));
        assert_eq!(url("kim/lab", None, None).as_deref(), Some("https://github.com/kim/lab"));
        assert_eq!(url("kim/lab", None, Some("benchmarks/bm")).as_deref(), Some("https://github.com/kim/lab/tree/HEAD/benchmarks/bm"));
        assert_eq!(url("git@forge:dn/research", Some("abc"), Some("q/x")).as_deref(), Some("http://forge:8929/dn/research/-/tree/abc/q/x"));
        assert_eq!(url("git@forge:dn/research", None, None).as_deref(), Some("http://forge:8929/dn/research"));
        assert_eq!(
            url("https://git.example.com/org/research", Some("abc1234"), Some("theories/TH 1")).as_deref(),
            Some("https://git.example.com/org/research/src/commit/abc1234/theories/TH%201")
        );
        assert_eq!(
            url("https://git.example.com/org/research", Some("abc1234"), None).as_deref(),
            Some("https://git.example.com/org/research/src/commit/abc1234")
        );
        assert_eq!(url("https://git.example.com/org/research", None, None).as_deref(), Some("https://git.example.com/org/research"));
        assert_eq!(
            url("https://git.example.com/org/research", None, Some("benchmarks/bm")).as_deref(),
            Some("https://git.example.com/org/research/src/commit/HEAD/benchmarks/bm")
        );
        for legacy in [
            "legacy:8929/oldorg/research",
            "http://legacy:8929/oldorg/research",
            "legacy/oldorg/research",
            "git@legacy:oldorg/research.git",
        ] {
            assert_eq!(canonicalize_repo(legacy, &hosts), "https://git.example.com/org/research", "{legacy}");
            assert_eq!(
                url(legacy, Some("abc1234"), Some("theories/TH-1")).as_deref(),
                Some("https://git.example.com/org/research/src/commit/abc1234/theories/TH-1"),
                "{legacy}"
            );
        }
        assert_eq!(url("kim/lab", Some("abc"), Some("../x")), None);
        assert_eq!(url("kim/lab", Some("a b"), None), None);
    }

    #[test]
    fn host_aliases_match_with_or_without_the_port() {
        let a = vec!["forge:8929".to_string(), "gitlab.example".to_string()];
        assert!(host_matches("forge", &a));
        assert!(host_matches("FORGE:8929", &a));
        assert!(host_matches("gitlab.example:443", &a));
        assert!(!host_matches("elsewhere", &a));
        assert!(!host_matches("forge.example", &a));
    }

    #[test]
    fn gitlab_paths_are_url_encoded() {
        assert_eq!(encode_project_path("jdoe/research"), "jdoe%2Fresearch");
        assert_eq!(encode_project_path("a/b.c/d_e-f"), "a%2Fb.c%2Fd_e-f");
        assert!(path_ok("jdoe/research") && path_ok("a/b/c"));
        assert!(!path_ok("research") && !path_ok("a//b") && !path_ok("a/b c"));
    }

    #[test]
    fn forgejo_env_base_emits_forgejo_urls_even_without_code_hosts_entry() {
        let base = Some("https://git.theorycraft.gigamind.io");
        assert_eq!(
            code_url_with_forgejo_base(
                "https://git.theorycraft.gigamind.io/theorycraft/research",
                Some("deadbeef"),
                Some("theories/TH-01"),
                &[],
                base
            )
            .as_deref(),
            Some("https://git.theorycraft.gigamind.io/theorycraft/research/src/commit/deadbeef/theories/TH-01")
        );
        assert_eq!(
            code_url_with_forgejo_base(
                "https://git.theorycraft.gigamind.io/theorycraft/research",
                Some("deadbeef"),
                None,
                &[],
                base
            )
            .as_deref(),
            Some("https://git.theorycraft.gigamind.io/theorycraft/research/src/commit/deadbeef")
        );
        // Even if code_hosts lists the host with default GitLab kind, matching THEORYCRAFT_FORGEJO_URL still emits Forgejo URLs.
        let misconfigured = [NamedCodeHost {
            label: "GitLab git.theorycraft.gigamind.io".into(),
            kind: CodeHostKind::GitLab,
            aliases: vec!["git.theorycraft.gigamind.io".into()],
            web: "https://git.theorycraft.gigamind.io".into(),
            repo_aliases: vec![],
            host: std::sync::Arc::new(Unchecked),
        }];
        assert_eq!(
            code_url_with_forgejo_base(
                "https://git.theorycraft.gigamind.io/theorycraft/research",
                Some("deadbeef"),
                Some("theories/TH-01"),
                &misconfigured,
                base
            )
            .as_deref(),
            Some("https://git.theorycraft.gigamind.io/theorycraft/research/src/commit/deadbeef/theories/TH-01")
        );
    }

    #[test]
    fn forgejo_code_host_config_parses_kind_and_repo_aliases() {
        let cfg: crate::v2::CodeHostConfig = serde_json::from_value(serde_json::json!({
            "kind": "forgejo",
            "url": "https://git.theorycraft.gigamind.io",
            "token_env": "THEORYCRAFT_TEST_UNSET_FORGEJO_TOKEN",
            "repo_aliases": {
                "legacy:8929/oldorg/research": "theorycraft/research"
            }
        }))
        .unwrap();
        let h = cfg.build().unwrap().unwrap();
        assert_eq!(h.kind, CodeHostKind::Forgejo);
        assert_eq!(h.label, "Forgejo git.theorycraft.gigamind.io");
        assert_eq!(h.web, "https://git.theorycraft.gigamind.io");
        assert_eq!(h.repo_aliases.len(), 1);
        assert_eq!(
            code_url("git@legacy:oldorg/research.git", Some("abc1234"), Some("q/run.py"), &[h.clone()]).as_deref(),
            Some("https://git.theorycraft.gigamind.io/theorycraft/research/src/commit/abc1234/q/run.py")
        );

        let gitea_cfg: crate::v2::CodeHostConfig = serde_json::from_value(serde_json::json!({
            "kind": "gitea",
            "url": "https://git.example.com/api/v1"
        }))
        .unwrap();
        let gh = gitea_cfg.build().unwrap().unwrap();
        assert_eq!(gh.kind, CodeHostKind::Forgejo);
        assert_eq!(gh.web, "https://git.example.com");
    }

    #[test]
    fn forgejo_debug_redacts_token_and_basic_credentials() {
        let with_tok = Forgejo::new("https://git.example.com", "Forgejo test", Some("super-secret-token".into())).unwrap();
        let dbg_tok = format!("{with_tok:?}");
        assert!(!dbg_tok.contains("super-secret-token"), "token leaked in Debug: {dbg_tok}");
        assert!(dbg_tok.contains("Token(<redacted>)"), "{dbg_tok}");

        let with_basic =
            Forgejo::with_basic_auth("https://git.example.com", "Forgejo test", "fj-admin-user", "fj-admin-secret-pass")
                .unwrap();
        let dbg_basic = format!("{with_basic:?}");
        assert!(!dbg_basic.contains("fj-admin-user"), "admin user leaked in Debug: {dbg_basic}");
        assert!(!dbg_basic.contains("fj-admin-secret-pass"), "admin password leaked in Debug: {dbg_basic}");
        assert!(dbg_basic.contains("Basic(<redacted>)"), "{dbg_basic}");

        let anon = Forgejo::with_basic_auth("https://git.example.com", "Forgejo test", " ", "pass").unwrap();
        let dbg_anon = format!("{anon:?}");
        assert!(dbg_anon.contains("None"), "{dbg_anon}");
    }
}
