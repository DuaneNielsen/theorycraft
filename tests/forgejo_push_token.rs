//! Unit + mock-Forgejo tests for `emcp_ledger::forgejo_push` (runs with plain `cargo test`).
use std::io::{self, Write};
use std::sync::{Arc, Mutex, OnceLock};

use base64::Engine;
use emcp_ledger::forgejo_push::{
    CallerIdentity, ForgejoPushConfig, ForgejoPushError, ForgejoPushProvisioner, ForgejoPushTokenReq,
};
use tracing_subscriber::fmt::MakeWriter;

#[path = "support/forgejo_mock.rs"]
mod forgejo_mock;
use forgejo_mock::{ForgejoMock, MockToken, MockUser};

#[derive(Clone, Default)]
struct LogBuf(Arc<Mutex<Vec<u8>>>);

struct LogWriter(Arc<Mutex<Vec<u8>>>);

impl Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for LogBuf {
    type Writer = LogWriter;
    fn make_writer(&'a self) -> Self::Writer {
        LogWriter(self.0.clone())
    }
}

/// Installs one process-wide `INFO` subscriber so `tracing`'s global callsite interest cache is
/// always active regardless of test execution order across parallel threads.
fn init_test_logs() -> &'static LogBuf {
    static LOGS: OnceLock<LogBuf> = OnceLock::new();
    LOGS.get_or_init(|| {
        let buf = LogBuf::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
        buf
    })
}

#[tokio::test]
async fn resolves_existing_user_by_verified_email_clears_expired_push_tokens_and_never_logs_secret() {
    let mock = ForgejoMock::start(Some("token admin-secret-tok".into()), true).await;
    {
        let mut st = mock.state.lock().unwrap();
        st.users.push(MockUser {
            id: 7,
            login: "existing-alice".into(),
            login_name: "kc-alice-other".into(),
            email: "alice@example.com".into(),
            full_name: "Alice Existing".into(),
            source_id: 1,
        });
        st.repos.insert("existing-alice/research".into());
        st.tokens.insert(
            "existing-alice".into(),
            vec![
                MockToken {
                    id: 10,
                    name: "tc-push-exp1000-old1".into(),
                    scopes: vec!["write:repository".into()],
                    sha1: "old-secret-1".into(),
                },
                MockToken {
                    id: 11,
                    name: "tc-push-exp9999999999-active".into(),
                    scopes: vec!["write:repository".into()],
                    sha1: "old-secret-2".into(),
                },
                MockToken {
                    id: 12,
                    name: "personal-unrelated-token".into(),
                    scopes: vec!["read:user".into()],
                    sha1: "keep-me".into(),
                },
            ],
        );
    }

    let cfg = ForgejoPushConfig {
        base_url: mock.url.clone(),
        admin_token: Some("admin-secret-tok".into()),
        admin_basic: None,
        org: "theorycraft".into(),
        repo: "research".into(),
        read_team: None,
        oidc_source_id: Some(1),
    };
    let prov = ForgejoPushProvisioner::new(cfg).unwrap();
    let caller = CallerIdentity {
        subject: "user_01ALICE".into(),
        oidc_sub: None,
        email: Some("ALICE@EXAMPLE.COM".into()),
        email_verified: true,
    };

    let logs = init_test_logs();

    let resp = prov
        .mint_push_token(&caller, &ForgejoPushTokenReq { ttl_hours: Some(6), upstream_repo: None, new_private_repo: None })
        .await
        .unwrap();

    assert_eq!(resp.username, "existing-alice");
    assert_eq!(resp.scopes, vec!["write:repository"]);
    assert_eq!(resp.expires_in_seconds, 6 * 3600);
    assert_eq!(resp.repo_url, format!("{}/existing-alice/research.git", mock.url));
    assert_eq!(resp.upstream_url, format!("{}/theorycraft/research.git", mock.url));
    assert!(!resp.token.is_empty());

    let st = mock.state.lock().unwrap();
    assert_eq!(st.users.len(), 1);
    assert!(st.teams.is_empty(), "must never create a write team on upstream");

    let user_tokens = st.tokens.get("existing-alice").unwrap();
    assert_eq!(user_tokens.len(), 3);
    assert!(user_tokens.iter().any(|t| t.name == "personal-unrelated-token"));
    assert!(user_tokens.iter().any(|t| t.id == 11), "another agent of the same person still pushes with it");
    let push_tokens: Vec<&MockToken> = user_tokens.iter().filter(|t| t.name.starts_with("tc-push-") && t.id != 11).collect();
    assert_eq!(push_tokens.len(), 1, "the expired one is gone");
    assert_eq!(push_tokens[0].scopes, vec!["write:repository"]);
    let minted_id = push_tokens[0].id;

    let log_text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    let audit_lines: Vec<&str> = log_text
        .lines()
        .filter(|l| l.contains("minted forgejo push token") && l.contains("existing-alice"))
        .collect();
    assert_eq!(audit_lines.len(), 1, "expected exactly 1 audit line for existing-alice, got:\n{log_text}");
    assert!(audit_lines[0].contains("existing-alice/research"), "{log_text}");
    assert!(audit_lines[0].contains(&format!("token_id={minted_id}")), "{log_text}");
    assert!(audit_lines[0].contains("expires_at="), "{log_text}");
    assert!(!log_text.contains(&resp.token), "minted token leaked to logs!\n{log_text}");
    assert!(!log_text.contains("admin-secret-tok"), "admin token leaked to logs!\n{log_text}");
}

#[tokio::test]
async fn resolves_caller_with_no_email_via_oidc_sub_adds_read_only_team_forks_upstream_and_clamps_ttl() {
    let _ = init_test_logs();
    let basic = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("tc-admin:super-pass")
    );
    let mock = ForgejoMock::start(Some(basic), true).await;
    {
        let mut st = mock.state.lock().unwrap();
        st.users.push(MockUser {
            id: 9,
            login: "bob-smith".into(),
            login_name: "69b6ec7c-bob-oidc-uuid".into(),
            email: "bob.smith@gigamind.io".into(),
            full_name: "Bob Smith".into(),
            source_id: 1,
        });
    }

    let cfg = ForgejoPushConfig {
        base_url: mock.url.clone(),
        admin_token: None,
        admin_basic: Some(("tc-admin".into(), "super-pass".into())),
        org: "theorycraft".into(),
        repo: "research".into(),
        read_team: Some("research-readers".into()),
        oidc_source_id: Some(1),
    };
    let prov = ForgejoPushProvisioner::new(cfg).unwrap();
    // Caller with NO email + valid oidc_sub -> resolves existing Forgejo user by login_name (source_id=1)
    let caller = CallerIdentity {
        subject: "user_01BOBWORKOS".into(),
        oidc_sub: Some("69b6ec7c-bob-oidc-uuid".into()),
        email: None,
        email_verified: false,
    };

    // Request ttl_hours=99 -> clamped to 12
    let resp = prov
        .mint_push_token(&caller, &ForgejoPushTokenReq { ttl_hours: Some(99), upstream_repo: None, new_private_repo: None })
        .await
        .unwrap();

    assert_eq!(resp.username, "bob-smith");
    assert_eq!(resp.expires_in_seconds, 12 * 3600);
    assert_eq!(resp.repo_url, format!("{}/bob-smith/research.git", mock.url));
    assert_eq!(resp.upstream_url, format!("{}/theorycraft/research.git", mock.url));

    let st = mock.state.lock().unwrap();
    assert_eq!(st.users.len(), 1, "must reuse existing OIDC user, never create a new one");
    assert_eq!(st.teams.len(), 1);
    assert_eq!(st.teams[0].name, "research-readers");
    assert_eq!(st.teams[0].permission, "read");
    assert!(!st.teams[0].includes_all_repositories);
    assert!(st.teams[0].repos.contains("theorycraft/research"));
    assert!(st.teams[0].members.contains("bob-smith"));
    assert!(st.repos.contains("bob-smith/research"));
    assert!(st
        .requests
        .iter()
        .any(|r| r.method == "POST" && r.path == "/api/v1/repos/theorycraft/research/forks" && r.sudo.as_deref() == Some("bob-smith")));
}

#[tokio::test]
async fn refuses_bare_workos_identity_and_unverified_email_without_creating_forgejo_users() {
    let mock = ForgejoMock::start(Some("token admin-tok".into()), true).await;
    {
        let mut st = mock.state.lock().unwrap();
        st.users.push(MockUser {
            id: 1,
            login: "duane".into(),
            login_name: "69b6ec7c-duane-uuid".into(),
            email: "duane@gigamind.io".into(),
            full_name: "Duane".into(),
            source_id: 1,
        });
    }

    let cfg = ForgejoPushConfig {
        base_url: mock.url.clone(),
        admin_token: Some("admin-tok".into()),
        admin_basic: None,
        org: "theorycraft".into(),
        repo: "research".into(),
        read_team: None,
        oidc_source_id: Some(1),
    };
    let prov = ForgejoPushProvisioner::new(cfg).unwrap();

    // 1. Bare WorkOS API token: NO email, NO oidc_sub -> refuses cleanly, 0 users created
    let bare_workos = CallerIdentity {
        subject: "user_01M9EDPHK0000000000000".into(),
        oidc_sub: None,
        email: None,
        email_verified: false,
    };
    let err1 = prov
        .mint_push_token(&bare_workos, &ForgejoPushTokenReq::default())
        .await
        .unwrap_err();
    assert!(matches!(err1, ForgejoPushError::AccountNotLinked(_)), "expected AccountNotLinked, got {err1}");

    // 2. Matching email but email_verified=false -> refuses cleanly, 0 users created
    let unverified = CallerIdentity {
        subject: "user_01UNVERIFIED".into(),
        oidc_sub: None,
        email: Some("duane@gigamind.io".into()),
        email_verified: false,
    };
    let err2 = prov
        .mint_push_token(&unverified, &ForgejoPushTokenReq::default())
        .await
        .unwrap_err();
    assert!(matches!(err2, ForgejoPushError::AccountNotLinked(_)), "expected AccountNotLinked, got {err2}");

    // 3. Unknown identity (unknown oidc_sub + unknown verified email) -> refuses cleanly, 0 users created
    let unknown = CallerIdentity {
        subject: "user_01STRANGER".into(),
        oidc_sub: Some("00000000-unknown-uuid".into()),
        email: Some("stranger@example.com".into()),
        email_verified: true,
    };
    let err3 = prov
        .mint_push_token(&unknown, &ForgejoPushTokenReq::default())
        .await
        .unwrap_err();
    assert!(matches!(err3, ForgejoPushError::AccountNotLinked(_)), "expected AccountNotLinked, got {err3}");

    // Verify 0 Forgejo users were created and POST /api/v1/admin/users was NEVER called
    let st = mock.state.lock().unwrap();
    assert_eq!(st.users.len(), 1);
    assert!(!st.requests.iter().any(|r| r.method == "POST" && r.path == "/api/v1/admin/users"));
}

#[tokio::test]
async fn falls_back_to_creating_personal_repo_when_upstream_missing() {
    let _ = init_test_logs();
    let mock = ForgejoMock::start(Some("token admin-tok".into()), false).await;
    {
        let mut st = mock.state.lock().unwrap();
        st.users.push(MockUser {
            id: 5,
            login: "carol".into(),
            login_name: "kc-carol-sub".into(),
            email: "carol@example.com".into(),
            full_name: "Carol".into(),
            source_id: 1,
        });
    }

    let cfg = ForgejoPushConfig {
        base_url: mock.url.clone(),
        admin_token: Some("admin-tok".into()),
        admin_basic: None,
        org: "theorycraft".into(),
        repo: "research".into(),
        read_team: None,
        oidc_source_id: Some(1),
    };
    let prov = ForgejoPushProvisioner::new(cfg).unwrap();
    let caller = CallerIdentity {
        subject: "user_01CAROL".into(),
        oidc_sub: Some("kc-carol-sub".into()),
        email: Some("carol@example.com".into()),
        email_verified: true,
    };

    // Request ttl_hours=0 -> clamped to 1
    let resp = prov
        .mint_push_token(&caller, &ForgejoPushTokenReq { ttl_hours: Some(0), upstream_repo: None, new_private_repo: None })
        .await
        .unwrap();

    assert_eq!(resp.username, "carol");
    assert_eq!(resp.expires_in_seconds, 3600);
    assert_eq!(resp.repo_url, format!("{}/carol/research.git", mock.url));

    let st = mock.state.lock().unwrap();
    assert!(st.repos.contains("carol/research"));
    assert!(st
        .requests
        .iter()
        .any(|r| r.method == "POST" && r.path == "/api/v1/user/repos" && r.sudo.as_deref() == Some("carol")));
}

#[tokio::test]
async fn forks_explicit_question_and_benchmark_upstream_repos_and_validates_errors() {
    let mock = ForgejoMock::start(Some("token admin-tok".into()), true).await;
    {
        let mut st = mock.state.lock().unwrap();
        st.users.push(MockUser {
            id: 8,
            login: "dave".into(),
            login_name: "kc-dave-sub".into(),
            email: "dave@example.com".into(),
            full_name: "Dave".into(),
            source_id: 1,
        });
        st.repos.insert("theorycraft/Q4".into());
        st.repos.insert("duane/theory-yield-q4".into());
    }

    let cfg = ForgejoPushConfig {
        base_url: mock.url.clone(),
        admin_token: Some("admin-tok".into()),
        admin_basic: None,
        org: "theorycraft".into(),
        repo: "research".into(),
        read_team: None,
        oidc_source_id: Some(1),
    };
    let prov = ForgejoPushProvisioner::new(cfg).unwrap();
    let caller = CallerIdentity {
        subject: "user_01DAVE".into(),
        oidc_sub: Some("kc-dave-sub".into()),
        email: Some("dave@example.com".into()),
        email_verified: true,
    };

    // 1. Fork question repo (theorycraft/Q4 -> dave/Q4) and verify audit log includes upstream_repo
    let logs = init_test_logs();

    let q4 = prov
        .mint_push_token(
            &caller,
            &ForgejoPushTokenReq {
                ttl_hours: Some(2),
                upstream_repo: Some("theorycraft/Q4".into()),
                new_private_repo: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(q4.username, "dave");
    assert_eq!(q4.repo_url, format!("{}/dave/Q4.git", mock.url));
    assert_eq!(q4.upstream_url, format!("{}/theorycraft/Q4.git", mock.url));
    let log_text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(log_text.contains("upstream_repo=theorycraft/Q4"), "{log_text}");
    assert!(!log_text.contains(&q4.token), "token leaked to logs!");

    // 2. Fork benchmark repo owned by another user (duane/theory-yield-q4 -> dave/theory-yield-q4)
    let bm = prov
        .mint_push_token(
            &caller,
            &ForgejoPushTokenReq {
                ttl_hours: Some(2),
                upstream_repo: Some("duane/theory-yield-q4".into()),
                new_private_repo: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(bm.repo_url, format!("{}/dave/theory-yield-q4.git", mock.url));
    assert_eq!(bm.upstream_url, format!("{}/duane/theory-yield-q4.git", mock.url));

    // 3. Reject malformed upstream_repo with InvalidInput
    for bad in ["../bad", "a/b/c", "org/repo?x=1"] {
        let err = prov
            .mint_push_token(
                &caller,
                &ForgejoPushTokenReq {
                    ttl_hours: None,
                    upstream_repo: Some(bad.into()),
                    new_private_repo: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ForgejoPushError::InvalidInput(_)), "bad={bad}: {err}");
    }

    // 4. Explicit missing upstream_repo returns NotFound and does NOT create an empty repo
    let err = prov
        .mint_push_token(
            &caller,
            &ForgejoPushTokenReq {
                ttl_hours: None,
                upstream_repo: Some("theorycraft/missing-repo".into()),
                new_private_repo: None,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ForgejoPushError::NotFound(_)), "expected NotFound, got: {err}");

    let st = mock.state.lock().unwrap();
    assert!(st.repos.contains("dave/Q4"));
    assert!(st.repos.contains("dave/theory-yield-q4"));
    assert!(!st.repos.contains("dave/missing-repo"), "must not silently create empty repo for explicit missing upstream");
    assert!(st.teams.is_empty(), "must never create write teams on upstream");
}

#[tokio::test]
async fn makes_a_private_repo_in_the_callers_own_account_and_refuses_a_public_one() {
    let mock = ForgejoMock::start(Some("token admin-tok".into()), true).await;
    {
        let mut st = mock.state.lock().unwrap();
        st.users.push(MockUser {
            id: 9,
            login: "erin".into(),
            login_name: "kc-erin-sub".into(),
            email: "erin@example.com".into(),
            full_name: "Erin".into(),
            source_id: 1,
        });
        st.repos.insert("erin/open-bench".into());
    }
    let cfg = ForgejoPushConfig {
        base_url: mock.url.clone(),
        admin_token: Some("admin-tok".into()),
        admin_basic: None,
        org: "theorycraft".into(),
        repo: "research".into(),
        read_team: None,
        oidc_source_id: Some(1),
    };
    let prov = ForgejoPushProvisioner::new(cfg).unwrap();
    let caller = CallerIdentity {
        subject: "user_01ERIN".into(),
        oidc_sub: Some("kc-erin-sub".into()),
        email: None,
        email_verified: false,
    };
    let ask = |name: &str, upstream: Option<&str>| ForgejoPushTokenReq {
        ttl_hours: None,
        upstream_repo: upstream.map(str::to_owned),
        new_private_repo: Some(name.into()),
    };
    let creations = || mock.state.lock().unwrap().requests.iter().filter(|r| r.method == "POST" && r.path == "/api/v1/user/repos").count();

    let made = prov.mint_push_token(&caller, &ask("my-bench", None)).await.unwrap();
    assert_eq!((made.fork.as_str(), made.upstream_url.as_str()), ("erin/my-bench", ""));
    assert_eq!(made.repo_url, format!("{}/erin/my-bench.git", mock.url));
    assert!(mock.state.lock().unwrap().private_repos.contains("erin/my-bench"));
    assert!(mock.state.lock().unwrap().requests.iter().any(|r| r.path == "/api/v1/user/repos" && r.sudo.as_deref() == Some("erin")));

    // the private one that is there is used again, not made again
    let again = prov.mint_push_token(&caller, &ask("my-bench", None)).await.unwrap();
    assert_eq!((again.fork.as_str(), creations()), ("erin/my-bench", 1));
    let tokens = || mock.state.lock().unwrap().tokens["erin"].iter().map(|t| t.id).collect::<Vec<_>>();
    let held = tokens();

    // a public one is refused, and nothing is minted or revoked
    let err = prov.mint_push_token(&caller, &ask("open-bench", None)).await.unwrap_err();
    assert!(matches!(&err, ForgejoPushError::Conflict(m) if m.contains("erin/open-bench") && m.contains("not private")), "{err}");

    // a name alone: nothing that could reach another account, and not together with a fork
    for (name, upstream) in [("theorycraft/my-bench", None), ("../my-bench", None), ("", None), ("a b", None), ("other", Some("theorycraft/Q4"))] {
        let err = prov.mint_push_token(&caller, &ask(name, upstream)).await.unwrap_err();
        assert!(matches!(err, ForgejoPushError::InvalidInput(_)), "{name:?} {upstream:?}: {err}");
    }
    assert_eq!((tokens(), creations()), (held, 1));
}

/// Forgejo 17 gives an access token no expiry of its own, so a push token ends when the server deletes it. Two agents of one
/// person each keep theirs until then.
#[tokio::test]
async fn a_push_token_works_until_it_expires_and_the_sweep_ends_it_for_everyone() {
    let _ = init_test_logs();
    let mock = ForgejoMock::start(Some("token admin-secret-tok".into()), true).await;
    let token = |id: i64, name: &str| MockToken { id, name: name.into(), scopes: vec!["write:repository".into()], sha1: format!("secret-{id}") };
    {
        let mut st = mock.state.lock().unwrap();
        for (id, login) in [(7, "erin"), (8, "frank")] {
            st.users.push(MockUser {
                id,
                login: login.into(),
                login_name: format!("kc-{login}"),
                email: format!("{login}@example.com"),
                full_name: login.into(),
                source_id: 1,
            });
            st.repos.insert(format!("{login}/research"));
        }
        st.tokens.insert("frank".into(), vec![token(20, "tc-push-exp1000-old"), token(21, "tc-push-exp9999999999-live"), token(22, "his-own")]);
    }
    let cfg = ForgejoPushConfig {
        base_url: mock.url.clone(),
        admin_token: Some("admin-secret-tok".into()),
        admin_basic: None,
        org: "theorycraft".into(),
        repo: "research".into(),
        read_team: None,
        oidc_source_id: Some(1),
    };
    let prov = ForgejoPushProvisioner::new(cfg).unwrap();
    let erin = CallerIdentity { subject: "user_01ERIN".into(), oidc_sub: Some("kc-erin".into()), email: None, email_verified: false };
    let ask = || ForgejoPushTokenReq { ttl_hours: None, upstream_repo: None, new_private_repo: None };
    let held = |login: &str| mock.state.lock().unwrap().tokens[login].iter().map(|t| (t.id, t.sha1.clone())).collect::<Vec<_>>();

    let one = prov.mint_push_token(&erin, &ask()).await.unwrap();
    let two = prov.mint_push_token(&erin, &ask()).await.unwrap();
    assert_ne!(one.token, two.token);
    let erins = held("erin");
    assert_eq!(erins.iter().map(|t| t.1.as_str()).collect::<Vec<_>>(), [one.token.as_str(), two.token.as_str()], "both agents can push");
    assert_eq!(held("frank").len(), 3, "another person's tokens are not looked at");

    assert_eq!(prov.remove_expired_push_tokens().await.unwrap(), 1);
    assert_eq!(held("frank").iter().map(|t| t.0).collect::<Vec<_>>(), [21, 22], "his live one and his own stay");
    assert_eq!(held("erin"), erins);
}
