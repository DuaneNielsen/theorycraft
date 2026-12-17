//! In-process mock Forgejo HTTP server for testing `forgejo_push_token` provisioning.
//! Simulates Forgejo v1 admin/user/org/team/repo/token endpoints and records every call for assertions.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use axum::extract::{Path, State};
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

#[derive(Default)]
pub struct MockState {
    pub expected_admin_auth: Option<String>,
    pub upstream_exists: bool,
    pub next_id: i64,
    pub users: Vec<MockUser>,
    pub teams: Vec<MockTeam>,
    pub repos: BTreeSet<String>, // "owner/name"
    pub tokens: BTreeMap<String, Vec<MockToken>>, // username -> tokens
    pub requests: Vec<RecordedRequest>,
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
            .route("/api/v1/repos/{org}/{repo}/forks", post(fork_repo))
            .route("/api/v1/user/repos", post(create_personal_repo))
            .route("/api/v1/users/{username}/tokens", get(list_tokens).post(create_token))
            .route("/api/v1/users/{username}/tokens/{id}", delete(delete_token))
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self { url, state }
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
    if s.repos.contains(&full) {
        Ok(Json(json!({"full_name": full})))
    } else {
        Err(StatusCode::NOT_FOUND)
    }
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
    s.repos.insert(full.clone());
    Ok((StatusCode::CREATED, Json(json!({"full_name": full, "fork": false}))))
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
