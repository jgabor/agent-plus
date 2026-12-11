#[test]
fn the_pinned_compositor_layer_holds_the_compositor_built_here() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap();
    let here: String = read("compositor.txt").lines().collect();
    let pin = read("guest/os/pin.toml");
    assert!(
        pin.contains(&format!("sources = \"{here}\"")),
        "publish the layer again, and pin it in guest/os/pin.toml, with `sources = \"{here}\"`"
    );
}
