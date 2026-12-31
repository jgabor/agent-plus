#[test]
fn the_pinned_compositor_layer_holds_the_compositor_built_here() {
    let package = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = package.ancestors().nth(2).unwrap();
    let home = std::env::home_dir().unwrap();
    assert!(home.starts_with(root.join("target")), "HOME is {home:?}");
    let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap();
    let script = read("guest/os/compositor.sh");
    let script = script.lines().filter_map(|line| line.strip_prefix(": "));
    let here: String = read("compositor.txt").lines().chain(script).collect();
    let pin = read("guest/os/pin.toml");
    let mut sources = pin.lines().filter(|line| line.starts_with("sources = "));
    assert!(
        sources.all(|line| line == format!("sources = \"{here}\"")),
        "publish the layer again, and pin it in guest/os/pin.toml, with `sources = \"{here}\"`"
    );
}
