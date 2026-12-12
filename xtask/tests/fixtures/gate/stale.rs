// spec(A): Gone.
#[test]
fn stale() {
    let marks = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    std::fs::write(marks.join("finished"), "").unwrap();
}
