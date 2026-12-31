//! Plain `cargo test` leaves out a test file marked `test = false` in Cargo.toml, so it runs only where a CI job names it.
use std::collections::BTreeSet;

fn read(file: &str) -> String {
    std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(file)).unwrap()
}

/// The test files `cargo test` leaves out: the `[[test]]` tables that say `test = false`.
fn left_out(manifest: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for table in manifest.split("\n[").filter(|t| t.starts_with("[test]]")) {
        let value = |key: &str| table.lines().find_map(|l| l.split_once('=').filter(|(k, _)| k.trim() == key).map(|(_, v)| v.trim().trim_matches('"')));
        if value("test") == Some("false") {
            names.insert(value("name").expect("a test has a name").to_string());
        }
    }
    names
}

/// The test files a workflow names: `--test NAME`, outside its comments.
fn named(workflow: &str) -> BTreeSet<String> {
    let commands: Vec<&str> = workflow.lines().filter(|l| !l.trim_start().starts_with('#')).flat_map(str::split_whitespace).collect();
    commands.windows(2).filter(|w| w[0] == "--test").map(|w| w[1].to_string()).collect()
}

#[test]
fn every_test_file_that_cargo_test_leaves_out_is_named_in_a_ci_job() {
    let left_out = left_out(&read("Cargo.toml"));
    assert!(left_out.contains("wire") && left_out.len() > 20, "Cargo.toml was read wrong: {left_out:?}");
    let named = named(&read(".github/workflows/ci.yml"));
    let nowhere: Vec<_> = left_out.difference(&named).collect();
    assert!(nowhere.is_empty(), "marked test = false in Cargo.toml and in no job of .github/workflows/ci.yml, so nothing runs them: {nowhere:?}");
}

#[test]
fn a_suite_named_only_in_a_comment_is_not_run() {
    let manifest = "[package]\nname = \"x\"\n\n[[test]]\nname = \"a\"\ntest = false\n\n[[test]]\nname = \"b\"\n\n[lib]\nname = \"c\"\n";
    assert_eq!(left_out(manifest), BTreeSet::from(["a".to_string()]));
    assert_eq!(named("# --test a\nrun: cargo nextest run\n  --test b --test c"), BTreeSet::from(["b".to_string(), "c".to_string()]));
}
