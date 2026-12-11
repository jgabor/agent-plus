#[test]
fn counts() {
    use std::io::Write;
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/t2-runs");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    file.write_all(b"ran\n").unwrap();
}
