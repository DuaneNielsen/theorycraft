//! In-process mock Forgejo HTTP server for testing `get_repo_push_token` provisioning.
//! Simulates Forgejo v1 admin/user/org/team/repo/token endpoints and records every call for assertions.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct MockUser {
    pub id: i64,
    pub login: String,
    pub login_name: String,
    pub email: String,
    pub full_name: String,
    pub source_id: i64,
}

#[derive(Debug, Clone)]
pub struct MockTeam {
    pub id: i64,
    pub org: String,
    pub name: String,
    pub permission: String,
    pub includes_all_repositories: bool,
    pub repos: BTreeSet<String>,
    pub members: BTreeSet<String>,
}

#[derive(Debug, Clone)]
pub struct MockToken {
    pub id: i64,
    pub name: String,
    pub scopes: Vec<String>,
    pub sha1: String,
}

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub auth: Option<String>,
    pub sudo: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MockPrFile {
    pub filename: String,
    pub status: String,
    pub additions: u64,
    pub deletions: u64,
    pub changes: u64,
    pub previous_filename: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MockPr {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub author: String,
    pub state: String,
    pub draft: bool,
    pub mergeable: bool,
    pub head_repo: String,
    pub head_branch: String,
    pub base_branch: String,
    pub html_url: String,
    pub created_at: String,
    pub updated_at: String,
    pub files: Vec<MockPrFile>,
}

#[derive(Debug, Clone)]
pub struct MockMergeRecord {
    pub repo: String,
    pub number: u64,
    pub method: String,
    pub delete_branch_after_merge: bool,
    pub sudo: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MockFork {
    pub owner: String,
    pub name: String,
    pub default_branch: String,
    pub updated_at: String,
}

#[derive(Debug, Clone)]
pub struct MockFile {
    pub sha: String,
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct MockLabel {
    pub id: i64,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct MockIssue {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub state: String,
    pub author: String,
    pub labels: Vec<MockLabel>,
    pub html_url: String,
    pub created_at: String,
    pub updated_at: String,
    pub sudo: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct MockTree {
    pub commit_sha: String,
    pub files: BTreeMap<String, MockFile>,
}

#[derive(Default)]
pub struct MockState {
    pub base_url: String,
    pub expected_admin_auth: Option<String>,
    pub upstream_exists: bool,
    pub next_id: i64,
    pub users: Vec<MockUser>,
    pub teams: Vec<MockTeam>,
    pub repos: BTreeSet<String>, // "owner/name"
    pub private_repos: BTreeSet<String>, // those of `repos` that are private
    pub tokens: BTreeMap<String, Vec<MockToken>>, // username -> tokens
    pub prs: BTreeMap<String, Vec<MockPr>>, // "owner/name" -> PRs
    pub merges: Vec<MockMergeRecord>,
    pub issues: BTreeMap<String, Vec<MockIssue>>, // "owner/name" -> Issues
    pub labels: BTreeMap<String, Vec<MockLabel>>, // "owner/name" -> Labels
    pub forks_of: BTreeMap<String, Vec<MockFork>>, // "owner/repo" -> forks
    pub repo_trees: BTreeMap<String, MockTree>, // "owner/repo" -> tree
    pub requests: Vec<RecordedRequest>,
    pub user_lookup_delay: Option<std::time::Duration>,
    pub label_lookup_delay: Option<std::time::Duration>,
    pub create_issue_delay: Option<std::time::Duration>,
    pub create_org_repo_delay: Option<std::time::Duration>,
    pub create_org_repo_status: Option<u16>, // answer this instead of making the repo
    pub not_seen_yet: BTreeMap<String, usize>, // "owner/name" -> how many more looks miss a repo that is there
}

impl MockState {
    fn alloc_id(&mut self) -> i64 {
        self.next_id += 1;
        self.next_id
    }
}

pub struct ForgejoMock {
    pub url: String,
    pub state: Arc<Mutex<MockState>>,
}

impl ForgejoMock {
    pub async fn start(expected_admin_auth: Option<String>, upstream_exists: bool) -> Self {
        let mut st = MockState {
            expected_admin_auth,
            upstream_exists,
            next_id: 100,
            ..Default::default()
        };
        if upstream_exists {
            st.repos.insert("theorycraft/research".to_string());
        }
        let state = Arc::new(Mutex::new(st));
        let app = Router::new()
            .route("/api/v1/admin/users", get(list_admin_users).post(create_admin_user))
            .route("/api/v1/users/{username}", get(get_user))
            .route("/api/v1/orgs/{org}/teams", get(list_teams).post(create_team))
            .route("/api/v1/teams/{id}/repos/{org}/{repo}", put(add_team_repo))
            .route("/api/v1/teams/{id}/members/{username}", put(add_team_member))
            .route("/api/v1/repos/{owner}/{repo}", get(get_repo))
            .route("/api/v1/repos/{owner}/{repo}/pulls", get(list_pulls))
            .route("/api/v1/repos/{owner}/{repo}/pulls/{number}", get(get_pull))
            .route("/api/v1/repos/{owner}/{repo}/pulls/{number}/files", get(get_pull_files))
            .route("/api/v1/repos/{owner}/{repo}/pulls/{number}/merge", post(merge_pull))
            .route("/api/v1/repos/{owner}/{repo}/issues", get(list_issues).post(create_issue))
            .route("/api/v1/repos/{owner}/{repo}/labels", get(list_labels))
            .route("/api/v1/repos/{org}/{repo}/forks", get(list_forks).post(fork_repo))
            .route("/api/v1/repos/{owner}/{repo}/git/trees/{sha}", get(get_git_tree))
            .route("/api/v1/repos/{owner}/{repo}/contents/{*path}", get(get_file_contents).put(update_file))
            .route("/api/v1/user/repos", post(create_personal_repo))
            .route("/api/v1/orgs/{org}/repos", post(create_org_repo))
            .route("/api/v1/users/{username}/tokens", get(list_tokens).post(create_token))
            .route("/api/v1/users/{username}/tokens/{id}", delete(delete_token))
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        state.lock().unwrap().base_url = url.clone();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self { url, state }
    }

    pub fn set_repo_tree(&self, owner: &str, repo: &str, commit_sha: &str, files: Vec<(&str, &str, &str)>) {
        let mut s = self.state.lock().unwrap();
        let full = format!("{owner}/{repo}");
        s.repos.insert(full.clone());
        let mut map = BTreeMap::new();
        for (path, sha, content) in files {
            map.insert(
                path.to_string(),
                MockFile {
                    sha: sha.to_string(),
                    content: content.to_string(),
                },
            );
        }
        s.repo_trees.insert(
            full,
            MockTree {
                commit_sha: commit_sha.to_string(),
                files: map,
            },
        );
    }

    pub fn add_fork(
        &self,
        upstream_owner: &str,
        upstream_repo: &str,
        fork_owner: &str,
        fork_name: &str,
        default_branch: &str,
        updated_at: &str,
    ) {
        let mut s = self.state.lock().unwrap();
        let key = format!("{upstream_owner}/{upstream_repo}");
        s.repos.insert(format!("{fork_owner}/{fork_name}"));
        s.forks_of.entry(key).or_default().push(MockFork {
            owner: fork_owner.to_string(),
            name: fork_name.to_string(),
            default_branch: default_branch.to_string(),
            updated_at: updated_at.to_string(),
        });
    }
}

fn check_auth(state: &mut MockState, headers: &HeaderMap, method: &str, path: &str) -> Result<Option<String>, StatusCode> {
    let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).map(ToOwned::to_owned);
    let sudo = headers.get("sudo").and_then(|v| v.to_str().ok()).map(ToOwned::to_owned);
    state.requests.push(RecordedRequest {
        method: method.to_string(),
        path: path.to_string(),
        auth: auth.clone(),
        sudo: sudo.clone(),
    });
    if let Some(expected) = &state.expected_admin_auth {
        if auth.as_deref() != Some(expected.as_str()) {
            return Err(StatusCode::UNAUTHORIZED);
        }
    }
    Ok(sudo)
}

async fn list_admin_users(State(st): State<Arc<Mutex<MockState>>>, headers: HeaderMap) -> Result<Json<Value>, StatusCode> {
    let delay = st.lock().unwrap().user_lookup_delay;
    if let Some(d) = delay {
        tokio::time::sleep(d).await;
    }
    let mut s = st.lock().unwrap();
    check_auth(&mut s, &headers, "GET", "/api/v1/admin/users")?;
    let list: Vec<Value> = s
        .users
        .iter()
        .map(|u| {
            json!({
                "id": u.id,
                "login": u.login,
                "login_name": u.login_name,
                "email": u.email,
                "full_name": u.full_name,
                "source_id": u.source_id,
            })
        })
        .collect();
    Ok(Json(Value::Array(list)))
}

async fn create_admin_user(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), StatusCode> {
    let mut s = st.lock().unwrap();
    check_auth(&mut s, &headers, "POST", "/api/v1/admin/users")?;
    let login = body["username"].as_str().ok_or(StatusCode::UNPROCESSABLE_ENTITY)?.to_string();
    if s.users.iter().any(|u| u.login.eq_ignore_ascii_case(&login)) {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let id = s.alloc_id();
    let user = MockUser {
        id,
        login: login.clone(),
        login_name: body["login_name"].as_str().unwrap_or("").to_string(),
        email: body["email"].as_str().unwrap_or("").to_string(),
        full_name: body["full_name"].as_str().unwrap_or("").to_string(),
        source_id: body["source_id"].as_i64().unwrap_or(0),
    };
    let resp = json!({
        "id": user.id,
        "login": user.login,
        "login_name": user.login_name,
        "email": user.email,
        "full_name": user.full_name,
        "source_id": user.source_id,
    });
    s.users.push(user);
    Ok((StatusCode::CREATED, Json(resp)))
}

async fn get_user(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path(username): Path<String>,
) -> Result<Json<Value>, StatusCode> {
    let mut s = st.lock().unwrap();
    check_auth(&mut s, &headers, "GET", &format!("/api/v1/users/{username}"))?;
    let u = s
        .users
        .iter()
        .find(|u| u.login.eq_ignore_ascii_case(&username))
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(json!({
        "id": u.id,
        "login": u.login,
        "login_name": u.login_name,
        "email": u.email,
        "full_name": u.full_name,
        "source_id": u.source_id,
    })))
}

async fn list_teams(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Result<Json<Value>, StatusCode> {
    let mut s = st.lock().unwrap();
    check_auth(&mut s, &headers, "GET", &format!("/api/v1/orgs/{org}/teams"))?;
    let list: Vec<Value> = s
        .teams
        .iter()
        .filter(|t| t.org == org)
        .map(|t| json!({"id": t.id, "name": t.name, "permission": t.permission}))
        .collect();
    Ok(Json(Value::Array(list)))
}

async fn create_team(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), StatusCode> {
    let mut s = st.lock().unwrap();
    check_auth(&mut s, &headers, "POST", &format!("/api/v1/orgs/{org}/teams"))?;
    let id = s.alloc_id();
    let team = MockTeam {
        id,
        org,
        name: body["name"].as_str().unwrap_or("").to_string(),
        permission: body["permission"].as_str().unwrap_or("").to_string(),
        includes_all_repositories: body["includes_all_repositories"].as_bool().unwrap_or(false),
        repos: BTreeSet::new(),
        members: BTreeSet::new(),
    };
    let resp = json!({"id": team.id, "name": team.name, "permission": team.permission});
    s.teams.push(team);
    Ok((StatusCode::CREATED, Json(resp)))
}

async fn add_team_repo(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path((id, org, repo)): Path<(i64, String, String)>,
) -> Result<StatusCode, StatusCode> {
    let mut s = st.lock().unwrap();
    check_auth(&mut s, &headers, "PUT", &format!("/api/v1/teams/{id}/repos/{org}/{repo}"))?;
    let team = s.teams.iter_mut().find(|t| t.id == id).ok_or(StatusCode::NOT_FOUND)?;
    team.repos.insert(format!("{org}/{repo}"));
    Ok(StatusCode::NO_CONTENT)
}

async fn add_team_member(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path((id, username)): Path<(i64, String)>,
) -> Result<StatusCode, StatusCode> {
    let mut s = st.lock().unwrap();
    check_auth(&mut s, &headers, "PUT", &format!("/api/v1/teams/{id}/members/{username}"))?;
    let team = s.teams.iter_mut().find(|t| t.id == id).ok_or(StatusCode::NOT_FOUND)?;
    team.members.insert(username);
    Ok(StatusCode::NO_CONTENT)
}

async fn get_repo(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
) -> Result<Json<Value>, StatusCode> {
    let mut s = st.lock().unwrap();
    check_auth(&mut s, &headers, "GET", &format!("/api/v1/repos/{owner}/{repo}"))?;
    let full = format!("{owner}/{repo}");
    if let Some(left) = s.not_seen_yet.get_mut(&full).filter(|left| **left > 0) {
        *left -= 1;
        return Err(StatusCode::NOT_FOUND);
    }
    if s.repos.contains(&full) {
        Ok(Json(json!({"full_name": full, "private": s.private_repos.contains(&full)})))
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}

async fn list_forks(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path((org, repo)): Path<(String, String)>,
) -> Result<Json<Value>, StatusCode> {
    let mut s = st.lock().unwrap();
    check_auth(&mut s, &headers, "GET", &format!("/api/v1/repos/{org}/{repo}/forks"))?;
    let key = format!("{org}/{repo}");
    let base_url = s.base_url.clone();
    let list: Vec<Value> = s
        .forks_of
        .get(&key)
        .into_iter()
        .flatten()
        .map(|f| {
            json!({
                "name": f.name,
                "full_name": format!("{}/{}", f.owner, f.name),
                "owner": { "login": f.owner, "username": f.owner },
                "html_url": format!("{base_url}/{}/{}", f.owner, f.name),
                "default_branch": f.default_branch,
                "updated_at": f.updated_at,
                "fork": true,
            })
        })
        .collect();
    Ok(Json(Value::Array(list)))
}

async fn get_git_tree(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path((owner, repo, sha)): Path<(String, String, String)>,
) -> Result<Json<Value>, StatusCode> {
    let mut s = st.lock().unwrap();
    check_auth(&mut s, &headers, "GET", &format!("/api/v1/repos/{owner}/{repo}/git/trees/{sha}"))?;
    let key = format!("{owner}/{repo}");
    let tree = s.repo_trees.get(&key).ok_or(StatusCode::NOT_FOUND)?;
    let entries: Vec<Value> = tree
        .files
        .iter()
        .map(|(path, f)| {
            json!({
                "path": path,
                "mode": "100644",
                "type": "blob",
                "size": f.content.len(),
                "sha": f.sha,
            })
        })
        .collect();
    Ok(Json(json!({
        "sha": tree.commit_sha,
        "tree": entries,
        "truncated": false,
    })))
}

fn mock_base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((triple >> 6) & 0x3f) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(triple & 0x3f) as usize] as char } else { '=' });
    }
    out
}

async fn get_file_contents(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path((owner, repo, path)): Path<(String, String, String)>,
) -> Result<Json<Value>, StatusCode> {
    let mut s = st.lock().unwrap();
    let clean_path = path.trim_start_matches('/');
    check_auth(&mut s, &headers, "GET", &format!("/api/v1/repos/{owner}/{repo}/contents/{clean_path}"))?;
    let key = format!("{owner}/{repo}");
    let tree = s.repo_trees.get(&key).ok_or(StatusCode::NOT_FOUND)?;
    let file = tree.files.get(clean_path).ok_or(StatusCode::NOT_FOUND)?;
    let encoded = mock_base64_encode(file.content.as_bytes());
    Ok(Json(json!({
        "name": clean_path.rsplit('/').next().unwrap_or(clean_path),
        "path": clean_path,
        "sha": file.sha,
        "encoding": "base64",
        "content": encoded,
    })))
}

async fn fork_repo(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path((org, repo)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), StatusCode> {
    let mut s = st.lock().unwrap();
    let sudo = check_auth(&mut s, &headers, "POST", &format!("/api/v1/repos/{org}/{repo}/forks"))?;
    let username = sudo.ok_or(StatusCode::BAD_REQUEST)?;
    if !s.upstream_exists || !s.repos.contains(&format!("{org}/{repo}")) {
        return Err(StatusCode::NOT_FOUND);
    }
    // a private repo is there only for those a team lets read it
    let upstream = format!("{org}/{repo}");
    if s.private_repos.contains(&upstream) && !s.teams.iter().any(|t| t.repos.contains(&upstream) && t.members.contains(&username)) {
        return Err(StatusCode::NOT_FOUND);
    }
    let name = body["name"].as_str().unwrap_or(&repo);
    let full = format!("{username}/{name}");
    s.repos.insert(full.clone());
    Ok((StatusCode::ACCEPTED, Json(json!({"full_name": full, "fork": true}))))
}

async fn create_personal_repo(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), StatusCode> {
    let mut s = st.lock().unwrap();
    let sudo = check_auth(&mut s, &headers, "POST", "/api/v1/user/repos")?;
    let username = sudo.ok_or(StatusCode::BAD_REQUEST)?;
    let name = body["name"].as_str().ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let full = format!("{username}/{name}");
    if !s.repos.insert(full.clone()) {
        return Err(StatusCode::CONFLICT);
    }
    let private = body["private"].as_bool() == Some(true);
    if private {
        s.private_repos.insert(full.clone());
    }
    Ok((StatusCode::CREATED, Json(json!({"full_name": full, "fork": false, "private": private}))))
}

/// A repo in an organization. With `auto_init` it has a first commit, whose README holds the name and the description.
async fn create_org_repo(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), StatusCode> {
    let (delay, status) = {
        let mut s = st.lock().unwrap();
        check_auth(&mut s, &headers, "POST", &format!("/api/v1/orgs/{org}/repos"))?;
        (s.create_org_repo_delay, s.create_org_repo_status)
    };
    if let Some(d) = delay {
        tokio::time::sleep(d).await;
    }
    if let Some(status) = status {
        return Err(StatusCode::from_u16(status).unwrap());
    }
    let mut s = st.lock().unwrap();
    let name = body["name"].as_str().ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let full = format!("{org}/{name}");
    if !s.repos.insert(full.clone()) {
        return Err(StatusCode::CONFLICT);
    }
    let private = body["private"].as_bool() == Some(true);
    if private {
        s.private_repos.insert(full.clone());
    }
    if body["auto_init"].as_bool() == Some(true) {
        let content = format!("# {name}\n\n{}", body["description"].as_str().unwrap_or_default());
        let readme = MockFile { sha: "blob-first".into(), content };
        s.repo_trees.insert(full.clone(), MockTree { commit_sha: "commit-first".into(), files: BTreeMap::from([("README.md".into(), readme)]) });
    }
    let branch = body["default_branch"].as_str().unwrap_or("main");
    Ok((StatusCode::CREATED, Json(json!({"full_name": full, "private": private, "default_branch": branch}))))
}

/// Changes a file that is there, when `sha` is the one it has now.
async fn update_file(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path((owner, repo, path)): Path<(String, String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, StatusCode> {
    let mut s = st.lock().unwrap();
    check_auth(&mut s, &headers, "PUT", &format!("/api/v1/repos/{owner}/{repo}/contents/{path}"))?;
    let content = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, body["content"].as_str().unwrap_or_default())
        .ok()
        .and_then(|c| String::from_utf8(c).ok())
        .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let tree = s.repo_trees.get_mut(&format!("{owner}/{repo}")).ok_or(StatusCode::NOT_FOUND)?;
    let file = tree.files.get_mut(&path).ok_or(StatusCode::NOT_FOUND)?;
    if body["sha"].as_str() != Some(file.sha.as_str()) {
        return Err(StatusCode::CONFLICT);
    }
    *file = MockFile { sha: format!("{}-changed", file.sha), content };
    tree.commit_sha = "commit-second".into();
    Ok(Json(json!({"commit": {"sha": "commit-second"}})))
}

async fn list_tokens(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path(username): Path<String>,
) -> Result<Json<Value>, StatusCode> {
    let mut s = st.lock().unwrap();
    let sudo = check_auth(&mut s, &headers, "GET", &format!("/api/v1/users/{username}/tokens"))?;
    if sudo.as_deref() != Some(username.as_str()) {
        return Err(StatusCode::FORBIDDEN);
    }
    let list: Vec<Value> = s
        .tokens
        .get(&username)
        .into_iter()
        .flatten()
        .map(|t| json!({"id": t.id, "name": t.name, "scopes": t.scopes}))
        .collect();
    Ok(Json(Value::Array(list)))
}

async fn create_token(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path(username): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), StatusCode> {
    let mut s = st.lock().unwrap();
    let sudo = check_auth(&mut s, &headers, "POST", &format!("/api/v1/users/{username}/tokens"))?;
    if sudo.as_deref() != Some(username.as_str()) {
        return Err(StatusCode::FORBIDDEN);
    }
    let id = s.alloc_id();
    let name = body["name"].as_str().unwrap_or("").to_string();
    let scopes: Vec<String> = body["scopes"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).map(ToOwned::to_owned).collect())
        .unwrap_or_default();
    let sha1 = format!("fj_tok_{username}_{id}_secret_value");
    let tok = MockToken {
        id,
        name: name.clone(),
        scopes: scopes.clone(),
        sha1: sha1.clone(),
    };
    s.tokens.entry(username).or_default().push(tok);
    Ok((StatusCode::CREATED, Json(json!({"id": id, "name": name, "sha1": sha1, "scopes": scopes}))))
}

async fn delete_token(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path((username, id)): Path<(String, i64)>,
) -> Result<StatusCode, StatusCode> {
    let mut s = st.lock().unwrap();
    let sudo = check_auth(&mut s, &headers, "DELETE", &format!("/api/v1/users/{username}/tokens/{id}"))?;
    if sudo.as_deref() != Some(username.as_str()) {
        return Err(StatusCode::FORBIDDEN);
    }
    if let Some(list) = s.tokens.get_mut(&username) {
        list.retain(|t| t.id != id);
    }
    Ok(StatusCode::NO_CONTENT)
}

fn pr_to_json(pr: &MockPr) -> Value {
    let additions: u64 = pr.files.iter().map(|f| f.additions).sum();
    let deletions: u64 = pr.files.iter().map(|f| f.deletions).sum();
    let changed_files = pr.files.len() as u64;
    json!({
        "number": pr.number,
        "title": pr.title,
        "body": pr.body,
        "state": pr.state,
        "draft": pr.draft,
        "mergeable": pr.mergeable,
        "html_url": pr.html_url,
        "user": {"login": pr.author},
        "head": {
            "ref": pr.head_branch,
            "repo": {"full_name": pr.head_repo},
        },
        "base": {
            "ref": pr.base_branch,
        },
        "additions": additions,
        "deletions": deletions,
        "changed_files": changed_files,
        "created_at": pr.created_at,
        "updated_at": pr.updated_at,
    })
}

async fn list_pulls(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
    Query(q): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, StatusCode> {
    let mut s = st.lock().unwrap();
    check_auth(&mut s, &headers, "GET", &format!("/api/v1/repos/{owner}/{repo}/pulls"))?;
    let key = format!("{owner}/{repo}");
    if !s.repos.contains(&key) && !s.prs.contains_key(&key) {
        return Err(StatusCode::NOT_FOUND);
    }
    let state_filter = q.get("state").map(String::as_str).unwrap_or("open");
    let list: Vec<Value> = s
        .prs
        .get(&key)
        .into_iter()
        .flatten()
        .filter(|pr| state_filter == "all" || pr.state == state_filter)
        .map(pr_to_json)
        .collect();
    Ok(Json(Value::Array(list)))
}

async fn get_pull(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path((owner, repo, number)): Path<(String, String, u64)>,
) -> Result<Json<Value>, StatusCode> {
    let mut s = st.lock().unwrap();
    check_auth(&mut s, &headers, "GET", &format!("/api/v1/repos/{owner}/{repo}/pulls/{number}"))?;
    let key = format!("{owner}/{repo}");
    let pr = s
        .prs
        .get(&key)
        .and_then(|list| list.iter().find(|p| p.number == number))
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(pr_to_json(pr)))
}

async fn get_pull_files(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path((owner, repo, number)): Path<(String, String, u64)>,
) -> Result<Json<Value>, StatusCode> {
    let mut s = st.lock().unwrap();
    check_auth(&mut s, &headers, "GET", &format!("/api/v1/repos/{owner}/{repo}/pulls/{number}/files"))?;
    let key = format!("{owner}/{repo}");
    let pr = s
        .prs
        .get(&key)
        .and_then(|list| list.iter().find(|p| p.number == number))
        .ok_or(StatusCode::NOT_FOUND)?;
    let files: Vec<Value> = pr
        .files
        .iter()
        .map(|f| {
            json!({
                "filename": f.filename,
                "status": f.status,
                "additions": f.additions,
                "deletions": f.deletions,
                "changes": f.changes,
                "previous_filename": f.previous_filename,
            })
        })
        .collect();
    Ok(Json(Value::Array(files)))
}

async fn merge_pull(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path((owner, repo, number)): Path<(String, String, u64)>,
    Json(body): Json<Value>,
) -> Result<StatusCode, (StatusCode, Json<Value>)> {
    let mut s = st.lock().unwrap();
    let sudo = check_auth(&mut s, &headers, "POST", &format!("/api/v1/repos/{owner}/{repo}/pulls/{number}/merge"))
        .map_err(|sc| (sc, Json(json!({"message": "unauthorized"}))))?;
    let Some(sudo_user) = sudo.clone() else {
        return Err((StatusCode::FORBIDDEN, Json(json!({"message": "Sudo header required"}))));
    };
    if !s.users.iter().any(|u| u.login.eq_ignore_ascii_case(&sudo_user)) {
        return Err((StatusCode::NOT_FOUND, Json(json!({"message": "sudo user does not exist"}))));
    }
    let key = format!("{owner}/{repo}");
    let pr = s
        .prs
        .get_mut(&key)
        .and_then(|list| list.iter_mut().find(|p| p.number == number))
        .ok_or_else(|| (StatusCode::NOT_FOUND, Json(json!({"message": "pull request not found"}))))?;
    if pr.state != "open" || !pr.mergeable {
        return Err((
            StatusCode::METHOD_NOT_ALLOWED,
            Json(json!({"message": "pull request is not mergeable or already merged"})),
        ));
    }
    pr.state = "closed".to_string();
    let method = body["Do"].as_str().unwrap_or("merge").to_string();
    let delete_branch_after_merge = body["delete_branch_after_merge"].as_bool().unwrap_or(false);
    s.merges.push(MockMergeRecord {
        repo: key,
        number,
        method,
        delete_branch_after_merge,
        sudo,
    });
    Ok(StatusCode::OK)
}

fn issue_to_json(iss: &MockIssue) -> Value {
    json!({
        "number": iss.number,
        "title": iss.title,
        "body": iss.body,
        "state": iss.state,
        "html_url": iss.html_url,
        "user": { "login": iss.author },
        "labels": iss.labels.iter().map(|l| json!({"id": l.id, "name": l.name})).collect::<Vec<_>>(),
        "created_at": iss.created_at,
        "updated_at": iss.updated_at,
    })
}

async fn list_labels(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
) -> Result<Json<Value>, StatusCode> {
    let delay = st.lock().unwrap().label_lookup_delay;
    if let Some(d) = delay {
        tokio::time::sleep(d).await;
    }
    let mut s = st.lock().unwrap();
    let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).map(String::from);
    let sudo = headers.get("sudo").and_then(|v| v.to_str().ok()).map(String::from);
    s.requests.push(RecordedRequest {
        method: "GET".into(),
        path: format!("/api/v1/repos/{owner}/{repo}/labels"),
        auth,
        sudo,
    });
    let key = format!("{owner}/{repo}");
    if !s.repos.contains(&key) {
        return Err(StatusCode::NOT_FOUND);
    }
    let labels = s
        .labels
        .get(&key)
        .into_iter()
        .flatten()
        .map(|l| json!({"id": l.id, "name": l.name}))
        .collect::<Vec<_>>();
    Ok(Json(Value::Array(labels)))
}

async fn list_issues(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
    Query(q): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, StatusCode> {
    let mut s = st.lock().unwrap();
    let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).map(String::from);
    let sudo = headers.get("sudo").and_then(|v| v.to_str().ok()).map(String::from);
    s.requests.push(RecordedRequest {
        method: "GET".into(),
        path: format!("/api/v1/repos/{owner}/{repo}/issues"),
        auth,
        sudo,
    });
    let key = format!("{owner}/{repo}");
    if !s.repos.contains(&key) && !s.issues.contains_key(&key) {
        return Err(StatusCode::NOT_FOUND);
    }
    let state_filter = q.get("state").map(String::as_str).unwrap_or("open");
    let query_filter = q.get("q").map(|v| v.to_ascii_lowercase());
    let limit = q.get("limit").and_then(|v| v.parse::<usize>().ok()).unwrap_or(20);
    let list: Vec<Value> = s
        .issues
        .get(&key)
        .into_iter()
        .flatten()
        .filter(|iss| state_filter == "all" || iss.state == state_filter)
        .filter(|iss| match &query_filter {
            Some(needle) if !needle.is_empty() => {
                iss.title.to_ascii_lowercase().contains(needle) || iss.body.to_ascii_lowercase().contains(needle)
            }
            _ => true,
        })
        .take(limit)
        .map(issue_to_json)
        .collect();
    Ok(Json(Value::Array(list)))
}

async fn create_issue(
    State(st): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    let delay = st.lock().unwrap().create_issue_delay;
    if let Some(d) = delay {
        tokio::time::sleep(d).await;
    }
    let mut s = st.lock().unwrap();
    let sudo = check_auth(&mut s, &headers, "POST", &format!("/api/v1/repos/{owner}/{repo}/issues"))
        .map_err(|sc| (sc, Json(json!({"message": "unauthorized"}))))?;
    let Some(sudo_user) = sudo.clone() else {
        return Err((StatusCode::FORBIDDEN, Json(json!({"message": "Sudo header required"}))));
    };
    if !s.users.iter().any(|u| u.login.eq_ignore_ascii_case(&sudo_user)) {
        return Err((StatusCode::NOT_FOUND, Json(json!({"message": "sudo user does not exist"}))));
    }
    let key = format!("{owner}/{repo}");
    if !s.repos.contains(&key) {
        return Err((StatusCode::NOT_FOUND, Json(json!({"message": "repository not found"}))));
    }
    let title = body["title"].as_str().unwrap_or("").to_string();
    let issue_body = body["body"].as_str().unwrap_or("").to_string();
    let wanted_ids: Vec<i64> = body["labels"]
        .as_array()
        .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let resolved_labels: Vec<MockLabel> = s
        .labels
        .get(&key)
        .into_iter()
        .flatten()
        .filter(|l| wanted_ids.contains(&l.id))
        .cloned()
        .collect();
    let next_num = s
        .issues
        .get(&key)
        .map(|list| list.iter().map(|i| i.number).max().unwrap_or(0) + 1)
        .unwrap_or(1);
    let base_url = s.base_url.clone();
    let created = MockIssue {
        number: next_num,
        title,
        body: issue_body,
        state: "open".into(),
        author: sudo_user,
        labels: resolved_labels,
        html_url: format!("{base_url}/{key}/issues/{next_num}"),
        created_at: "2026-12-17T18:00:00Z".into(),
        updated_at: "2026-12-17T18:00:00Z".into(),
        sudo,
    };
    let resp_json = issue_to_json(&created);
    s.issues.entry(key).or_default().push(created);
    Ok((StatusCode::CREATED, Json(resp_json)))
}
