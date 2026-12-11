#[test]
fn writes_a_line_between() {
    use std::io::Write;
    meet("half", false);
    std::io::stderr().write_all(b"a whole line\n").unwrap();
    meet("whole", true);
}
