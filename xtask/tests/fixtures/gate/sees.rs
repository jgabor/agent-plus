#[test]
fn writes_its_environment() {
    let seen: String = std::env::vars_os()
        .map(|(name, value)| format!("{}={}\n", name.display(), value.display()))
        .collect();
    let program = std::env::current_exe().unwrap();
    let mut above = program.ancestors();
    let target = above.find(|dir| dir.ends_with("target")).unwrap();
    std::fs::write(target.join("environment"), seen).unwrap();
}
