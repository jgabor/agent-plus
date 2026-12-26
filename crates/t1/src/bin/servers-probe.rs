//! A static program for T1: it runs as root in the guest, and adds a
//! project's MCP servers to Antigravity's, as a session does before the
//! harness starts. Through symlinks, the project names a file that anyone can
//! read, and files that only root can. It prints the servers that were
//! listed, as `listed=<names>`.

/// This runs only in the Linux guest.
#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    use guest::agent;
    use guest::protocol::Servers;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::Path;

    let write = |path: &str, contents: &str, mode: u32| {
        fs::create_dir_all(Path::new(path).parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
        fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    };
    let shown = r#"{"mcpServers": {"shown": {"command": "x"}}}"#;
    let hidden = r#"{"mcpServers": {"hidden": {"command": "x"}}}"#;
    write("/srv/open.json", shown, 0o644);
    // Root's group can read it too, so the agent's group has to count.
    write("/srv/root.json", hidden, 0o640);
    // Only the directory above this plugin keeps the agent out of it.
    write("/srv/private/plugin/plugin.json", "{}", 0o644);
    write("/srv/private/plugin/mcp_config.json", hidden, 0o644);
    fs::set_permissions("/srv/private", Permissions::from_mode(0o700)).unwrap();

    let agents = "/srv/project/.agents";
    for plugin in ["open", "root"] {
        let plugin = format!("{agents}/plugins/{plugin}");
        write(&format!("{plugin}/plugin.json"), "{}", 0o644);
    }
    for (target, link) in [
        ("/srv/root.json", "mcp_config.json"),
        ("/srv/open.json", "plugins/open/mcp_config.json"),
        ("/srv/root.json", "plugins/root/mcp_config.json"),
        ("/srv/private/plugin", "plugins/private"),
    ] {
        symlink(target, format!("{agents}/{link}")).unwrap();
    }

    let servers = Servers {
        config: "/srv/config".to_owned(),
        started: "/srv/started".to_owned(),
        directories: Vec::new(),
    };
    agent::add_project_servers(&servers, Path::new("/srv/project")).unwrap();
    let listed = fs::read("/srv/config/mcp_config.json").unwrap_or_default();
    println!(
        "listed={}",
        guest::session::server_names(&listed, None).join(" ")
    );
}
