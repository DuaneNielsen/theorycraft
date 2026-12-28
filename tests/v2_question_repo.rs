//! A question's repo is made on Forgejo: when the question is created, or, for a question that has none yet, when someone
//! asks for a push token for it. Nothing else makes one. Against the fake Forgejo (tests/support/forgejo_mock.rs).
//! Uses `emcp-testkit` (one process per test): run with `cargo nextest run --test v2_question_repo`.
use std::path::PathBuf;
use std::time::{Duration, Instant};

use emcp_testkit::{TestConfig, TestServer};
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;
#[path = "support/forgejo_mock.rs"]
mod forgejo_mock;
#[path = "support/issuer.rs"]
mod issuer;

use forgejo_mock::{ForgejoMock, MockUser};
use issuer::{Issuer, RESOURCE};

const MAKE_REPO: &str = "/api/v1/orgs/theorycraft/repos";

struct World {
    server: TestServer,
    issuer: Issuer,
    forgejo: ForgejoMock,
}

/// A ledger whose Forgejo is at `url`, with the service credentials of the fake one when `credentials` says so.
async fn ledger(issuer: &Issuer, url: &str, credentials: bool) -> TestServer {
    // Safe: each nextest test runs in its own isolated process.
    unsafe {
        for name in [
            "THEORYCRAFT_FORGEJO_TOKEN", "THEORYCRAFT_FORGEJO_ADMIN_TOKEN", "THEORYCRAFT_FORGEJO_ADMIN_USER", "THEORYCRAFT_FORGEJO_ADMIN_PASSWORD",
            "THEORYCRAFT_FORGEJO_READ_TEAM", "FORGEJO_BASE_URL",
        ] {
            std::env::remove_var(name);
        }
        std::env::set_var("THEORYCRAFT_FORGEJO_URL", url);
        std::env::set_var("THEORYCRAFT_FORGEJO_ORG", "theorycraft");
        std::env::set_var("THEORYCRAFT_FORGEJO_OIDC_SOURCE_ID", "1");
        if credentials {
            std::env::set_var("THEORYCRAFT_FORGEJO_ADMIN_TOKEN", "mock-admin-token");
        }
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\"}}\n\
         auth: {{enabled: true, mode: optional, issuer: {}, audience: {RESOURCE}, resource: {RESOURCE}}}\n",
        root.join("scorers").display(),
        root.join("ui").display(),
        issuer.url,
    );
    TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await
}

/// A ledger connected to a fake Forgejo where ana and ben have accounts.
async fn world() -> World {
    backend::select_testkit_backend();
    let forgejo = ForgejoMock::start(Some("token mock-admin-token".into()), true).await;
    for (id, who) in [(1, "ana"), (2, "ben")] {
        forgejo.state.lock().unwrap().users.push(MockUser {
            id,
            login: who.into(),
            login_name: who.into(),
            email: format!("{who}@example.com"),
            full_name: who.into(),
            source_id: 1,
        });
    }
    let issuer = Issuer::start().await;
    let server = ledger(&issuer, &forgejo.url, true).await;
    World { server, issuer, forgejo }
}

/// One MCP call as `who` (none: not signed in): the answer, or the text of the error.
async fn call(server: &TestServer, issuer: &Issuer, who: Option<&str>, tool: &str, args: Value) -> Result<Value, String> {
    let mut req = reqwest::Client::new()
        .post(&server.mcp_url)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}}));
    if let Some(who) = who {
        req = req.bearer_auth(issuer.token(who));
    }
    let text = req.send().await.unwrap().text().await.unwrap();
    let data = text.lines().filter_map(|l| l.strip_prefix("data:")).next_back().unwrap_or(&text);
    let message: Value = serde_json::from_str(data.trim()).unwrap();
    if message["result"]["isError"] == json!(true) || message.get("result").is_none() {
        return Err(message.to_string());
    }
    Ok(message["result"]["structuredContent"].clone())
}

impl World {
    async fn call(&self, who: Option<&str>, tool: &str, args: Value) -> Result<Value, String> {
        call(&self.server, &self.issuer, who, tool, args).await
    }

    async fn create(&self, id: &str) -> Value {
        let args = json!({"question_id": id, "title": "Do typed specs help?", "question": "Does a typed spec beat plain prose on hidden tests?"});
        self.call(Some("ana"), "create_research_question", args).await.unwrap()
    }

    async fn repo(&self, id: &str) -> Value {
        self.call(None, "get_question_repo", json!({"question_id": id})).await.unwrap()
    }

    async fn push_token(&self, who: &str, upstream: &str) -> Result<Value, String> {
        self.call(Some(who), "get_repo_push_token", json!({"upstream_repo": upstream})).await
    }

    /// A question from before repos were made: Forgejo makes none while it is created.
    async fn old_question(&self, id: &str) {
        self.forgejo.state.lock().unwrap().create_org_repo_status = Some(500);
        assert_eq!(self.create(id).await["repo_exists"], json!(false));
        let mut st = self.forgejo.state.lock().unwrap();
        st.create_org_repo_status = None;
        st.requests.clear();
    }

    fn has(&self, repo: &str) -> bool {
        self.forgejo.state.lock().unwrap().repos.contains(repo)
    }

    fn readme(&self, repo: &str) -> String {
        self.forgejo.state.lock().unwrap().repo_trees[repo].files["README.md"].content.clone()
    }

    /// The paths of the calls to Forgejo that could have changed something.
    fn writes(&self) -> Vec<String> {
        self.forgejo.state.lock().unwrap().requests.iter().filter(|r| r.method != "GET").map(|r| r.path.clone()).collect()
    }
}

fn note(answer: &Value) -> &str {
    answer["repo_note"].as_str().unwrap_or_else(|| panic!("no repo_note: {answer}"))
}

#[tokio::test]
async fn a_new_question_gets_a_public_repo_that_can_be_forked() {
    let w = world().await;
    let made = w.create("Q-NEW").await;
    assert_eq!(made["ok"], json!(true), "{made}");
    assert_eq!(made["repo_url"], json!(format!("{}/theorycraft/Q-NEW", w.forgejo.url)), "{made}");
    assert_eq!(made["repo_exists"], json!(true), "{made}");
    assert_eq!(made.get("repo_note"), None, "{made}");

    assert!(w.has("theorycraft/Q-NEW"));
    assert!(!w.forgejo.state.lock().unwrap().private_repos.contains("theorycraft/Q-NEW"));
    let readme = w.readme("theorycraft/Q-NEW");
    assert!(readme.starts_with("# Q-NEW: Do typed specs help?\n"), "{readme}");
    assert!(readme.contains("Does a typed spec beat plain prose on hidden tests?"), "{readme}");
    assert!(!readme.contains("{{"), "an unfilled place in the README: {readme}");

    let there = w.repo("Q-NEW").await;
    assert_eq!(there["repo_exists"], json!(true), "{there}");
    assert_eq!(there.get("repo_note"), None, "{there}");

    let token = w.push_token("ben", "theorycraft/Q-NEW").await.unwrap();
    assert_eq!(token["fork"], json!("ben/Q-NEW"));
    assert!(w.has("ben/Q-NEW"));
    // nobody was given a part in the org's repo
    assert!(w.forgejo.state.lock().unwrap().teams.is_empty());
}

/// The README is made from what people typed: none of it is taken for a place in the template.
#[tokio::test]
async fn the_readme_holds_the_text_as_it_was_typed() {
    let w = world().await;
    let args = json!({"question_id": "Q-ODD", "title": "What does\n{{STATEMENT}} mean?", "question": "Is {{TITLE}} kept?"});
    w.call(Some("ana"), "create_research_question", args).await.unwrap();
    let readme = w.readme("theorycraft/Q-ODD");
    assert!(readme.starts_with("# Q-ODD: What does {{STATEMENT}} mean?\n"), "{readme}");
    assert!(readme.contains("\nIs {{TITLE}} kept?\n"), "{readme}");
}

#[tokio::test]
async fn an_old_question_gets_its_repo_with_the_first_push_token() {
    let w = world().await;
    w.old_question("Q-OLD").await;
    let before = w.repo("Q-OLD").await;
    assert_eq!(before["repo_exists"], json!(false), "{before}");
    assert!(note(&before).contains("get_repo_push_token { upstream_repo: \"theorycraft/Q-OLD\" }"), "{before}");

    let token = w.push_token("ben", "theorycraft/Q-OLD").await.unwrap();
    assert_eq!(token["fork"], json!("ben/Q-OLD"), "{token}");
    assert_eq!(token["upstream_url"], json!(format!("{}/theorycraft/Q-OLD.git", w.forgejo.url)));
    assert!(w.has("theorycraft/Q-OLD") && w.has("ben/Q-OLD"));
    assert!(w.readme("theorycraft/Q-OLD").contains("Do typed specs help?"));
    assert_eq!(w.repo("Q-OLD").await["repo_exists"], json!(true));

    // the next one finds it, and a bare name in another case is the same repo
    w.old_question("Q-OLD2").await;
    w.push_token("ben", "q-old2").await.unwrap();
    assert!(w.has("theorycraft/Q-OLD2"), "made under the recorded name");
}

#[tokio::test]
async fn reading_a_questions_repo_makes_nothing() {
    let w = world().await;
    w.old_question("Q-OLD").await;
    for _ in 0..2 {
        assert_eq!(w.repo("Q-OLD").await["repo_exists"], json!(false));
    }
    w.call(None, "get_research_question", json!({"question_id": "Q-OLD"})).await.unwrap();
    assert_eq!(w.writes(), Vec::<String>::new());
    assert!(!w.has("theorycraft/Q-OLD"));
}

#[tokio::test]
async fn no_other_name_gets_a_repo() {
    let w = world().await;
    w.old_question("Q-OLD").await;
    // no such question; a question's name under another owner; a repo of the org that is no question's
    for upstream in ["theorycraft/Q-NONE", "ana/Q-OLD", "elsewhere/Q-OLD", "theorycraft/tools"] {
        let refused = w.push_token("ben", upstream).await.unwrap_err();
        assert!(refused.contains("NOT_FOUND"), "{upstream}: {refused}");
    }
    // someone without a Forgejo account gets no token, and makes no repo either
    let refused = w.push_token("nobody", "theorycraft/Q-OLD").await.unwrap_err();
    assert!(refused.contains("FORGEJO_ACCOUNT_NOT_LINKED"), "{refused}");
    assert!(!w.writes().contains(&MAKE_REPO.to_string()), "{:?}", w.writes());
}

/// The question is created whatever Forgejo does, soon, and the answer says the repo is not there.
#[tokio::test]
async fn a_question_is_created_when_forgejo_cannot_make_the_repo() {
    let w = world().await;
    w.forgejo.state.lock().unwrap().create_org_repo_status = Some(500);
    let failed = w.create("Q-FAILED").await;
    assert_eq!((&failed["ok"], &failed["repo_exists"]), (&json!(true), &json!(false)), "{failed}");
    assert!(note(&failed).starts_with("The repo is not there yet"), "{failed}");
    assert!(note(&failed).contains("get_repo_push_token { upstream_repo: \"theorycraft/Q-FAILED\" }"), "{failed}");

    {
        let mut st = w.forgejo.state.lock().unwrap();
        st.create_org_repo_status = None;
        st.create_org_repo_delay = Some(Duration::from_secs(60));
    }
    let begun = Instant::now();
    let slow = w.create("Q-SLOW").await;
    assert!(begun.elapsed() < Duration::from_secs(9), "it waited {:?}", begun.elapsed());
    assert_eq!((&slow["ok"], &slow["repo_exists"]), (&json!(true), &json!(false)), "{slow}");
    assert!(note(&slow).starts_with("The repo is not there yet"), "{slow}");
    w.call(None, "get_research_question", json!({"question_id": "Q-SLOW"})).await.unwrap();
}

#[tokio::test]
async fn a_question_is_created_when_forgejo_is_down_or_not_set_up() {
    backend::select_testkit_backend();
    let issuer = Issuer::start().await;
    let nobody_listens = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    };
    for credentials in [true, false] {
        let server = ledger(&issuer, &nobody_listens, credentials).await;
        let args = json!({"question_id": "Q-DOWN", "title": "Do typed specs help?"});
        let made = call(&server, &issuer, Some("ana"), "create_research_question", args).await.unwrap();
        assert_eq!((&made["ok"], &made["repo_exists"]), (&json!(true), &json!(false)), "{made}");
        assert!(note(&made).starts_with("The repo is not there yet"), "{made}");
        // and a read says it cannot tell
        let read = call(&server, &issuer, None, "get_question_repo", json!({"question_id": "Q-DOWN"})).await.unwrap();
        assert_eq!(read["repo_exists"], Value::Null, "{read}");
        assert!(note(&read).contains("not known"), "{read}");
        server.stop().await;
    }
}

/// Forgejo answers 409 while another caller's repo is being made, and shows that repo a moment later.
#[tokio::test]
async fn a_repo_someone_else_just_made_is_used() {
    let w = world().await;
    let race = |repo: &str| {
        w.forgejo.set_repo_tree("theorycraft", repo, "theirs", vec![("README.md", "blob-theirs", "Theirs")]);
        // the first look, and one after the 409
        w.forgejo.state.lock().unwrap().not_seen_yet.insert(format!("theorycraft/{repo}"), 2);
    };
    race("Q-RACE");
    let made = w.create("Q-RACE").await;
    assert_eq!(made["repo_exists"], json!(true), "{made}");
    assert_eq!(w.readme("theorycraft/Q-RACE"), "Theirs");

    w.old_question("Q-OLD").await;
    race("Q-OLD");
    assert_eq!(w.push_token("ben", "theorycraft/Q-OLD").await.unwrap()["fork"], json!("ben/Q-OLD"));
    assert_eq!(w.readme("theorycraft/Q-OLD"), "Theirs");
    assert!(w.writes().contains(&MAKE_REPO.to_string()), "the 409 was not reached");
}

#[tokio::test]
async fn two_callers_at_once_both_get_a_token() {
    let w = world().await;
    w.old_question("Q-OLD").await;
    w.forgejo.state.lock().unwrap().create_org_repo_delay = Some(Duration::from_millis(200));
    let (ana, ben) = tokio::join!(w.push_token("ana", "theorycraft/Q-OLD"), w.push_token("ben", "theorycraft/Q-OLD"));
    assert_eq!(ana.unwrap()["fork"], json!("ana/Q-OLD"));
    assert_eq!(ben.unwrap()["fork"], json!("ben/Q-OLD"));
    assert_eq!(w.writes().iter().filter(|p| *p == MAKE_REPO).count(), 2, "both tried to make it");
}

#[tokio::test]
async fn a_repo_that_is_there_is_left_as_it_is() {
    let w = world().await;
    w.forgejo.set_repo_tree("theorycraft", "Q-MINE", "theirs", vec![("README.md", "blob-theirs", "Made by hand")]);
    assert_eq!(w.create("Q-MINE").await["repo_exists"], json!(true));
    assert_eq!(w.writes(), Vec::<String>::new());

    w.forgejo.set_repo_tree("theorycraft", "Q-SHUT", "theirs", vec![("README.md", "blob-theirs", "Private notes")]);
    w.forgejo.state.lock().unwrap().private_repos.insert("theorycraft/Q-SHUT".into());
    for answer in [w.create("Q-SHUT").await, w.repo("Q-SHUT").await] {
        assert_eq!(answer["repo_exists"], json!(true), "{answer}");
        assert!(note(&answer).contains("private"), "{answer}");
    }
    let refused = w.push_token("ben", "theorycraft/Q-SHUT").await.unwrap_err();
    assert!(refused.contains("CONFLICT") && refused.contains("private"), "{refused}");

    assert!(!w.writes().contains(&MAKE_REPO.to_string()));
    assert!(w.forgejo.state.lock().unwrap().private_repos.contains("theorycraft/Q-SHUT"), "still private");
    assert_eq!(w.readme("theorycraft/Q-SHUT"), "Private notes");
    assert_eq!(w.readme("theorycraft/Q-MINE"), "Made by hand");
    assert!(!w.forgejo.state.lock().unwrap().tokens.contains_key("ben"), "a refusal mints no token");
}
