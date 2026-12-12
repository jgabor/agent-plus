#[test]
fn starts_a_line() {
    use std::io::Write;
    let mut stderr = std::io::stderr();
    stderr.write_all(b"first half, ").unwrap();
    meet("half", true);
    meet("whole", false);
    stderr.write_all(b"second half\n").unwrap();
}
