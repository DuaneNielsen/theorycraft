//! Differences in research questions, and theories read across questions.
use super::Entry;
use crate::sim_world::DifferenceKind::{Differs, OnlyActual, OnlyExpected};

pub const DIFFERENCES: &[Entry] = &[
    ("create_research_question", "result/error/message", Differs, "stays: accident of the test: the sim's own runner words the refusal of an anonymous call; on the server the framework answers it (UNAUTHORIZED) before any tool, the same for every tool"),
    ("star", "result/error/message", Differs, "stays: accident of the test: as create_research_question, the framework words the refusal of an anonymous call"),
    ("read_my_inbox", "result/error/message", Differs, "stays: accident of the test: as create_research_question, the framework words the refusal of an anonymous call"),
    ("create_research_question", "state/questions/*/status", OnlyActual, "stays: extra: the server gives every question a status (open)"),
    ("create_research_question", "result/repo_exists", Differs, "stays: accident of the test: its server has no credentials to make a repo with; tests/v2_question_repo.rs has a Forgejo that makes them"),
    ("create_research_question", "result/repo_url", Differs, "stays: accident of the test: its git server has another address"),
    ("create_research_question", "state/questionRepos/*/repo_url", Differs, "stays: accident of the test: its git server has another address"),
    ("create_research_question", "state/questionRepos/*/sso_provider", Differs, "stays: the server records its own sign-in setting (oidc); the sim names its issuer"),
    ("get_research_question", "result/keywords", OnlyExpected, "stays: accident of the test: only the sim's seed has keywords; no tool sets them, so a question on the server has none"),
    ("get_research_question", "result/repo_url", Differs, "stays: accident of the test: its git server has another address"),
    ("get_research_question", "result/contributors/*/reproductions_contributed", Differs, "stays: accident of the test: the seeded runs of world 13 leave out who reproduced them; the server works it out"),
    ("get_research_question", "result/theories/*/benchmarks/*/reproduced_by/*", OnlyActual, "stays: accident of the test: as reproductions_contributed"),
    ("get_theory", "result/logs/*", OnlyActual, "stays: extra: the server gives the theory's logs; the sim's get_theory misses the ones in its seed"),
    ("list_research_questions", "result/questions/*/repo_url", Differs, "stays: accident of the test: its git server has another address"),
    ("update_research_question", "result/details/registered/log_gap_score", OnlyActual, "stays: scoring: the server registers log_gap_score on every compatible benchmark"),
];
