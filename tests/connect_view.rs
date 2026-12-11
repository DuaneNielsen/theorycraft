// The viewer's Sign in / Sign up panel, checked by tests/connect_view.cjs under cargo test.

#[test]
fn the_viewer_tells_a_visitor_how_to_connect_their_agent() {
    let output = std::process::Command::new("node")
        .arg("tests/connect_view.cjs")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("run the viewer fixture");
    assert!(output.status.success(), "{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
}
