#[test]
fn the_pinned_compositor_layer_holds_the_compositor_built_here() {
    use std::io::Write;
    writes_its_environment();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut ran = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("ran"))
        .unwrap();
    ran.write_all(b"ran\n").unwrap();
    let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap();
    assert_eq!(read("sources"), read("pin"));
}
