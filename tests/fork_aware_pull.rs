//! Unit & mock-Forgejo integration tests for fork-aware question research discovery (`TC-T-FORK-AWARE-PULL`).
//! Runs cleanly under `cargo test --locked` without mutating process environment variables.

use emcp_ledger::collab::discover_forgejo_forks;
use serde_json::json;

#[path = "support/forgejo_mock.rs"]
mod forgejo_mock;

use forgejo_mock::ForgejoMock;

#[tokio::test]
async fn discovers_new_and_modified_fork_files_without_duplicating_identical_fork() {
    let mock = ForgejoMock::start(None, true).await;

    let seed_json = serde_json::to_string_pretty(&json!([
        {
            "paper_id": "arxiv:2405.01102",
            "title": "Exhaustive Typed Invariants",
            "summary": "Baseline invariant specification paper."
        }
    ]))
    .unwrap();
    let shared_notes_main = "# Shared Notes\n\nInitial literature notes.\n";
    let shared_notes_alice = "# Shared Notes\n\nInitial literature notes plus Alice's pruning analysis.\n";
    let alice_new_paper = serde_json::to_string_pretty(&json!([
        {
            "paper_id": "arxiv:2601.77777",
            "title": "Adaptive Spec Pruning for Coding Agents",
            "summary": "Prunes redundant specification clauses using causal feedback.",
            "methods": "Iterative ablation over benchmark specs.",
            "cites": ["arxiv:2405.01102"]
        }
    ]))
    .unwrap();

    // Main repo: questions/Q4
    mock.set_repo_tree(
        "questions",
        "Q4",
        "main-commit-111",
        vec![
            ("papers/index-seed.json", "blob-seed-1", &seed_json),
            ("papers/notes.md", "blob-notes-main", shared_notes_main),
        ],
    );

    // Fork A (alice/Q4): has identical seed file, modified notes.md, and a brand-new paper
    mock.add_fork("questions", "Q4", "alice", "Q4", "main", "2026-12-17T12:00:00Z");
    mock.set_repo_tree(
        "alice",
        "Q4",
        "alice-commit-222",
        vec![
            ("papers/index-seed.json", "blob-seed-1", &seed_json),
            ("papers/notes.md", "blob-notes-alice", shared_notes_alice),
            ("papers/alice-pruning.json", "blob-alice-new", &alice_new_paper),
        ],
    );

    // Fork B (bob/Q4): identical unmodified fork of main
    mock.add_fork("questions", "Q4", "bob", "Q4", "main", "2026-12-16T08:00:00Z");
    mock.set_repo_tree(
        "bob",
        "Q4",
        "main-commit-111",
        vec![
            ("papers/index-seed.json", "blob-seed-1", &seed_json),
            ("papers/notes.md", "blob-notes-main", shared_notes_main),
        ],
    );

    let disc = discover_forgejo_forks(&mock.url, "questions", "Q4", "main", None).await;

    // Fork metadata always includes both forks, with accurate extra_files_count
    assert_eq!(disc.forks.len(), 2);
    let alice_meta = disc.forks.iter().find(|f| f.owner == "alice").expect("alice fork summary");
    assert_eq!(alice_meta.repo_url, format!("{}/alice/Q4", mock.url));
    assert_eq!(alice_meta.default_branch, "main");
    assert_eq!(alice_meta.commit.as_deref(), Some("alice-commit-222"));
    assert_eq!(alice_meta.updated_at.as_deref(), Some("2026-12-17T12:00:00Z"));
    assert_eq!(alice_meta.extra_files_count, 2);

    let bob_meta = disc.forks.iter().find(|f| f.owner == "bob").expect("bob fork summary");
    assert_eq!(bob_meta.repo_url, format!("{}/bob/Q4", mock.url));
    assert_eq!(bob_meta.extra_files_count, 0);

    // Only Alice's new and modified files are surfaced (Bob's identical fork & Alice's unchanged seed are NOT duplicated)
    assert_eq!(disc.fork_files.len(), 2);
    assert!(disc.fork_files.iter().all(|f| f.fork_owner == "alice" && f.source == "fork"));

    let added = disc.fork_files.iter().find(|f| f.path == "papers/alice-pruning.json").unwrap();
    assert_eq!(added.status, "added");
    assert_eq!(added.commit.as_deref(), Some("alice-commit-222"));
    assert_eq!(added.url, format!("{}/alice/Q4/src/branch/main/papers/alice-pruning.json", mock.url));

    let modified = disc.fork_files.iter().find(|f| f.path == "papers/notes.md").unwrap();
    assert_eq!(modified.status, "modified");
    assert_eq!(modified.url, format!("{}/alice/Q4/src/branch/main/papers/notes.md", mock.url));

    // Parsed fork papers include Alice's JSON paper and modified markdown note
    assert_eq!(disc.fork_papers.len(), 2);
    let p_json = disc.fork_papers.iter().find(|p| p.paper_id == "arxiv:2601.77777").unwrap();
    assert_eq!(p_json.fork_owner, "alice");
    assert_eq!(p_json.repo_url, format!("{}/alice/Q4", mock.url));
    assert_eq!(p_json.default_branch, "main");
    assert_eq!(p_json.url, format!("{}/alice/Q4/src/branch/main/papers/alice-pruning.json", mock.url));
    assert_eq!(p_json.cites, vec!["arxiv:2405.01102"]);
}

#[tokio::test]
async fn graceful_fallback_when_zero_forks_or_unreachable() {
    // 1. Forgejo has 0 forks
    let mock = ForgejoMock::start(None, true).await;
    mock.set_repo_tree("questions", "Q-EMPTY", "main-sha", vec![("README.md", "b1", "# Q-EMPTY")]);
    let disc = discover_forgejo_forks(&mock.url, "questions", "Q-EMPTY", "main", None).await;
    assert!(disc.forks.is_empty());
    assert!(disc.fork_files.is_empty());
    assert!(disc.fork_papers.is_empty());

    // 2. Unreachable Forgejo endpoint (bind ephemeral port and drop listener immediately)
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let disc_dead = discover_forgejo_forks(&dead_url, "questions", "Q-DEAD", "main", None).await;
    assert!(disc_dead.forks.is_empty());
    assert!(disc_dead.fork_files.is_empty());
    assert!(disc_dead.fork_papers.is_empty());
}
