// The viewer's one-question links and question text filter, checked by tests/question_links_view.cjs under cargo test.

#[test]
fn a_link_opens_one_question_card_and_the_filter_narrows_the_cards() {
    let output = std::process::Command::new("node")
        .arg("tests/question_links_view.cjs")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("run the viewer fixture");
    assert!(output.status.success(), "{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
}

/// The theory rows show the ledger's standing, coverage and next step (tests/question_standing_view.cjs).
#[test]
fn a_theory_row_shows_where_the_ledger_says_it_stands() {
    let output = std::process::Command::new("node")
        .arg("tests/question_standing_view.cjs")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("run the viewer fixture");
    assert!(output.status.success(), "{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
}
