//! Phase 1 code check (multi-user): the repo and commit a benchmark,
//! a scorer or a submitted run names must exist on its code host: GitHub, or a GitLab configured in `app.code_hosts`
//! (docs/code-hosts.md), and a path inside the repo, when one is given, must exist at that commit. One API call
//! each (two for a file on GitLab), nothing is cloned or run. Each check sits behind [`CodeHost`] so
//! tests stub it and never reach a real host; the v2 server installs [`GitHub`] and one [`GitLab`] per configured host.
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

/// A configured code host other than GitHub (`app.code_hosts`): the names a reference may use for it and its check.
#[derive(Clone)]
pub struct NamedCodeHost {
    /// How refusals and errors name it ("GitLab forge:8929").
    pub label: String,
    /// Host names a code_ref may use for it ("forge", "forge:8929"); matched with or without a port, case-insensitive.
    pub aliases: Vec<String>,
    /// The host's web root ("http://forge:8929"), where a commit's page is linked.
    pub web: String,
    pub host: std::sync::Arc<dyn CodeHost>,
}

/// The web page of `commit` in `repo` (at `path`, a folder or file in it, when given), for a link:
/// github.com/owner/name/tree/commit[/path] on GitHub, <web root>/group/name/-/tree/commit[/path] on a configured
/// GitLab. With no commit (a benchmark that named only its repo) the repo's own page, or the path at HEAD. None for a
/// repo on an unconfigured host, a malformed repo, a commit that is not a plain ref name or a malformed path.
pub fn code_url(repo: &str, commit: Option<&str>, path: Option<&str>, hosts: &[NamedCodeHost]) -> Option<String> {
    let commit = commit.map(str::trim).filter(|c| !c.is_empty());
    if commit.is_some_and(|c| !c.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))) {
        return None;
    }
    let path = clean_code_path(path);
    if path.as_deref().is_some_and(|p| !code_path_ok(p)) {
        return None;
    }
    let tail = match (commit, path.as_deref()) {
        (None, None) => String::new(),
        (c, None) => format!("/tree/{}", c.unwrap_or("HEAD")),
        (c, Some(p)) => format!("/tree/{}/{}", c.unwrap_or("HEAD"), encode_code_path(p)),
    };
    let known: Vec<String> = hosts.iter().flat_map(|h| h.aliases.iter().cloned()).collect();
    match parse_repo_with(repo, &known) {
        RepoRef::GitHub(r) => Some(format!("https://github.com/{r}{tail}")),
        RepoRef::Other { host, path: repo_path } => {
            let h = hosts.iter().find(|h| host_matches(&host, &h.aliases))?;
            let tail = if tail.is_empty() { tail } else { format!("/-{tail}") };
            Some(format!("{}/{repo_path}{tail}", h.web.trim_end_matches('/')))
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
pub struct GitHub {
    client: reqwest::Client,
    api: String,
    token: Option<String>,
}

impl GitHub {
    /// `api` is the API root (https://api.github.com); `token` raises the rate limit and reaches private repos.
    pub fn new(api: &str, token: Option<String>) -> LedgerResult<Self> {
        let client = reqwest::Client::builder()
            .user_agent(concat!("emcp-ledger/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| LedgerError::Internal(format!("GitHub client: {e}")))?;
        Ok(Self { client, api: api.trim_end_matches('/').to_string(), token: token.filter(|t| !t.trim().is_empty()) })
    }
}

impl CodeHost for GitHub {
    fn exists<'a>(&'a self, repo: &'a str, commit: Option<&'a str>) -> BoxFuture<'a, LedgerResult<bool>> {
        Box::pin(async move {
            let url = match commit {
                Some(c) => format!("{}/repos/{repo}/commits/{c}", self.api),
                None => format!("{}/repos/{repo}", self.api),
            };
            let mut rq = self.client.get(url).header("Accept", "application/vnd.github+json").header("X-GitHub-Api-Version", "2022-11-28");
            if let Some(t) = &self.token {
                rq = rq.bearer_auth(t);
            }
            let resp = rq.send().await.map_err(|e| LedgerError::Internal(format!("GitHub check of {repo} failed: {e}")))?;
            match resp.status().as_u16() {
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
            let mut rq = self.client.get(url).header("Accept", "application/vnd.github.object+json").header("X-GitHub-Api-Version", "2022-11-28");
            if let Some(t) = &self.token {
                rq = rq.bearer_auth(t);
            }
            let resp = rq.send().await.map_err(|e| LedgerError::Internal(format!("GitHub check of {repo}/{path} failed: {e}")))?;
            match resp.status().as_u16() {
                200 => Ok(true),
                404 | 422 => Ok(false),
                s => Err(LedgerError::Internal(format!("GitHub check of {repo}/{path} answered HTTP {s}"))),
            }
        })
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let gl = NamedCodeHost { label: "GitLab forge:8929".into(), aliases: vec!["forge:8929".into()], web: "http://forge:8929".into(), host: std::sync::Arc::new(Unchecked) };
        let hosts = [gl];
        let url = |r: &str, c: Option<&str>, p: Option<&str>| code_url(r, c, p, &hosts);
        assert_eq!(url("kim/lab", Some("abc"), None).as_deref(), Some("https://github.com/kim/lab/tree/abc"));
        assert_eq!(url("kim/lab", Some("abc"), Some("theories/TH 1")).as_deref(), Some("https://github.com/kim/lab/tree/abc/theories/TH%201"));
        assert_eq!(url("kim/lab", None, None).as_deref(), Some("https://github.com/kim/lab"));
        assert_eq!(url("kim/lab", None, Some("benchmarks/bm")).as_deref(), Some("https://github.com/kim/lab/tree/HEAD/benchmarks/bm"));
        assert_eq!(url("git@forge:dn/research", Some("abc"), Some("q/x")).as_deref(), Some("http://forge:8929/dn/research/-/tree/abc/q/x"));
        assert_eq!(url("git@forge:dn/research", None, None).as_deref(), Some("http://forge:8929/dn/research"));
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
}
