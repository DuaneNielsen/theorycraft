//! A loopback stand-in for the code hosts the ledger's code check asks (docs/code-hosts.md, docs/submitting-runs.md):
//! GitHub's API (`GET /repos/{owner}/{name}[/commits/{sha}|/contents/{path}?ref=]`) and a GitLab's (`GET /api/v4/projects/
//! {path}[/repository/commits/{sha}|/repository/tree?path=&ref=|/repository/files/{path}?ref=]`) on one port. Every repo,
//! commit and path exists except a commit `deadbee` and anything named `nope` (a repo or a path), so a test can cite
//! any code and still provoke code_not_found. Never a real host.
//!
//! Included by the emcp-testkit crates with `#[path]`; not every crate uses every helper.
#![allow(dead_code)]

use std::sync::{Arc, Mutex};

pub struct CodeMock {
    pub url: String,
    pub seen: Arc<Mutex<Vec<String>>>,
}

impl CodeMock {
    pub async fn start() -> Self {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen2 = seen.clone();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            let seen = seen2.clone();
            async move {
                // the path, with the query when there is one (a path check's path and ref are query parameters)
                let asked = uri.path_and_query().map_or_else(|| uri.path().to_string(), |p| p.as_str().to_string());
                seen.lock().unwrap().push(asked.clone());
                let missing = asked.contains("deadbee") || asked.contains("nope");
                let api = asked.starts_with("/repos/") || asked.starts_with("/api/v4/projects/");
                if api && !missing { axum::http::StatusCode::OK } else { axum::http::StatusCode::NOT_FOUND }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, seen }
    }

    /// The `app` keys (YAML flow mapping entries) that point the ledger's code check here: GitHub's API root, and a
    /// GitLab code host also named `gitlab.example` (so "https://gitlab.example/group/name" is checked here too).
    pub fn app_yaml(&self) -> String {
        format!("github_api: \"{0}\", code_hosts: [{{kind: gitlab, url: \"{0}\", hosts: [gitlab.example]}}]", self.url)
    }

    /// The paths asked so far.
    pub fn asked(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}
