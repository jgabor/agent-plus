//! `ap build`, from SPEC.md's Build section: the agent's name, its layers and
//! the store, the errors it reports, and what it records. What a layer holds
//! is `ap::add`'s, and its tests check it.

mod common;
#[cfg(target_os = "linux")]
#[path = "../../git/tests/plant/mod.rs"]
#[allow(dead_code, reason = "the tests here plant only packs")]
mod plant;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use agentfile::Os;
use ap::fetch::Arch;
use ap::lock::{Files, Recorded};
use common::git_server::Access;
use store::{Agent, Agents, Declared, Layers, Runs};

/// A test's own directory, with a home directory and a project in it.
struct Scratch {
    root: PathBuf,
    home: PathBuf,
}

impl Scratch {
    /// Makes the directory `name`, in place of any that an earlier run left.
    ///
    /// No two calls in a run may share a name, even one after the other. The
    /// file system that a boat.dev sandbox starts on breaks a directory made
    /// again while something still has the removed one open (#2633).
    fn new(name: &str) -> Scratch {
        static NAMES: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
        let new = NAMES.lock().unwrap().insert(name.to_string());
        assert!(new, "the scratch directory {name} is used twice");
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("build")
            .join(name);
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        common::seed_os(&home.join(".local/share/ap"));
        let scratch = Scratch {
            root: root.canonicalize().unwrap(),
            home: home.canonicalize().unwrap(),
        };
        // A `git` that reads the test's own system configuration, and never
        // the host's, whose credential helper could keep what a test signs
        // in with. Apple's git reads Xcode's configuration, which names
        // `osxkeychain`, before it, so it starts by emptying the list of
        // credential helpers.
        let git = ["/usr/bin/git", "/bin/git"]
            .into_iter()
            .find(|git| Path::new(git).exists())
            .unwrap();
        let programs = scratch.root.join("bin");
        fs::create_dir_all(&programs).unwrap();
        fs::write(
            programs.join("git"),
            format!(
                "#!/bin/sh\nGIT_CONFIG_SYSTEM={} exec {git} \"$@\"\n",
                scratch.system_config().display()
            ),
        )
        .unwrap();
        fs::set_permissions(
            programs.join("git"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        fs::write(scratch.system_config(), "[credential]\n\thelper =\n").unwrap();
        scratch
    }

    /// The system git configuration that `git` reads in [`Scratch::ap`].
    fn system_config(&self) -> PathBuf {
        self.root.join("system.gitconfig")
    }

    /// `ap`, in `dir`, with only `HOME`, a `PATH` that finds the `git` of
    /// [`Scratch::new`], and `GIT_SSL_CAINFO` in its environment, so that git
    /// trusts the certificate of the tests' git server.
    fn ap_command(&self, dir: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ap"));
        command
            .current_dir(dir)
            .env_clear()
            .env("HOME", &self.home)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.root.join("bin").display()),
            )
            .env("GIT_SSL_CAINFO", common::certificate(&self.root));
        command
    }

    /// Makes the directory `name` with an Agentfile and a lockfile of its
    /// own, in place of any it had, and returns its path.
    fn project(&self, name: &str, agentfile: &str) -> PathBuf {
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        let _ = fs::remove_file(dir.join("Agentfile.lock"));
        self.write_agentfile(&dir, agentfile);
        dir
    }

    /// Writes `agentfile` as the Agentfile in `dir`, and pins the harness it
    /// names, as [`common::pin_harness`] does, so that no build resolves it
    /// over the network. A lockfile that is already there keeps its other
    /// lines.
    fn write_agentfile(&self, dir: &Path, agentfile: &str) {
        let path = dir.join("Agentfile.lock");
        let earlier = fs::read_to_string(&path);
        fs::write(dir.join("Agentfile"), agentfile).unwrap();
        common::pin_harness(&self.home, dir);
        if let Ok(earlier) = earlier {
            let pinned = fs::read_to_string(&path).unwrap();
            let harness = common::locked_harness(&pinned);
            let others = earlier
                .lines()
                .filter(|line| !line.starts_with("LOCK ") && !line.starts_with("HARNESS "));
            let lock: String = (["LOCK 1", harness].into_iter().chain(others))
                .map(|line| format!("{line}\n"))
                .collect();
            fs::write(&path, lock).unwrap();
        }
    }

    /// Runs `ap` in `dir`, as [`Scratch::ap_command`] does. A build
    /// approves exactly the grants its Agentfile asks for, since approval
    /// has tests of its own.
    fn ap(&self, dir: &Path, args: &[&str]) -> Output {
        self.ap_with(dir, args, &[])
    }

    /// Runs `ap` as [`Scratch::ap`] does, with `env` too.
    fn ap_with(&self, dir: &Path, args: &[&str], env: &[(&str, &Path)]) -> Output {
        self.ap_granting(dir, args, env, "")
    }

    /// Runs `ap` as [`Scratch::ap_with`] does, and a build approves the
    /// grants in the text form `also` too.
    fn ap_granting(&self, dir: &Path, args: &[&str], env: &[(&str, &Path)], also: &str) -> Output {
        self.command(dir, args, env, also).output().unwrap()
    }

    /// The command that [`Scratch::ap_granting`] runs.
    fn command(&self, dir: &Path, args: &[&str], env: &[(&str, &Path)], also: &str) -> Command {
        let mut args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        if args
            .first()
            .is_some_and(|command| command == "build" || command == "update")
            && let Some(file) = self.approval(dir, &args[1..], also)
        {
            args.push(format!("--approve={}", file.display()));
        }
        let mut command = self.ap_command(dir);
        command.args(args);
        for (name, value) in env {
            command.env(name, value);
        }
        command
    }

    /// Writes the grants that the Agentfile `ap build` would read asks for,
    /// and the grants in `also`, and returns the file, or `None` if they
    /// can't be read.
    fn approval(&self, dir: &Path, args: &[String], also: &str) -> Option<PathBuf> {
        let mut target = None;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if arg == "-t" {
                args.next()?;
            } else if !arg.starts_with('-') {
                target = Some(dir.join(arg));
            }
        }
        let context = target
            .unwrap_or_else(|| dir.to_path_buf())
            .canonicalize()
            .ok()?;
        let source = fs::read_to_string(context.join("Agentfile")).ok()?;
        let instructions = agentfile::parse(&source).ok()?;
        let grants = ap::approval::grants(&instructions, |text| {
            ap::paths::HostPath::resolve(text, &context, &self.home)
        })
        .ok()?;
        let file = self.root.join("approved-grants");
        fs::write(&file, format!("{grants}{also}")).unwrap();
        Some(file)
    }

    /// Runs `ap build` in `dir`, and fails the test unless it exits 0.
    fn build(&self, dir: &Path, args: &[&str]) -> String {
        let mut all = vec!["build"];
        all.extend_from_slice(args);
        let output = self.ap(dir, &all);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        stdout(&output)
    }

    fn store(&self) -> PathBuf {
        self.home.join(".local/share/ap")
    }

    fn agents(&self) -> Agents {
        Agents::new(self.store())
    }

    fn agent(&self, name: &str) -> Agent {
        self.agents().get(name).unwrap().expect("no agent")
    }

    /// The uncompressed image of an agent's last layer, the harness
    /// configuration.
    fn configuration(&self, name: &str) -> Vec<u8> {
        let agent = self.agent(name);
        let last = agent.layers.last().expect("no layers");
        Layers::new(self.store()).get(&last.digest).unwrap()
    }

    /// The layer files in the store, by name.
    fn layer_files(&self) -> Vec<String> {
        match fs::read_dir(self.store().join("zstd-layers")) {
            Ok(entries) => {
                let mut names: Vec<String> = entries
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .collect();
                names.sort();
                names
            }
            Err(_) => Vec::new(),
        }
    }
}

/// Binds a Unix socket at `path`, however long the checkout's path is.
///
/// A socket address holds about 104 bytes, fewer than a deep checkout's
/// target directory needs, so this binds through a short link in `/tmp` to the
/// socket's directory, and removes the link afterwards.
fn bind(path: &Path) -> UnixListener {
    let link = PathBuf::from(format!("/tmp/ap-build-{}", std::process::id()));
    let _ = fs::remove_file(&link);
    symlink(path.parent().unwrap(), &link).unwrap();
    let socket = UnixListener::bind(link.join(path.file_name().unwrap()));
    fs::remove_file(&link).unwrap();
    socket.unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// What `ap build` said about each layer: `hit` or `built`, by label.
fn layer_lines(out: &str) -> Vec<(String, String)> {
    out.lines()
        .filter(|line| !line.starts_with("agent ") && !line.starts_with("host "))
        .map(|line| {
            let (status, label) = line.split_once(' ').unwrap();
            (status.to_string(), label.to_string())
        })
        .collect()
}

/// Whether `image` holds `text` as one run of bytes, which is how an
/// uncompressed EROFS image keeps a small file.
fn holds(image: &[u8], text: &str) -> bool {
    image
        .windows(text.len())
        .any(|window| window == text.as_bytes())
}

fn declared(name: &str, arguments: &[&str]) -> Declared {
    Declared {
        name: name.to_string(),
        arguments: arguments.iter().map(|a| a.to_string()).collect(),
    }
}

/// Every file and directory under `root`, with what a write would change.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, (u64, u64, i64, i64)> {
    let mut found = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let meta = fs::symlink_metadata(&path).unwrap();
        found.insert(
            path.clone(),
            (meta.ino(), meta.size(), meta.mtime(), meta.mtime_nsec()),
        );
        if meta.is_dir() {
            for entry in fs::read_dir(&path).unwrap() {
                stack.push(entry.unwrap().path());
            }
        }
    }
    found
}

/// Each OS tier's name, and the Agentfile line that asks for it. The last has
/// no `OS` line, and takes the default.
const TIERS: [(&str, &str); 4] = [
    ("minimal", "OS minimal"),
    ("standard", "OS standard"),
    ("desktop", "OS desktop"),
    ("default", "# no OS line"),
];

const SIMPLE: &str = "AGENT claude\nOS minimal\nADD ./data\n";

// spec(Build): `ap build [path]` reads the Agentfile in `path` (default: the current directory) and writes an image into the local store.
#[test]
fn build_reads_the_agentfile_in_path() {
    let scratch = Scratch::new("in-path");
    let dir = scratch.project("notes", SIMPLE);
    fs::write(dir.join("data"), "one").unwrap();
    let out = scratch.build(&scratch.root, &["notes"]);
    assert!(out.ends_with("agent notes\n"), "{out}");
    let agent = scratch.agent("notes");
    assert_eq!(agent.directory, dir.to_str().unwrap());
    // The OS, the harness, the `ADD` layer, and the harness configuration.
    assert_eq!(agent.layers.len(), 4);
    assert_eq!(scratch.layer_files().len(), 4);
}

// spec(Agentfile reference): Agent+ builds agents from the instructions in an Agentfile.
// spec(Agentfile reference): `ap build` turns an Agentfile into an image in the local store.
// spec(Overview): **Build** instructions are resolved when you run `ap build`.
// spec(Overview): Their content is captured into the image.
#[test]
fn the_example_builds_into_an_image_that_holds_what_it_names() {
    let scratch = Scratch::new("example");
    common::seed_os_layers(&scratch.store());
    let agentfile = common::example(&scratch.root.join("notes"));
    let dir = scratch.project("notes", &agentfile);
    // Each server serves every repository, and GitHub's are fetched from the
    // last one. The two `.mcp.json` files are what GitHub has.
    let own = plugin_remote(&scratch, "jgabor/agent-plus", |_| {});
    let plugins = plugin_remote(&scratch, "anthropics/claude-plugins-official", |work| {
        for (name, manifest) in [
            (
                "github",
                r#"{"github": {"type": "http", "url": "https://api.githubcopilot.com/mcp/",
                    "headers": {"Authorization": "Bearer ${GITHUB_PERSONAL_ACCESS_TOKEN}"}}}"#,
            ),
            (
                "context7",
                r#"{"mcpServers": {"context7": {"type": "http",
                    "url": "https://mcp.context7.com/mcp?client=claude-code-plugin"}}}"#,
            ),
        ] {
            let plugin = work.join("external_plugins").join(name);
            fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
            fs::write(plugin.join(".mcp.json"), manifest).unwrap();
            let named = format!("{{\"name\": \"{name}\"}}\n");
            fs::write(plugin.join(".claude-plugin/plugin.json"), named).unwrap();
        }
    });
    let skills = plugin_remote(&scratch, "anthropics/skills", |work| {
        skill(&work.join("skills/algorithmic-art"));
    });
    let via = PathBuf::from(common::git_server::Proxy::start(skills.server.port).url());

    // Nothing in it is a warning.
    let built = scratch.ap_with(&dir, &["build", "--strict"], &[("https_proxy", &via)]);
    assert_eq!(built.status.code(), Some(0), "{}", stderr(&built));
    let locked = [
        ("jgabor/agent-plus HEAD", &own),
        ("anthropics/claude-plugins-official main", &plugins),
        ("anthropics/skills main", &skills),
    ]
    .map(|(source, remote)| {
        format!(
            "SOURCE https://github.com/{source} refs/heads/main {}",
            remote.head()
        )
    });
    let mut sources = source_lines(&dir);
    sources.sort();
    let mut expected = locked.to_vec();
    expected.sort();
    assert_eq!(sources, expected);

    // T1's `share` sees where a run with this line starts.
    let workdir = declared("WORKDIR", &["~/git/agent-plus"]);
    assert!(scratch.agent("notes").declared.contains(&workdir));

    // The image is in the store, and holds what each build instruction
    // names, even once the files are gone.
    fs::remove_dir_all(dir.join("fixtures")).unwrap();
    let system = configured(&scratch, "notes", ap::adapter::claude::INSTRUCTIONS).unwrap();
    assert!(system.contains("You are a helpful assistant"), "{system}");
    assert!(holds(
        &layer_image(&scratch, "notes", "ADD ./fixtures/database.sqlite"),
        "rows"
    ));
    let repo = layer_image(&scratch, "notes", "REPO jgabor/agent-plus");
    let clone = unpacked(&scratch, &repo, "/home/agent/git/agent-plus");
    check_clone(&clone, &own.work, own.head());
    let tree = "https://github.com/anthropics/claude-plugins-official/tree/main/external_plugins";
    let plugin = plugin_files(
        &scratch,
        "notes",
        &format!("PLUGIN {tree}/context7"),
        &format!("{CLAUDE_PLUGINS}/1"),
    );
    assert!(
        file_text(&plugin, ".mcp.json").contains("https://mcp.context7.com/mcp"),
        "{plugin:?}"
    );
    let art = "SKILL https://github.com/anthropics/skills/tree/main/skills/algorithmic-art";
    let art = layer_image(&scratch, "notes", art);
    assert_eq!(skill_names(&art, CLAUDE_SKILLS), ["algorithmic-art"]);
    // The harness gets the variable, which holds the placeholder in the
    // guest. T1's `connects` sees the proxy swap in the value.
    let servers = configured(&scratch, "notes", CLAUDE_MCP).unwrap();
    let github = json_server(&servers, &["mcpServers"], "github");
    let sent = (github.get("headers")).and_then(|headers| headers.get("Authorization"));
    assert_eq!(
        sent.and_then(|value| value.as_str()),
        Some("Bearer ${GITHUB_PERSONAL_ACCESS_TOKEN}"),
        "{servers}"
    );
}

// spec(Overview): **Run** instructions are stored in the image as declarations and bound each time the agent starts.
// spec(Overview): A run instruction never bakes content from your disk or environment into the image.
// spec(ENV): A host value is never baked into the image.
#[test]
fn a_run_instruction_is_stored_as_written_and_bakes_nothing() {
    let scratch = Scratch::new("run-declared");
    let lines = [
        ("ENV", &["GREETING hello $GREETED"][..]),
        ("SECRET", &["API_TOKEN", "@api.example.com"]),
        ("SECRET", &["NOTE", "visible"]),
        ("AUTH", &["key"]),
        ("SHARE", &["./notes", "rw"]),
        ("WORKDIR", &["~/notes"]),
        ("PERSIST", &["sessions"]),
        ("PERMISSIONS", &["-read:.env"]),
        ("PORT", &["5173"]),
        ("NETWORK", &["-"]),
        ("NETWORK", &["+api.example.com"]),
        ("POLICY", &["-"]),
    ];
    let agentfile: String = (lines.iter())
        .map(|(name, arguments)| format!("{name} {}\n", arguments.join(" ")))
        .collect();
    let dir = scratch.project("notes", &format!("AGENT claude\nOS minimal\n{agentfile}"));
    // Every run instruction is here.
    for definition in agentfile::INSTRUCTIONS {
        if definition.phase == agentfile::Phase::Run {
            let named = lines.iter().any(|(name, _)| *name == definition.name);
            assert!(named, "{}", definition.name);
        }
    }
    fs::create_dir(dir.join("notes")).unwrap();
    let file = "only-in-your-file";
    fs::write(dir.join("notes/.env"), file).unwrap();
    let variables = [
        ("GREETED", "only-in-greeted"),
        ("API_TOKEN", "only-in-api-token"),
        ("NOTE", "only-in-note"),
        ("ANTHROPIC_API_KEY", "only-in-the-key"),
    ];
    let set = variables.map(|(name, value)| (name, Path::new(value)));
    let output = scratch.ap_with(&dir, &["build"], &set);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    let agent = scratch.agent("notes");
    let expected: Vec<Declared> = (lines.iter())
        .map(|(name, arguments)| declared(name, arguments))
        .collect();
    assert_eq!(agent.declared[2..], expected);

    // No layer holds a value, and neither does another file in the store.
    // The OS layer is a stand-in that holds nothing of yours.
    let os = ap::fetch::os("minimal").sha256;
    let layers = Layers::new(scratch.store());
    let compressed = scratch.store().join("zstd-layers");
    let images = (agent.layers.iter())
        .filter(|layer| layer.digest != os)
        .map(|layer| {
            let image = layers.get(&layer.digest).unwrap();
            (layer.instruction.clone(), image)
        });
    let files = (snapshot(&scratch.store()).into_keys())
        .filter(|path| path.is_file() && !path.starts_with(&compressed))
        .map(|path| (path.display().to_string(), fs::read(&path).unwrap()));
    for (place, bytes) in images.chain(files) {
        for value in variables.iter().map(|(_, value)| *value).chain([file]) {
            assert!(!holds(&bytes, value), "{place} holds {value}");
        }
    }

    // Nor does a build depend on one.
    fs::write(dir.join("notes/.env"), "changed").unwrap();
    let out = scratch.build(&dir, &[]);
    assert!(rebuilt(&out).is_empty(), "{out}");
    assert_eq!(scratch.agent("notes").layers, agent.layers);
}

/// `ap` gives each `PLUGIN` line's plugin, and each `MCP` line's source, a
/// directory named after its place among them, so this has one of each. A run
/// reads the `NETWORK` and `PERMISSIONS` lines, and the checks of those in
/// `net` and `share` prove that their order doesn't matter either.
// spec(Format): Apart from `AGENT`, which comes first, instruction order matters only for text: repeated `SYSTEM` values concatenate in file order.
#[test]
fn instruction_order_matters_only_for_text() {
    let scratch = Scratch::new("order");
    let build = |lines: &[&str]| {
        scratch.write_agentfile(
            &scratch.root.join("notes"),
            &format!("AGENT claude\n{}\n", lines.join("\n")),
        );
        scratch.build(&scratch.root.join("notes"), &[]);
        let agent = scratch.agent("notes");
        // The last layer is the configuration, whose content comes below.
        let (_, own) = agent.layers.split_last().unwrap();
        let mut layers: Vec<(String, String)> = (own.iter())
            .map(|layer| (layer.instruction.clone(), layer.digest.clone()))
            .collect();
        layers.sort();
        let mut declared: Vec<(String, Vec<String>)> = (agent.declared.into_iter())
            .map(|line| (line.name, line.arguments))
            .collect();
        declared.sort();
        // The servers of two `MCP` lines come in file order, and each is an
        // entry with a name of its own, so the file's lines are compared,
        // and not their order.
        let (mut files, _) = common::erofs::read_image(&scratch.configuration("notes"));
        files.remove(CLAUDE_MCP);
        let mut servers: Vec<String> = (configured(&scratch, "notes", CLAUDE_MCP).unwrap())
            .lines()
            .map(|line| line.trim_end_matches(',').to_string())
            .collect();
        servers.sort();
        (layers, declared, files, servers)
    };
    let dir = scratch.project("notes", "AGENT claude\n");
    for file in ["a", "b"] {
        fs::write(dir.join(file), file).unwrap();
    }
    skill(&dir.join("review"));
    claude_plugin(&dir.join("lint"), Some("lint"));
    mcp_source(&dir.join("servers"), "mcp.json", MORE_MCP);
    let mut lines = vec![
        "OS minimal",
        "PROMPT Take notes.",
        "MODEL opus",
        "EFFORT high",
        "MODE full",
        "ADD ./a",
        "ADD ./b",
        "SKILL ./review",
        "PLUGIN ./lint",
        "MCP ./servers",
        "MCP docs https://mcp.example.com/mcp",
        "COMPRESSION 4",
        "ENV ONE 1",
        "ENV TWO 2",
        "SECRET TOKEN @mcp.example.com",
        "AUTH login",
        "SHARE ./a /srv/a",
        "WORKDIR ~/notes",
        "PERSIST sessions",
        "PERMISSIONS -read:/srv/a",
        "PORT 5173",
        "NETWORK -",
        "NETWORK +mcp.example.com",
        "POLICY -",
    ];
    let written = build(&lines);
    lines.reverse();
    assert_eq!(build(&lines), written);

    let system = || configured(&scratch, "notes", ap::adapter::claude::INSTRUCTIONS).unwrap();
    lines.extend(["SYSTEM One.", "SYSTEM Two."]);
    build(&lines);
    assert!(system().contains("One.\n\nTwo."), "{}", system());
    let end = lines.len();
    lines.swap(end - 1, end - 2);
    build(&lines);
    assert!(system().contains("Two.\n\nOne."), "{}", system());
}

// spec(Build): `ap build [path]` reads the Agentfile in `path` (default: the current directory) and writes an image into the local store.
#[test]
fn build_defaults_to_the_current_directory() {
    let scratch = Scratch::new("current");
    let dir = scratch.project("notes", SIMPLE);
    fs::write(dir.join("data"), "one").unwrap();
    scratch.build(&dir, &[]);
    assert_eq!(scratch.agent("notes").directory, dir.to_str().unwrap());
}

#[test]
fn build_without_an_agentfile_fails() {
    let scratch = Scratch::new("no-agentfile");
    fs::create_dir(scratch.root.join("empty")).unwrap();
    let output = scratch.ap(&scratch.root, &["build", "empty"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("no Agentfile"),
        "{}",
        stderr(&output)
    );
}

// spec(Build): **Name.** The image is named after the Agentfile's directory.
// spec(Build): `ap build -t <name>` overrides it.
#[test]
fn the_name_comes_from_the_directory_or_t() {
    let scratch = Scratch::new("name");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    scratch.build(&dir, &[]);
    scratch.build(&dir, &["-t", "reviewer"]);
    let names: Vec<String> = scratch
        .agents()
        .list()
        .unwrap()
        .agents
        .into_iter()
        .map(|agent| agent.name)
        .collect();
    assert_eq!(names, ["notes", "reviewer"]);
}

// spec(Build): A directory name that doesn't fit needs `-t`.
#[test]
fn a_directory_name_that_does_not_fit_needs_t() {
    let scratch = Scratch::new("bad-name");
    let dir = scratch.project("My Notes", "AGENT claude\nOS minimal\n");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("-t"), "{}", stderr(&output));
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    scratch.build(&dir, &["-t", "my-notes"]);
    assert_eq!(scratch.agent("my-notes").directory, dir.to_str().unwrap());
}

#[test]
fn an_invalid_t_name_fails() {
    let scratch = Scratch::new("bad-t");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    let output = scratch.ap(&dir, &["build", "-t", "Notes"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("Notes"), "{}", stderr(&output));
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

#[test]
fn bad_usage_exits_2() {
    let scratch = Scratch::new("usage");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    for args in [
        &["build", "--nope"][..],
        &["build", "-t"],
        &["build", "a", "b"],
        &["build", "--strict", "--strict"],
        &["build", "--replace", "--replace"],
    ] {
        let output = scratch.ap(&dir, args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(stderr(&output).contains("ap build"), "{args:?}");
    }
}

#[test]
fn the_usage_message_lists_build() {
    let scratch = Scratch::new("usage-lists");
    let output = scratch.ap(&scratch.root, &[]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output)
            .contains("ap build [--strict] [--replace] [--approve=file] [-t name] [dir]"),
        "{}",
        stderr(&output)
    );
}

// spec(Build): The store remembers which directory each name was built from, and building a different directory under an existing name is an error.
#[test]
fn another_directory_under_a_name_fails() {
    let scratch = Scratch::new("taken");
    let first = scratch.project("one", "AGENT claude\nOS minimal\n");
    let second = scratch.project("two", "AGENT codex\nOS minimal\n");
    scratch.build(&first, &["-t", "agent"]);
    let output = scratch.ap(&second, &["build", "-t", "agent"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("agent"), "{}", stderr(&output));
    assert_eq!(scratch.agent("agent").directory, first.to_str().unwrap());
}

// spec(Build): If you moved the directory, `ap build --replace` takes over the name and keeps the agent's persisted state, and history and pending changes for paths under the old directory move to the new one.
#[test]
fn replace_takes_over_a_name_from_a_moved_directory() {
    let scratch = Scratch::new("replace");
    let old = scratch.project("old", "AGENT claude\nOS minimal\nSYSTEM \"before\"\n");
    scratch.build(&old, &["-t", "agent"]);
    let before = scratch.agent("agent");
    let moved = scratch.root.join("moved");
    fs::rename(&old, &moved).unwrap();
    scratch.write_agentfile(&moved, "AGENT claude\nOS minimal\nSYSTEM \"after\"\n");

    let output = scratch.ap(&moved, &["build", "-t", "agent"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("--replace"), "{}", stderr(&output));
    assert_eq!(scratch.agent("agent"), before);

    let out = scratch.build(&moved, &["--replace", "-t", "agent"]);
    assert!(out.ends_with("agent agent\n"), "{out}");
    let after = scratch.agent("agent");
    assert_eq!(after.directory, moved.to_str().unwrap());
    assert!(holds(&scratch.configuration("agent"), "after"));
    // The old configuration layer is freed, and only the new one is kept.
    assert_eq!(scratch.layer_files().len(), after.layers.len());

    // The name now belongs to the new directory, so a plain build is a hit.
    let out = scratch.build(&moved, &["-t", "agent"]);
    assert!(
        layer_lines(&out).iter().all(|(verb, _)| verb == "hit"),
        "{out}"
    );
}

/// The directory of the history of `agent` for the host directory `host`,
/// made if it is missing, as a run that starts there makes it.
fn history_of(scratch: &Scratch, agent: &str, host: &Path) -> PathBuf {
    ap::store::sessions(&scratch.store(), agent, "claude", Some(host)).unwrap()
}

/// The lock that a run holds on `history` while it is active in it.
fn active_in(history: &Path) -> fs::File {
    let lock = fs::File::create(ap::store::state_lock(history)).unwrap();
    lock.lock_shared().unwrap();
    lock
}

/// Whether a run is active in `history`.
fn is_active(history: &Path) -> bool {
    let lock = fs::File::open(ap::store::state_lock(history)).unwrap();
    matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock))
}

/// Keeps a session named `session` in the history of `agent` for the host
/// directory `host`, as a run that starts in it does, and returns the
/// history's directory.
fn keep_session(scratch: &Scratch, host: &Path, session: &str) -> PathBuf {
    let history = history_of(scratch, "agent", host);
    fs::create_dir_all(history.join("tree")).unwrap();
    fs::write(history.join("tree").join(session), session).unwrap();
    let record = format!("FILE \"{session}\" 600\n");
    fs::write(history.join("records"), record).unwrap();
    history
}

/// The names of the sessions that a run of `agent` finds when it starts in
/// the host directory `host`.
fn sessions_in(scratch: &Scratch, host: &Path) -> Vec<String> {
    let history = history_of(scratch, "agent", host);
    let sessions = fs::read_dir(history.join("tree")).into_iter().flatten();
    sessions
        .map(|session| session.unwrap().file_name().into_string().unwrap())
        .collect()
}

/// A run of `agent` that deleted `data` in a copy-on-write share of `root`,
/// and its name.
fn run_that_deleted_data(scratch: &Scratch, agent: &str, root: &Path) -> String {
    let runs = Runs::new(scratch.store());
    let run = runs.create(agent, 1).unwrap().name;
    runs.create_pending(&run).unwrap();
    let pending = runs.create_pending_share(&run, root).unwrap();
    fs::write(pending.join("records"), "DELETE \"data\"\n").unwrap();
    run
}

// spec(Build): If you moved the directory, `ap build --replace` takes over the name and keeps the agent's persisted state, and history and pending changes for paths under the old directory move to the new one.
// spec(Build): Another agent's history and pending changes stay.
// spec(SHARE): `ap build --replace` leaves that run's pending changes as they are.
#[test]
fn replace_moves_history_and_pending_changes_under_a_moved_directory() {
    let scratch = Scratch::new("replace-moves");
    let agentfile = "AGENT claude\nOS minimal\nSHARE ./project\nPERSIST sessions\n";
    let old = scratch.project("old", agentfile);
    // Its path starts as the old one does, and it isn't under it.
    let beside = scratch.root.join("old-notes");
    for dir in [&old.join("project"), &beside] {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("data"), "data\n").unwrap();
    }
    scratch.build(&old, &["-t", "agent"]);
    let history = keep_session(&scratch, &old.join("project"), "project");
    let _active = active_in(&history);
    // `--share` can share the directory itself.
    let itself = keep_session(&scratch, &old, "itself");
    let _active_in_itself = active_in(&itself);
    keep_session(&scratch, &beside, "beside");
    let run = run_that_deleted_data(&scratch, "agent", &old.join("project"));
    let run_beside = run_that_deleted_data(&scratch, "agent", &beside);
    let run_of_another = run_that_deleted_data(&scratch, "another", &old.join("project"));
    let history_of_another = history_of(&scratch, "another", &old.join("project"));
    // Its record no longer says whose run it is.
    let run_lost = run_that_deleted_data(&scratch, "agent", &old.join("project"));
    fs::write(scratch.store().join("runs").join(&run_lost), [0; 40]).unwrap();

    let moved = scratch.root.join("moved");
    fs::rename(&old, &moved).unwrap();
    // Another directory can be at the old path by now.
    fs::create_dir_all(old.join("project")).unwrap();
    // A run that kept nothing leaves an empty history.
    history_of(&scratch, "agent", &moved.join("project"));
    scratch.build(&moved, &["--replace", "-t", "agent"]);

    assert_eq!(sessions_in(&scratch, &moved.join("project")), ["project"]);
    assert_eq!(sessions_in(&scratch, &moved), ["itself"]);
    assert_eq!(sessions_in(&scratch, &beside), ["beside"]);
    assert_eq!(sessions_in(&scratch, &old.join("project")), [""; 0]);
    assert_eq!(sessions_in(&scratch, &old), [""; 0]);
    // The run is still active in the history, where the next run looks.
    let history = history_of(&scratch, "agent", &moved.join("project"));
    assert!(is_active(&history));

    let diff = scratch.ap(&scratch.root, &["diff", &run]);
    assert_eq!(diff.status.code(), Some(0), "{}", stderr(&diff));
    assert!(stdout(&diff).contains("-data\n"), "{}", stdout(&diff));
    let root = |run: &str| {
        let shares = Runs::new(scratch.store()).pending_shares(run).unwrap();
        shares[0].root.clone()
    };
    assert_eq!(root(&run), moved.join("project"));
    assert_eq!(root(&run_beside), beside);
    assert_eq!(root(&run_of_another), old.join("project"));
    assert_eq!(root(&run_lost), old.join("project"));
    let runs = Runs::new(scratch.store());
    assert!(runs.has_pending(&run_lost).unwrap());
    assert!(history_of_another.is_dir());

    // It moves again, before a run starts where it is.
    let again = scratch.root.join("again");
    fs::rename(&moved, &again).unwrap();
    // A build that was killed had moved this history already, and not its
    // lock.
    let histories = [&moved, &again].map(|host| history_of(&scratch, "agent", host));
    fs::remove_dir(&histories[1]).unwrap();
    fs::rename(&histories[0], &histories[1]).unwrap();
    scratch.build(&again, &["--replace", "-t", "agent"]);
    assert_eq!(sessions_in(&scratch, &again.join("project")), ["project"]);
    assert_eq!(sessions_in(&scratch, &again), ["itself"]);
    assert!(is_active(&histories[1]));
    assert_eq!(root(&run), again.join("project"));
}

// spec(Build): If the agent already has history for the new path, or a run is active there, that history stays, and the old path keeps its own.
#[test]
fn replace_keeps_the_history_that_the_new_directory_has() {
    let scratch = Scratch::new("replace-keeps");
    let agentfile = "AGENT claude\nOS minimal\nPERSIST sessions\n";
    let old = scratch.project("old", agentfile);
    scratch.build(&old, &["-t", "agent"]);
    keep_session(&scratch, &old, "before");
    keep_session(&scratch, &old.join("active"), "before");
    let moved = scratch.root.join("moved");
    fs::rename(&old, &moved).unwrap();
    // As `ap run --share .` there keeps it.
    keep_session(&scratch, &moved, "after");
    // A run is active here, and has kept nothing yet.
    let _active = active_in(&history_of(&scratch, "agent", &moved.join("active")));
    scratch.build(&moved, &["--replace", "-t", "agent"]);

    assert_eq!(sessions_in(&scratch, &moved), ["after"]);
    assert_eq!(sessions_in(&scratch, &old), ["before"]);
    assert_eq!(sessions_in(&scratch, &moved.join("active")), [""; 0]);
    assert_eq!(sessions_in(&scratch, &old.join("active")), ["before"]);
}

// spec(Build): If the new directory is under the old one, history and pending changes for paths already under the new one stay.
#[test]
fn replace_moves_nothing_twice_into_a_directory_under_the_old_one() {
    let scratch = Scratch::new("replace-nested");
    let agentfile = "AGENT claude\nOS minimal\nPERSIST sessions\n";
    let old = scratch.project("old", agentfile);
    scratch.build(&old, &["-t", "agent"]);
    keep_session(&scratch, &old.join("project"), "before");
    let run = run_that_deleted_data(&scratch, "agent", &old.join("project"));
    let aside = scratch.root.join("aside");
    let nested = old.join("nested");
    fs::rename(&old, &aside).unwrap();
    fs::create_dir(&old).unwrap();
    fs::rename(&aside, &nested).unwrap();
    // As `ap run --share .` there keeps them.
    keep_session(&scratch, &nested, "after");
    let run_after = run_that_deleted_data(&scratch, "agent", &nested);
    scratch.build(&nested, &["--replace", "-t", "agent"]);

    assert_eq!(sessions_in(&scratch, &nested.join("project")), ["before"]);
    assert_eq!(sessions_in(&scratch, &nested), ["after"]);
    let shares = |run: &str| Runs::new(scratch.store()).pending_shares(run).unwrap();
    assert_eq!(shares(&run)[0].root, nested.join("project"));
    assert_eq!(shares(&run_after)[0].root, nested);
}

// spec(SHARE): `ap apply`, `ap discard`, `ap rm`, `ap reset`, and `ap build --replace` take turns, even for different runs, because two runs can change the same file, and none may delete or move what an `ap apply` is landing or still uses.
// spec(SHARE): One that waits for its turn says so on standard error, even if it then succeeds.
#[cfg(target_os = "linux")]
#[test]
fn replace_waits_for_an_apply_that_is_landing_the_changes() {
    let scratch = Scratch::new("replace-waits");
    let old = scratch.project("old", "AGENT claude\nOS minimal\n");
    scratch.build(&old, &["-t", "agent"]);
    let run = run_that_deleted_data(&scratch, "agent", &old);
    let moved = scratch.root.join("moved");
    fs::rename(&old, &moved).unwrap();
    // Held as an `ap apply` of the run holds it.
    let runs = Runs::new(scratch.store());
    let held = runs.hold_pending(|| {}).unwrap().unwrap();
    let pending_lock = scratch.store().join("pending");
    // Held as an `ap build` of any agent holds it.
    let agents = scratch.store().join("agents/.lock");
    let writing = fs::File::open(&agents).unwrap();
    writing.lock().unwrap();
    let args = ["build", "--replace", "-t", "agent"];
    let mut build = scratch.command(&moved, &args, &[], "");
    build.stdout(std::process::Stdio::piped());
    build.stderr(std::process::Stdio::piped());
    let mut build = build.spawn().unwrap();
    common::wait_until("ap build", || {
        build.try_wait().unwrap().is_some()
            || common::waits_for_a_lock(build.id(), Some(&pending_lock))
    });
    assert_eq!(runs.pending_shares(&run).unwrap()[0].root, old);
    assert_eq!(scratch.agent("agent").directory, old.to_str().unwrap());
    drop(held);
    common::wait_until("ap build's turn", || {
        build.try_wait().unwrap().is_some() || common::waits_for_a_lock(build.id(), Some(&agents))
    });
    // It is its turn now, and no `ap apply` starts until it finishes.
    assert!(matches!(
        fs::File::open(&pending_lock).unwrap().try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    assert_eq!(runs.pending_shares(&run).unwrap()[0].root, old);
    drop(writing);

    let build = build.wait_with_output().unwrap();
    assert_eq!(build.status.code(), Some(0), "{}", stderr(&build));
    assert_eq!(
        stderr(&build),
        "ap: waiting for another `ap` command to finish with the pending changes\n"
    );
    assert_eq!(runs.pending_shares(&run).unwrap()[0].root, moved);
}

#[test]
fn replace_on_a_new_name_just_builds() {
    let scratch = Scratch::new("replace-new");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    scratch.build(&dir, &["--replace"]);
    assert_eq!(scratch.agent("notes").directory, dir.to_str().unwrap());
}

#[test]
fn a_rebuild_with_nothing_changed_is_a_hit_and_writes_nothing() {
    let scratch = Scratch::new("hit");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nSYSTEM ./system.md\nADD ./data\nADD ./src /work\nSHARE ./out\n",
    );
    fs::write(dir.join("system.md"), "Be careful.\n").unwrap();
    fs::write(dir.join("data"), "one").unwrap();
    fs::create_dir_all(dir.join("src/lib")).unwrap();
    fs::write(dir.join("src/lib/main.rs"), "fn main() {}\n").unwrap();
    fs::create_dir(dir.join("out")).unwrap();

    let first = layer_lines(&scratch.build(&dir, &[]));
    assert_eq!(first.len(), 5, "{first:?}");
    // The store already has the OS layer.
    assert_eq!(first[0], ("hit".to_string(), "OS minimal".to_string()));
    assert!(
        first[1..].iter().all(|(status, _)| status == "built"),
        "{first:?}"
    );
    let before = snapshot(&scratch.store());

    let second = layer_lines(&scratch.build(&dir, &[]));
    let labels = |lines: &[(String, String)]| -> Vec<String> {
        lines.iter().map(|(_, label)| label.clone()).collect()
    };
    assert_eq!(labels(&second), labels(&first));
    assert!(
        second.iter().all(|(status, _)| status == "hit"),
        "{second:?}"
    );
    assert_eq!(snapshot(&scratch.store()), before);
}

// spec(Build): Layers are independent, so changing one instruction rebuilds only that layer.
#[test]
fn changing_one_added_file_rebuilds_only_its_layer() {
    let scratch = Scratch::new("one-layer");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nADD ./a\nADD ./b\n");
    fs::write(dir.join("a"), "one").unwrap();
    fs::write(dir.join("b"), "two").unwrap();
    scratch.build(&dir, &[]);
    let before = scratch.agent("notes").layers;

    fs::write(dir.join("b"), "three").unwrap();
    let lines = layer_lines(&scratch.build(&dir, &[]));
    let statuses: Vec<&str> = lines.iter().map(|(status, _)| status.as_str()).collect();
    assert_eq!(statuses, ["hit", "hit", "hit", "built", "hit"], "{lines:?}");
    let after = scratch.agent("notes").layers;
    assert_eq!(after[..3], before[..3]);
    assert_ne!(after[3], before[3]);
    assert_eq!(after[4], before[4]);
    // The layer nothing uses any more is freed.
    assert_eq!(scratch.layer_files().len(), 5);
}

/// The label of each layer that `ap build` didn't find in the store.
fn rebuilt(out: &str) -> Vec<String> {
    (layer_lines(out).into_iter())
        .filter(|(status, _)| status != "hit")
        .map(|(_, label)| label)
        .collect()
}

// spec(Build): **Layers.** The agent's lowest layers are those of its tier's OS image.
// spec(Build): `AGENT` produces one layer, and so does each `ADD`, `REPO`, `SKILL`, `PLUGIN`, and `MCP <source>`.
// spec(Build): `SYSTEM`, `PROMPT`, `MODEL`, `EFFORT`, `MODE`, and `COMPRESSION` produce no layer of their own.
#[test]
fn which_instructions_produce_a_layer_of_their_own() {
    let scratch = Scratch::new("layer-each");
    common::seed_os_layers(&scratch.store());
    let remote = Remote::new(&scratch, "tools");
    let lines = format!(
        "ADD ./a\nREPO {}\nSKILL ./review\nADD ./b\nPLUGIN ./lint\nMCP ./servers\n\
         MCP docs https://mcp.example.com/mcp\n",
        remote.url
    );
    let dir = scratch.project(
        "notes",
        &format!("AGENT claude:2.1.3\nOS standard\n{lines}"),
    );
    fs::write(dir.join("a"), "one").unwrap();
    fs::write(dir.join("b"), "two").unwrap();
    skill(&dir.join("review"));
    claude_plugin(&dir.join("lint"), Some("lint"));
    mcp_source(&dir.join("servers"), "mcp.json", MORE_MCP);
    // The layers the store records for the agent, lowest first.
    let layers = || -> Vec<String> {
        (scratch.agent("notes").layers.into_iter())
            .map(|layer| layer.instruction)
            .collect()
    };
    let repo = format!("REPO {}", remote.url);
    let each = [
        "OS minimal",
        "OS standard",
        "AGENT claude:2.1.3",
        "ADD ./a",
        repo.as_str(),
        "SKILL ./review",
        "ADD ./b",
        "PLUGIN ./lint",
        "MCP ./servers",
        "harness configuration",
    ];
    scratch.build(&dir, &[]);
    assert_eq!(layers(), each);

    scratch.write_agentfile(
        &dir,
        &format!(
            "AGENT claude:2.1.3\nOS standard\nSYSTEM Be careful.\nPROMPT Take notes.\n\
             MODEL opus\nEFFORT high\nMODE full\nCOMPRESSION 9\n{lines}"
        ),
    );
    scratch.build(&dir, &[]);
    assert_eq!(layers(), each);
}

// spec(Build): A layer is keyed by the instruction, its arguments, and its resolved inputs: commit SHAs, URL digests, and file hashes.
#[test]
fn a_layer_is_built_again_when_its_instruction_an_argument_or_an_input_changes() {
    let scratch = Scratch::new("layer-key");
    let mut remote = Remote::new(&scratch, "tools");
    let repo = format!("REPO {}", remote.url);
    let agentfile = |first: &str, third: &str| {
        format!("AGENT claude:2.1.3\nOS minimal\n{first}\nADD ./b\n{third}\n{repo}\n")
    };
    let dir = scratch.project("notes", &agentfile("ADD ./a /opt/a", "ADD ./review"));
    fs::write(dir.join("a"), "one").unwrap();
    fs::write(dir.join("b"), "two").unwrap();
    skill(&dir.join("review"));
    scratch.build(&dir, &[]);
    // Nothing changed, so every layer is a hit.
    let out = scratch.build(&dir, &[]);
    assert!(rebuilt(&out).is_empty(), "{out}");

    // The instruction, with the same arguments and files. No two
    // instructions put their content in the same place, so the content
    // changes too.
    scratch.write_agentfile(&dir, &agentfile("ADD ./a /opt/a", "SKILL ./review"));
    assert_eq!(rebuilt(&scratch.build(&dir, &[])), ["SKILL ./review"]);

    // An argument: the same file, from another path, to the same place. The
    // layer holds what it held, and is built again all the same.
    let before = layer_image(&scratch, "notes", "ADD ./a /opt/a");
    fs::write(dir.join("c"), "one").unwrap();
    scratch.write_agentfile(&dir, &agentfile("ADD ./c /opt/a", "SKILL ./review"));
    assert_eq!(rebuilt(&scratch.build(&dir, &[])), ["ADD ./c /opt/a"]);
    assert_eq!(layer_image(&scratch, "notes", "ADD ./c /opt/a"), before);

    // A commit SHA, which `ap update` resolves again, with the same files.
    common::repo::run(
        &remote.work,
        &["commit", "-q", "--allow-empty", "-m", "empty"],
    );
    remote.push();
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(rebuilt(&stdout(&output)), [repo.as_str()]);

    // A URL digest: the lockfile pins another file for the harness.
    let path = dir.join("Agentfile.lock");
    let lock = fs::read_to_string(&path).unwrap();
    let (old, other) = (
        common::digest(common::HARNESS),
        b"#!/bin/sh\necho another\n",
    );
    let new = common::digest(other);
    fs::write(common::cached(&scratch.home, &new), other).unwrap();
    assert!(
        lock.starts_with(&format!(
            "LOCK 1\nHARNESS claude 2.1.3 {}\n",
            common::per_arch(&old, &old)
        )),
        "{lock}"
    );
    fs::write(&path, lock.replace(&old, &new)).unwrap();
    assert_eq!(rebuilt(&scratch.build(&dir, &[])), ["AGENT claude:2.1.3"]);

    // A file hash, with the same size.
    fs::write(dir.join("b"), "owt").unwrap();
    assert_eq!(rebuilt(&scratch.build(&dir, &[])), ["ADD ./b"]);
}

// spec(Build): A final, small layer holds the harness configuration rendered from `SYSTEM`, `PROMPT`, and `MCP`, and from other instructions where the harness needs them, such as `MODE` for Claude Code and `PLUGIN` for Codex.
#[test]
fn the_last_layer_holds_the_configuration_the_adapter_renders() {
    use ap::adapter::{claude, codex};
    // Each harness, with the line that only its configuration renders, that
    // line changed, the file and text the change puts there, and the layer
    // of its own that the change builds, if any.
    for (agent, instructions, servers, (line, changed, own, put, built)) in [
        (
            "claude:2.1.323",
            claude::INSTRUCTIONS,
            CLAUDE_MCP,
            (
                "MODE auto",
                "MODE full",
                claude::SETTINGS,
                "skipDangerous",
                None,
            ),
        ),
        (
            "codex:0.171.0",
            codex::INSTRUCTIONS,
            CODEX_MCP,
            (
                "PLUGIN ./tools",
                "PLUGIN ./tidy",
                CODEX_MCP,
                "tidy@ap",
                Some("PLUGIN ./tidy"),
            ),
        ),
    ] {
        let scratch = Scratch::new(&format!("layer-configuration-{}", &agent[..5]));
        let agentfile = |system: &str, prompt: &str, host: &str, line: &str| {
            format!(
                "AGENT {agent}\nOS minimal\nSYSTEM {system}\nPROMPT {prompt}\n{line}\n\
                 ADD ./big\nMCP ./servers\nMCP docs https://{host}/mcp\n"
            )
        };
        let dir = scratch.project(
            "notes",
            &agentfile("Be careful.", "Take notes.", "one.test", line),
        );
        // The configuration is smaller than this one file, which another
        // layer holds.
        let big = 1 << 20;
        fs::write(dir.join("big"), vec![b'x'; big]).unwrap();
        mcp_source(&dir.join("servers"), "mcp.json", MORE_MCP);
        agent_plugin(&dir.join("tools"), "tools");
        agent_plugin(&dir.join("tidy"), "tidy");
        scratch.build(&dir, &[]);
        let layers = scratch.agent("notes").layers;
        assert_eq!(layers.last().unwrap().instruction, "harness configuration");
        let size = scratch.configuration("notes").len();
        assert!(size < big, "{agent}: the configuration takes {size} bytes");
        let file = |path: &str| configured(&scratch, "notes", path).unwrap_or_default();
        assert!(file(instructions).contains("Be careful."), "{agent}");
        assert_eq!(file("/etc/ap/prompt"), "Take notes.", "{agent}");
        assert!(file(servers).contains("more"), "{agent}: {}", file(servers));
        assert!(
            file(servers).contains("one.test"),
            "{agent}: {}",
            file(servers)
        );
        assert!(!file(own).contains(put), "{agent}: {}", file(own));

        // A change to each one reaches the configuration, and no other
        // layer but a plugin's own.
        for (system, prompt, host, setting, path, text, also) in [
            (
                "Be brief.",
                "Take notes.",
                "one.test",
                line,
                instructions,
                "Be brief.",
                None,
            ),
            (
                "Be brief.",
                "Read notes.",
                "one.test",
                line,
                "/etc/ap/prompt",
                "Read notes.",
                None,
            ),
            (
                "Be brief.",
                "Read notes.",
                "two.test",
                line,
                servers,
                "two.test",
                None,
            ),
            (
                "Be brief.",
                "Read notes.",
                "two.test",
                changed,
                own,
                put,
                built,
            ),
        ] {
            scratch.write_agentfile(&dir, &agentfile(system, prompt, host, setting));
            let out = scratch.build(&dir, &[]);
            let expected: Vec<&str> = also.into_iter().chain(["harness configuration"]).collect();
            assert_eq!(rebuilt(&out), expected, "{agent}: {out}");
            assert!(file(path).contains(text), "{agent}: {}", file(path));
        }
    }
}

// spec(Build): **Store.** Layers are stored by the digest of their uncompressed content and shared across every agent in the store.
#[test]
fn agents_share_their_layers() {
    let scratch = Scratch::new("shared");
    let one = scratch.project("one", SIMPLE);
    let two = scratch.project("two", SIMPLE);
    fs::write(one.join("data"), "same").unwrap();
    fs::write(two.join("data"), "same").unwrap();
    scratch.build(&one, &[]);
    let lines = layer_lines(&scratch.build(&two, &[]));
    assert!(lines.iter().all(|(status, _)| status == "hit"), "{lines:?}");
    assert_eq!(scratch.agent("one").layers, scratch.agent("two").layers);
    assert_eq!(scratch.layer_files().len(), 4);
}

// spec(Text values): **Bare path.** A value that is one [argument](#arguments) and starts with an unquoted `./`, `../`, `/`, or `~/` is the path of a host file whose content is the text.
// spec(Overview): **Build** instructions are resolved when you run `ap build`.
// spec(Overview): Their content is captured into the image.
#[test]
fn a_text_path_is_read_at_build_time() {
    let scratch = Scratch::new("text-path");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nSYSTEM ./system.md\nPROMPT ./prompt.md\nADD ./data\n",
    );
    fs::write(dir.join("system.md"), "Be careful.\n").unwrap();
    fs::write(dir.join("prompt.md"), "Review the notes.\n").unwrap();
    fs::write(dir.join("data"), "one").unwrap();
    scratch.build(&dir, &[]);
    let before = scratch.agent("notes").layers;
    let image = scratch.configuration("notes");
    assert!(holds(&image, "Be careful.\n"));
    assert!(holds(&image, "Review the notes.\n"));

    for file in ["system.md", "prompt.md"] {
        fs::write(dir.join(file), "Something else.\n").unwrap();
        let lines = layer_lines(&scratch.build(&dir, &[]));
        let statuses: Vec<&str> = lines.iter().map(|(status, _)| status.as_str()).collect();
        assert_eq!(
            statuses,
            ["hit", "hit", "hit", "built"],
            "{file}: {lines:?}"
        );
    }
    let after = scratch.agent("notes").layers;
    assert_eq!(after[..3], before[..3]);
    assert_ne!(after[3], before[3]);
}

// spec(SYSTEM): The values of repeated `SYSTEM` lines concatenate in file order, separated by a blank line.
#[test]
fn system_values_concatenate_with_a_blank_line() {
    let scratch = Scratch::new("system-join");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nSYSTEM One.\nSYSTEM ./two.md\nSYSTEM\n```\nThree.\n```\n",
    );
    // A value's own blank lines are kept.
    fs::write(dir.join("two.md"), "Two.\n\n").unwrap();
    scratch.build(&dir, &[]);
    let image = scratch.configuration("notes");
    assert!(holds(&image, "One.\n\nTwo.\n\n\nThree.\n"));
    assert!(holds(&image, "CLAUDE.md"));
}

#[test]
fn the_adapter_layer_is_the_same_for_two_builds() {
    let agentfile =
        "AGENT claude:2.1.323\nOS minimal\nSYSTEM Be careful.\nMODEL opus\nEFFORT max\nMODE full\n";
    let images: Vec<(String, Vec<u8>)> = ["adapter-one", "adapter-two"]
        .into_iter()
        .map(|name| {
            let scratch = Scratch::new(name);
            let dir = scratch.project("notes", agentfile);
            scratch.build(&dir, &[]);
            let digest = scratch.agent("notes").layers.last().unwrap().digest.clone();
            (digest, scratch.configuration("notes"))
        })
        .collect();
    assert_eq!(images[0].0, images[1].0);
    let image = &images[0].1;
    for text in [
        "CLAUDE.md",
        "Be careful.\n",
        "settings.json",
        "\"DISABLE_AUTOUPDATER\": \"1\"",
        "\"skipDangerousModePermissionPrompt\": true",
        ".claude.json",
        "\"hasCompletedOnboarding\": true",
        "\"hasTrustDialogAccepted\": true",
    ] {
        assert!(holds(image, text), "the layer doesn't hold {text}");
    }
}

#[test]
fn the_codex_adapter_layer_is_the_same_for_two_builds() {
    let agentfile = "AGENT codex:0.169.0\nOS minimal\nSYSTEM Be careful.\nMODEL gpt-5.5-codex\nEFFORT max\nMODE edit\n";
    let images: Vec<(String, Vec<u8>)> = ["codex-adapter-one", "codex-adapter-two"]
        .into_iter()
        .map(|name| {
            let scratch = Scratch::new(name);
            let dir = scratch.project("notes", agentfile);
            scratch.build(&dir, &[]);
            let digest = scratch.agent("notes").layers.last().unwrap().digest.clone();
            (digest, scratch.configuration("notes"))
        })
        .collect();
    assert_eq!(images[0].0, images[1].0);
    let image = &images[0].1;
    for text in [
        "AGENTS.md",
        "Be careful.\n",
        "config.toml",
        "check_for_update_on_startup = false",
        "screen_reader_detection_done = true",
    ] {
        assert!(holds(image, text), "the layer doesn't hold {text}");
    }
}

#[test]
fn a_codex_older_than_the_adapter_configures_fails() {
    let scratch = Scratch::new("codex-too-old");
    let dir = scratch.project("notes", "AGENT codex:0.136.0\nOS minimal\n");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Agentfile:1: Codex 0.136.0 is older than 0.137.0, the oldest version `ap` configures\n"
    );
    assert!(scratch.agents().get("notes").unwrap().is_none());
}

// spec(EFFORT): A level the harness doesn't accept is a build warning, and the adapter uses the nearest lower level, or the harness's lowest level if none is lower.
#[test]
fn an_effort_the_locked_codex_doesnt_take_is_a_warning() {
    let scratch = Scratch::new("codex-effort-warning");
    let dir = scratch.project("notes", "AGENT codex:0.137.0\nOS minimal\nEFFORT max\n");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Agentfile:3: warning: Codex 0.137.0 doesn't accept `EFFORT max`, so it uses `xhigh`\n"
    );
}

// spec(EFFORT): A level the harness doesn't accept is a build warning, and the adapter uses the nearest lower level, or the harness's lowest level if none is lower.
// spec(Build): `ap build --strict` turns warnings into errors.
#[test]
fn an_effort_the_locked_version_doesnt_take_is_a_warning() {
    let scratch = Scratch::new("effort-warning");
    let dir = scratch.project("notes", "AGENT claude:2.1.110\nOS minimal\nEFFORT xhigh\n");
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let message = stderr(&output);
    assert_eq!(
        message,
        "Agentfile:3: Claude Code 2.1.110 doesn't accept `EFFORT xhigh`, so it uses `high`\n"
    );
    assert!(scratch.agents().get("notes").unwrap().is_none());

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Agentfile:3: warning: Claude Code 2.1.110 doesn't accept `EFFORT xhigh`, so it uses `high`\n"
    );

    // A version that takes the level builds without a word.
    scratch.write_agentfile(&dir, "AGENT claude:2.1.111\nOS minimal\nEFFORT xhigh\n");
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
}

// spec(EFFORT): A level the model doesn't support is left to the harness, at run time.
#[test]
fn an_effort_with_a_model_ap_doesnt_know_builds_without_a_warning() {
    let scratch = Scratch::new("effort-unknown-model");
    for (agent, model) in [
        ("claude:2.1.323", "no-such-model"),
        ("codex:0.171.0", "no-such-model"),
        ("antigravity:1.5.30", "no-such-model"),
        ("opencode:2.5.1", "no-such/model"),
    ] {
        let source = format!("AGENT {agent}\nOS minimal\nMODEL {model}\nEFFORT max\n");
        let dir = scratch.project("notes", &source);
        let output = scratch.ap(&dir, &["build", "--strict"]);
        assert_eq!(output.status.code(), Some(0), "{agent}: {output:?}");
        assert_eq!(stderr(&output), "", "{agent}");
    }
}

#[test]
fn literal_text_is_captured_too() {
    let scratch = Scratch::new("text-literal");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nSYSTEM Be careful.\n");
    scratch.build(&dir, &[]);
    let before = scratch.agent("notes").layers;
    scratch.write_agentfile(&dir, "AGENT claude\nOS minimal\nSYSTEM Be bold.\n");
    scratch.build(&dir, &[]);
    assert_ne!(scratch.agent("notes").layers, before);
}

// spec(Text values): A missing file is an error, never silently treated as text.
// spec(Text values): **Bare path.** A value that is one [argument](#arguments) and starts with an unquoted `./`, `../`, `/`, or `~/` is the path of a host file whose content is the text.
#[test]
fn a_missing_text_file_is_an_error() {
    let scratch = Scratch::new("text-missing");
    for (name, line) in [
        ("system", "SYSTEM ./missing.md"),
        ("prompt", "PROMPT ./missing.md"),
        ("command", "PROMPT /review"),
    ] {
        let dir = scratch.project(name, &format!("AGENT claude\nOS minimal\n{line}\n"));
        let output = scratch.ap(&dir, &["build", "-t", "notes"]);
        assert_eq!(output.status.code(), Some(1), "{line}");
        let message = stderr(&output);
        assert!(message.starts_with("Agentfile:3: "), "{message}");
        let file = line.rsplit(['/', ' ']).next().unwrap();
        assert!(message.contains(file), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
    // Quoted, it is a slash command.
    let dir = scratch.project("quoted", "AGENT claude\nOS minimal\nPROMPT \"/review\"\n");
    scratch.build(&dir, &[]);
    assert_eq!(
        configured(&scratch, "quoted", "/etc/ap/prompt").as_deref(),
        Some("/review")
    );
}

// spec(SHARE): A missing `<src>` is an error, at build time and at run time.
#[test]
fn a_missing_share_source_is_an_error() {
    let scratch = Scratch::new("share-missing");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nSHARE ./here\nSHARE ./gone\n",
    );
    fs::create_dir(dir.join("here")).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:4: "), "{message}");
    assert!(message.contains("gone"), "{message}");
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(EFFORT under Antigravity): `EFFORT` with such a `MODEL` and a different level is a build error under Antigravity, and the error names both lines.
#[test]
fn an_antigravity_effort_unlike_the_level_in_the_model_name_fails_the_build() {
    let scratch = Scratch::new("agy-levels");
    let agent = "AGENT antigravity:1.5.30\nOS minimal\n";
    let dir = scratch.project(
        "levels",
        &format!("{agent}MODEL gemini-3.8-flash-medium\nEFFORT low\n"),
    );
    let refused = "Agentfile:4: `MODEL gemini-3.8-flash-medium` on line 3 ends in the level \
                   `medium`, so it conflicts with `EFFORT low`. Remove this `EFFORT` line, or the \
                   level from the model's name\n";
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(stderr(&output), refused);
    // So there is no agent that an interactive run, a headless run, or a
    // session could start, and a run that names the path gives the error.
    assert!(scratch.agents().list().unwrap().agents.is_empty());
    for arguments in [&["run", "./"][..], &["run", "./", "-p", "Say hi."]] {
        let output = scratch.ap(&dir, arguments);
        assert_eq!(output.status.code(), Some(125), "{output:?}");
        assert!(stderr(&output).contains(refused), "{output:?}");
    }
    let output = scratch.ap(&dir, &["acp", "levels"]);
    assert_eq!(output.status.code(), Some(125), "{output:?}");
    assert_eq!(stderr(&output), "ap: no agent named levels\n");

    // The lines can come in either order.
    scratch.write_agentfile(
        &dir,
        &format!("{agent}EFFORT xhigh\nMODEL gemini-4-neon-high\n"),
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let message = stderr(&output);
    assert!(
        message.starts_with("Agentfile:3: `MODEL gemini-4-neon-high` on line 4 "),
        "{message}"
    );

    // The same level, a name with none, and another harness's model build.
    for settings in [
        "AGENT antigravity:1.5.30\nMODEL gemini-3.8-flash-medium\nEFFORT medium\n",
        "AGENT antigravity:1.5.30\nMODEL gemini-3.8-flash-medium\n",
        "AGENT antigravity:1.5.30\nMODEL gemini-3.8-flash\nEFFORT low\n",
        "AGENT claude\nMODEL custom-medium\nEFFORT low\n",
        "AGENT opencode:2.5.1\nMODEL google/gemini-3.8-flash-medium\nEFFORT low\n",
    ] {
        let dir = scratch.project("builds", &format!("{settings}OS minimal\n"));
        scratch.build(&dir, &[]);
    }
}

// spec(PERMISSIONS): A rule for a guest path outside every share and persisted state is an error that names the path, at build time and at run time.
#[test]
fn a_permissions_rule_outside_every_share_fails_the_build() {
    let scratch = Scratch::new("permissions-outside");
    let shares = "AGENT claude\nOS minimal\nSHARE ./work\nSHARE ./todo.md /srv/todo.md ro\n";
    let rules = [
        "-read:.env",
        "-write:./src/../.husky",
        "-read:/home/agent/work/secrets",
        "-write:~",
        "-write:/srv/todo.md",
    ];
    let rules: String = rules.map(|rule| format!("PERMISSIONS {rule}\n")).concat();
    let dir = scratch.project("rules", &format!("{shares}{rules}"));
    fs::create_dir(dir.join("work")).unwrap();
    fs::write(dir.join("todo.md"), "").unwrap();
    scratch.build(&dir, &[]);

    let outside = [
        "-read:/etc/hosts",
        "-read:~/notes",
        "-write:/srv/todo.md/x",
        "-read:../work2",
    ];
    let rules: String = outside.map(|rule| format!("PERMISSIONS {rule}\n")).concat();
    scratch.write_agentfile(&dir, &format!("{shares}{rules}"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let paths = [
        "/etc/hosts",
        "/home/agent/notes",
        "/srv/todo.md/x",
        "/home/agent/work2",
    ];
    let expected: String = (outside.iter().zip(paths).enumerate())
        .map(|(index, (rule, path))| {
            format!(
                "Agentfile:{}: `PERMISSIONS {rule}`: `{path}` is outside every share and persisted state\n",
                index + 5
            )
        })
        .collect();
    assert_eq!(stderr(&output), expected);
}

// spec(PERMISSIONS): `PERMISSIONS` decides which files in shares and in persisted state the agent can read and write.
#[test]
fn a_build_takes_a_permissions_rule_in_persisted_state() {
    let scratch = Scratch::new("permissions-persisted");
    let build = |persist: &str, rule: &str| {
        let agentfile = format!("AGENT claude\nOS minimal\n{persist}PERMISSIONS {rule}\n");
        let dir = scratch.project("rules", &agentfile);
        scratch.ap(&dir, &["build"])
    };
    for (persist, rule, path) in [
        (
            "PERSIST sessions\n",
            "-read:~/.claude/projects",
            "/home/agent/.claude/projects",
        ),
        ("PERSIST home\n", "-write:~/.bashrc", "/home/agent/.bashrc"),
        ("AUTH login\n", "-read:~/.claude", "/home/agent/.claude"),
    ] {
        let output = build(persist, rule);
        assert_eq!(output.status.code(), Some(0), "{persist}{rule}: {output:?}");
        // Without the persisted state, no share holds the path.
        let output = build("", rule);
        assert_eq!(output.status.code(), Some(1), "{rule}: {output:?}");
        assert_eq!(
            stderr(&output),
            format!(
                "Agentfile:3: `PERMISSIONS {rule}`: `{path}` is outside every share and persisted state\n"
            ),
        );
    }
}

// spec(Overview): **Run** instructions are stored in the image as declarations and bound each time the agent starts.
// spec(Overview): A run instruction never bakes content from your disk or environment into the image.
#[test]
fn an_image_stores_a_share_as_a_request() {
    let scratch = Scratch::new("share-request");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nSHARE ./notes\nSHARE ./work rw\nSHARE ./todo.md ro\n",
    );
    let yours = [
        ("notes/shared.md", "A note that only your files hold.\n"),
        ("work/plan.md", "A plan that only your files hold.\n"),
        ("todo.md", "A list that only your files hold.\n"),
    ];
    for (path, text) in yours {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    scratch.build(&dir, &[]);
    let agent = scratch.agent("notes");
    for share in [
        declared("SHARE", &["./notes"]),
        declared("SHARE", &["./work", "rw"]),
        declared("SHARE", &["./todo.md", "ro"]),
    ] {
        assert!(agent.declared.contains(&share), "{:?}", agent.declared);
    }
    // The OS layer is a stand-in that holds nothing of yours.
    let layers = Layers::new(scratch.store());
    let os = ap::fetch::os("minimal").sha256;
    for layer in agent.layers.iter().filter(|layer| layer.digest != os) {
        let image = layers.get(&layer.digest).unwrap();
        for (path, text) in yours {
            assert!(!holds(&image, text), "{path} is in {}", layer.digest);
        }
    }

    // Your files can change, and no layer does.
    fs::write(dir.join("notes/shared.md"), "Changed.\n").unwrap();
    fs::write(dir.join("notes/more.md"), "More.\n").unwrap();
    fs::write(dir.join("todo.md"), "Changed too.\n").unwrap();
    let lines = layer_lines(&scratch.build(&dir, &[]));
    assert!(lines.iter().all(|(status, _)| status == "hit"), "{lines:?}");
    assert_eq!(scratch.agent("notes").layers, agent.layers);
}

#[test]
fn a_missing_add_source_is_an_error() {
    let scratch = Scratch::new("add-missing");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nADD ./gone\n");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("gone"), "{message}");
}

#[test]
fn instructions_that_are_not_built_yet_fail() {
    let scratch = Scratch::new("not-yet");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\n\
         SEAL GITHUB_TOKEN @api.github.com\n\
         NETWORK +\n",
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message, "Agentfile:3: `SEAL` is not built yet\n");
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(Overview): `ap build` reports every error it can find in the Agentfile itself.
#[test]
fn build_reports_every_error() {
    let scratch = Scratch::new("every-error");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nNOPE x\nMODEL opus\nMODEL sonnet\n",
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 2, "{message}");
    assert!(lines[0].starts_with("Agentfile:3: "), "{message}");
    assert!(lines[1].starts_with("Agentfile:5: "), "{message}");

    // Errors that need the host are reported together, in line order.
    scratch.write_agentfile(
        &dir,
        "AGENT claude\nOS minimal\nSHARE ./gone\nSYSTEM ./missing.md\nADD ./absent\nREPO ./local\n",
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 4, "{message}");
    for (line, number) in lines.iter().zip(3..) {
        assert!(
            line.starts_with(&format!("Agentfile:{number}: ")),
            "{message}"
        );
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

#[test]
fn a_destination_error_does_not_hide_other_errors() {
    let scratch = Scratch::new("destination-and-more");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nADD ./data /etc/data\nREPO jgabor/tools/part\nSYSTEM ./missing.md\n",
    );
    fs::write(dir.join("data"), "one").unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 3, "{message}");
    for (line, number) in lines.iter().zip(3..) {
        assert!(
            line.starts_with(&format!("Agentfile:{number}: ")),
            "{message}"
        );
    }
}

// spec(Overview): `ap build` reports every error it can find in the Agentfile itself.
// spec(Overview): An error that depends on what another line says waits while that line can't be read.
#[test]
fn no_error_in_the_agentfile_hides_another() {
    let scratch = Scratch::new("every-error-together");
    // Each Agentfile, with the lines of its errors.
    for (agentfile, lines) in [
        // A line that can't be read, a reserved destination, and a name used
        // twice.
        (
            "AGENT claude\nOS minimal\nNOPE x\nADD ./data /etc/data\nREPO a/tools\nREPO b/tools\n",
            &[3, 4, 6][..],
        ),
        // A destination, and the name of `ap`'s own MCP server.
        (
            "AGENT claude\nOS minimal\nADD ./data /etc/data\nMCP ap https://example.com/mcp\n",
            &[3, 4],
        ),
        // Lines that can't be read, with each check of a destination or a
        // source.
        (
            "AGENT claude\nOS huge\nADD\nADD ../data\nSHARE ./data ~/a\nADD ./data ~/a/b\n\
             REPO a/tools/part\nMCP ap https://example.com/mcp\n\
             MCP docs https://example.com/mcp\nMCP docs https://example.com/mcp\n",
            &[2, 3, 4, 6, 7, 8, 10],
        ),
        // A name used twice, and a source that names a subdirectory.
        (
            "AGENT claude\nOS minimal\nREPO a/tools\nREPO b/tools\nREPO c/other/part\n",
            &[4, 5],
        ),
        // `EFFORT` against `MODEL`, whatever the other settings are.
        (
            "AGENT antigravity\nOS huge\nMODEL gemini-3.8-flash-low\nEFFORT high\n",
            &[2, 4],
        ),
        (
            "AGENT opencode\nOS minimal\nNOPE x\nMODEL opus\nPERSIST home\n",
            &[3, 4, 5],
        ),
        // A rule for a harness host is an error whatever the other rules say.
        (
            "AGENT claude\nNETWORK \"+github.com\nNETWORK +https://api.anthropic.com/v1\n",
            &[2, 3],
        ),
        // The first line has the error of a missing `AGENT` and its own.
        ("ADD ./data /etc/data\nOS minimal\n", &[1, 1]),
        ("NOPE x\nOS minimal\nADD ./data /etc/data\n", &[1, 1, 3]),
        // No line gets an error only because another can't be read.
        ("AGENT codex 0.50.0\nAUTH token\n", &[1]),
        ("AGENT opencode\nMODEL acme/x high\nAUTH key\n", &[2]),
        ("AGENT \"claude\nAGENT opencode\nPERSIST home\n", &[1, 2]),
        (
            "AGENT claude\nNETWORK \"+*.com\nNETWORK +anthropic.com\nNETWORK -console.anthropic.com\n",
            &[2],
        ),
        (
            "AGENT opencode\nOS minimal\nMODEL \"a/b\nEFFORT high\nAUTH \"login\nPERSIST home\n",
            &[3, 5],
        ),
        (
            "AGENT claude\nNETWORK \"+api.example.com\nSECRET TOKEN @api.example.com\n",
            &[2],
        ),
    ] {
        let dir = scratch.project("notes", agentfile);
        fs::write(dir.join("data"), "one").unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{agentfile}");
        let message = stderr(&output);
        let found: Vec<usize> = (message.lines())
            .map(|line| {
                let rest = line.strip_prefix("Agentfile:").expect(&message);
                rest.split(':').next().unwrap().parse().unwrap()
            })
            .collect();
        assert_eq!(found, lines, "{agentfile}{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

#[test]
fn a_layer_that_can_not_be_made_writes_nothing() {
    let scratch = Scratch::new("bad-image");
    let long = "x".repeat(256);
    let dir = scratch.project(
        "notes",
        &format!("AGENT claude\nOS minimal\nADD ./a\nADD ./b /work/{long}\n"),
    );
    fs::write(dir.join("a"), "one").unwrap();
    fs::write(dir.join("b"), "two").unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:4: "), "{message}");
    assert_eq!(scratch.layer_files(), [ap::fetch::os("minimal").sha256]);
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

#[test]
fn errors_name_the_agentfile_by_its_path() {
    let scratch = Scratch::new("error-path");
    scratch.project("notes", "AGENT claude\nOS minimal\nNOPE x\n");
    let output = scratch.ap(&scratch.root, &["build", "notes"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).starts_with("notes/Agentfile:3: "),
        "{}",
        stderr(&output)
    );
}

// spec(Build): `ap build --strict` turns warnings into errors.
#[test]
fn strict_turns_a_warning_into_an_error() {
    let scratch = Scratch::new("strict");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nADD ./data\n");
    fs::create_dir(dir.join("data")).unwrap();
    let _socket = bind(&dir.join("data/socket"));

    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(!message.contains("warning"), "{message}");
    assert!(message.contains("socket"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());
    assert_eq!(scratch.layer_files(), [ap::fetch::os("minimal").sha256]);

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: warning: "), "{message}");
    assert!(message.contains("socket"), "{message}");
    scratch.agent("notes");
}

// spec(Run): **Headless or interactive.** A run is headless when it has a non-empty prompt, either `PROMPT` or `-p`/`--prompt` on the command line.
#[test]
fn an_empty_prompt_is_not_recorded_so_its_runs_are_interactive() {
    let scratch = Scratch::new("empty-prompt");
    let dir = scratch.project("quiet", "AGENT claude:2.1.319\nOS minimal\nPROMPT \"\"\n");
    scratch.build(&dir, &[]);
    assert_eq!(
        scratch.agent("quiet").declared,
        [
            declared("AGENT", &["claude:2.1.319"]),
            declared("OS", &["minimal"]),
        ]
    );
}

#[test]
fn settings_and_run_instructions_are_recorded() {
    let scratch = Scratch::new("recorded");
    let dir = scratch.project(
        "notes",
        "AGENT claude:2.1.319\n\
         OS minimal\n\
         SYSTEM Be careful.\n\
         PROMPT Take notes.\n\
         MODEL opus\n\
         EFFORT high\n\
         MODE auto\n\
         ADD ./data\n\
         ENV LOG_LEVEL debug\n\
         SHARE ./out rw\n\
         WORKDIR ~/out\n\
         NETWORK +example.com\n",
    );
    fs::write(dir.join("data"), "one").unwrap();
    fs::create_dir(dir.join("out")).unwrap();
    let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    scratch.build(&dir, &[]);
    let agent = scratch.agent("notes");
    assert_eq!(
        agent.declared,
        [
            declared("AGENT", &["claude:2.1.319"]),
            declared("OS", &["minimal"]),
            declared("PROMPT", &[]),
            declared("MODEL", &["opus"]),
            declared("EFFORT", &["high"]),
            declared("MODE", &["auto"]),
            declared("ADD", &["./data"]),
            declared("ENV", &["LOG_LEVEL debug"]),
            declared("SHARE", &["./out", "rw"]),
            declared("WORKDIR", &["~/out"]),
            declared("NETWORK", &["+example.com"]),
        ]
    );
    // Nothing is resolved, so the lockfile is only read.
    assert_eq!(
        fs::read_to_string(dir.join("Agentfile.lock")).unwrap(),
        lock
    );
    let mut names: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["Agentfile", "Agentfile.lock", "data", "out"]);
}

/// The line `ap build` printed for the harness layer.
fn harness_line(out: &str) -> (String, String) {
    layer_lines(out)
        .into_iter()
        .find(|(_, label)| label.starts_with("AGENT "))
        .expect("no harness layer")
}

// spec(Build): A kernel, OS, or harness layer is downloaded once, however many agents use it.
#[test]
fn agents_that_lock_one_harness_share_its_layer() {
    let scratch = Scratch::new("harness-shared");
    let one = scratch.project("one", "AGENT claude\nOS minimal\nSYSTEM One.\n");
    let two = scratch.project("two", "AGENT claude\nOS minimal\nSYSTEM Two.\n");
    let first = scratch.build(&one, &[]);
    assert_eq!(
        harness_line(&first),
        ("built".to_string(), "AGENT claude:0.0.0".to_string())
    );
    let second = scratch.build(&two, &[]);
    assert_eq!(
        harness_line(&second),
        ("hit".to_string(), "AGENT claude:0.0.0".to_string())
    );
    let (one, two) = (scratch.agent("one").layers, scratch.agent("two").layers);
    assert_eq!(one[1], two[1]);
    assert_eq!(one[1].instruction, "AGENT claude:0.0.0");
    // The OS, one harness layer, and each agent's own configuration.
    assert_eq!(scratch.layer_files().len(), 4);
    let image = Layers::new(scratch.store()).get(&one[1].digest).unwrap();
    assert!(holds(&image, std::str::from_utf8(common::HARNESS).unwrap()));
    assert!(holds(&image, "claude"));
}

#[test]
fn a_rebuild_reuses_the_locked_harness() {
    let scratch = Scratch::new("harness-rebuild");
    let dir = scratch.project("notes", SIMPLE);
    fs::write(dir.join("data"), "one").unwrap();
    scratch.build(&dir, &[]);
    let before = scratch.agent("notes").layers;
    // The store has the layer, so the build doesn't need the cached file.
    fs::remove_file(common::cached(
        &scratch.home,
        &common::digest(common::HARNESS),
    ))
    .unwrap();
    let out = scratch.build(&dir, &[]);
    assert_eq!(harness_line(&out).0, "hit", "{out}");
    assert_eq!(scratch.agent("notes").layers, before);
}

#[test]
fn a_cached_harness_with_the_wrong_digest_is_refused() {
    let scratch = Scratch::new("harness-digest");
    let dir = scratch.project("notes", SIMPLE);
    fs::write(dir.join("data"), "one").unwrap();
    let path = common::cached(&scratch.home, &common::digest(common::HARNESS));
    fs::write(&path, "something else\n").unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:1: "), "{message}");
    assert!(
        message.contains(&common::digest(b"something else\n")),
        "{message}"
    );
    assert!(
        message.contains(&common::digest(common::HARNESS)),
        "{message}"
    );
    assert_eq!(scratch.layer_files(), [ap::fetch::os("minimal").sha256]);
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

#[test]
fn a_bad_lockfile_fails() {
    let scratch = Scratch::new("harness-bad-lock");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    for lock in [
        "HARNESS claude 0.0.0\n",
        "HARNESS claude 0.0.0 abc\n",
        "HARNESS cursor 0.0.0 0000000000000000000000000000000000000000000000000000000000000000\n",
        "NOPE x\n",
    ] {
        fs::write(dir.join("Agentfile.lock"), lock).unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{lock}");
        let message = stderr(&output);
        assert!(
            message.starts_with("Agentfile.lock:1: "),
            "{lock}: {message}"
        );
    }
    let sha256 = common::digest(common::HARNESS);
    fs::write(
        dir.join("Agentfile.lock"),
        format!("HARNESS claude 0.0.0 {sha256}\nHARNESS claude 0.0.0 {sha256}\n"),
    )
    .unwrap();
    let message = stderr(&scratch.ap(&dir, &["build"]));
    assert!(message.starts_with("Agentfile.lock:2: "), "{message}");
    assert_eq!(scratch.layer_files(), [ap::fetch::os("minimal").sha256]);
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

/// An agent's bottom layers are its tier's OS image, lowest first, and the
/// lockfile records each one. An Agentfile with no `OS` line gets the
/// `desktop` tier's. A lock that records another tier's image gets the one
/// `ap` pins for this tier.
// spec(OS): `OS` chooses one of three curated operating system images.
// spec(OS): The default is `desktop`.
// spec(Build): A lockfile that records no OS image for the agent's tier, because it is from before `ap` recorded one or because `OS` changed, gets the one that `ap` pins for that tier.
// spec(Build): **Layers.** The agent's lowest layers are those of its tier's OS image.
#[test]
fn each_tier_builds_on_the_layers_of_its_image() {
    let scratch = Scratch::new("os-tiers");
    common::seed_os_layers(&scratch.store());
    for (agentfile, os) in [
        ("AGENT claude\nOS standard\n", Os::Standard),
        ("AGENT claude\nOS desktop\n", Os::Desktop),
        ("AGENT claude\n", Os::Desktop),
        ("AGENT claude\nOS minimal\n", Os::Minimal),
    ] {
        let dir = scratch.project("notes", agentfile);
        let out = scratch.build(&dir, &[]);
        let lines = layer_lines(&out);
        let agent = scratch.agent("notes");
        let images = common::os_images(os);
        assert_eq!(images.len(), ap::lock::OsLayer::of(os).len());
        for (index, image) in images.iter().enumerate() {
            let label = format!("OS {}", image.layer.name());
            assert_eq!(lines[index], ("hit".to_string(), label.clone()), "{out}");
            assert_eq!(Some(&*agent.layers[index].digest), image.own());
            assert_eq!(agent.layers[index].instruction, label);
        }
        assert!(lines[images.len()].1.starts_with("AGENT "), "{out}");
        let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
        let (header, rest) = lock.split_once('\n').unwrap();
        assert_eq!(header, "LOCK 1", "{lock}");
        let (harness, os_lines) = rest.split_once('\n').unwrap();
        assert!(harness.starts_with("HARNESS claude "), "{lock}");
        assert_eq!(os_lines, common::os_lines(os), "{agentfile}");
    }
}

/// The `OS` layers of the agent `name`, each with its digest, lowest first.
fn os_layers(scratch: &Scratch, name: &str) -> Vec<(String, String)> {
    (scratch.agent(name).layers.into_iter())
        .filter(|layer| layer.instruction.starts_with("OS "))
        .map(|layer| (layer.instruction, layer.digest))
        .collect()
}

/// Whatever else an Agentfile says, its agent stands on the OS layers `ap`
/// pins for its tier, and a file it adds over the OS's own goes in a layer
/// of its own.
// spec(OS): The OS images are not customizable.
// spec(OS): Every harness gets the same filesystem, toolchains, and browser.
#[test]
fn every_agent_on_a_tier_stands_on_the_same_os_layers() {
    let scratch = Scratch::new("os-same");
    for (word, os) in [
        ("minimal", Os::Minimal),
        ("standard", Os::Standard),
        ("desktop", Os::Desktop),
    ] {
        // A rebuild frees each layer that no agent uses.
        common::seed_os_layers(&scratch.store());
        let pinned: Vec<(String, String)> = (common::os_images(os).into_iter())
            .map(|image| {
                (
                    format!("OS {}", image.layer.name()),
                    image.own().unwrap().to_string(),
                )
            })
            .collect();
        let stored = |digest: &str| fs::read(scratch.store().join("zstd-layers").join(digest));
        let before: Vec<Vec<u8>> = (pinned.iter())
            .map(|(_, digest)| stored(digest).unwrap())
            .collect();
        let claude = scratch.project(
            "claude",
            &format!("AGENT claude\nOS {word}\nSYSTEM Be careful.\nADD ./chromium /opt/chromium\n"),
        );
        fs::write(claude.join("chromium"), "not Chromium").unwrap();
        let codex = scratch.project(
            "codex",
            &format!("AGENT codex:0.169.0\nOS {word}\nMODEL o3\n"),
        );
        scratch.build(&claude, &[]);
        scratch.build(&codex, &[]);

        assert_eq!(os_layers(&scratch, "claude"), pinned, "{word}");
        assert_eq!(os_layers(&scratch, "codex"), pinned, "{word}");
        let after: Vec<Vec<u8>> = (pinned.iter())
            .map(|(_, digest)| stored(digest).unwrap())
            .collect();
        assert_eq!(after, before, "{word}");
        let added = layer_image(&scratch, "claude", "ADD ./chromium /opt/chromium");
        assert!(holds(&added, "not Chromium"));
    }
}

/// The pinned OS layer is every agent's bottom layer, which a build finds in
/// the store and doesn't download again.
#[test]
fn the_os_layer_is_the_bottom_layer() {
    let scratch = Scratch::new("os-bottom");
    let dir = scratch.project("notes", SIMPLE);
    fs::write(dir.join("data"), "one").unwrap();
    let lines = layer_lines(&scratch.build(&dir, &[]));
    assert_eq!(lines[0], ("hit".to_string(), "OS minimal".to_string()));
    let bottom = &scratch.agent("notes").layers[0];
    assert_eq!(bottom.digest, ap::fetch::os("minimal").sha256);
    assert_eq!(bottom.instruction, "OS minimal");
}

#[test]
fn a_cached_harness_that_is_not_a_file_fails_without_waiting() {
    let scratch = Scratch::new("harness-fifo");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    let path = common::cached(&scratch.home, &common::digest(common::HARNESS));
    fs::remove_file(&path).unwrap();
    let made = Command::new("mkfifo").arg(&path).status().unwrap();
    assert!(made.success());
    let mut child = scratch
        .ap_command(&dir)
        .arg("build")
        .arg(format!(
            "--approve={}",
            scratch.approval(&dir, &[], "").unwrap().display()
        ))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > std::time::Duration::from_secs(10) {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("ap build waited on a FIFO in the download cache");
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(1));
    let mut message = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut message).unwrap();
    assert!(message.contains("isn't a file"), "{message}");
    assert_eq!(scratch.layer_files(), [ap::fetch::os("minimal").sha256]);
}

/// The path under which [`anthropic`] serves Claude Code's releases.
const RELEASES: &str = "/claude-code-releases";

/// The path [`anthropic`] serves Claude Code 2.1.311's binary at.
const CLAUDE_FILE: &str = match Arch::HOST {
    Arch::X86_64 => "/claude-code-releases/2.1.311/linux-x64/claude",
    Arch::Arm64 => "/claude-code-releases/2.1.311/linux-arm64/claude",
};

/// The digest that the publishers in these tests list for each file but the
/// one for this host, which their release has no such file for.
fn other_digest() -> String {
    "1".repeat(64)
}

/// What a lockfile's line records of a release in these tests, whose files
/// for this host have the digests `own`, or `-` for one that it lacks. The
/// release has the same files for the other architecture.
fn listed(own: &str) -> String {
    let other = own.split(' ').map(|file| match file {
        "-" => file.to_string(),
        _ => other_digest(),
    });
    common::per_arch(own, &other.collect::<Vec<_>>().join(" "))
}

/// What a lockfile's line records for this host alone.
fn own(files: &str) -> String {
    format!("{} {files}", Arch::HOST.name())
}

/// What Codex's releases call this host's architecture, and the other one.
const CODEX_ARCHES: [&str; 2] = match Arch::HOST {
    Arch::X86_64 => ["x86_64", "aarch64"],
    Arch::Arm64 => ["aarch64", "x86_64"],
};

/// What the releases of the other harnesses call them.
const ARCHES: [&str; 2] = match Arch::HOST {
    Arch::X86_64 => ["x64", "arm64"],
    Arch::Arm64 => ["arm64", "x64"],
};

/// A Claude Code manifest that gives `sha256` for this host's platform, as
/// Anthropic's does, with a different digest for the platforms around it.
fn manifest(version: &str, sha256: &str) -> Vec<u8> {
    let other = other_digest();
    let [arch, other_arch] = ARCHES;
    format!(
        r#"{{
  "version": "{version}",
  "platforms": {{
    "darwin-x64": {{ "binary": "claude", "checksum": "{other}", "size": 1 }},
    "linux-{arch}": {{
      "binary": "claude",
      "checksum": "{sha256}",
      "size": {}
    }},
    "linux-{other_arch}": {{ "binary": "claude", "checksum": "{other}", "size": 1 }},
    "linux-{arch}-musl": {{ "binary": "claude", "checksum": "{other}", "size": 1 }}
  }}
}}
"#,
        common::HARNESS.len()
    )
    .into_bytes()
}

/// Serves Claude Code 2.1.311 as Anthropic does, as its `stable` channel,
/// with a manifest that gives `sha256` for its file, [`common::HARNESS`].
fn anthropic(sha256: &str) -> common::Server {
    anthropic_with(sha256, vec![common::ok(common::HARNESS)])
}

/// Serves Claude Code as [`anthropic`] does, with `harness` as the replies
/// to the binary's path, in turn.
fn anthropic_with(sha256: &str, harness: Vec<Vec<u8>>) -> common::Server {
    let manifest = manifest("2.1.311", sha256);
    common::Server::start(move |_| {
        let mut routes = vec![
            ("/claude-code-releases/stable", common::ok(b"2.1.311\n")),
            ("/claude-code-releases/latest", common::ok(b"2.1.311\n")),
            (
                "/claude-code-releases/2.1.311/manifest.json",
                common::ok(&manifest),
            ),
        ];
        for reply in harness {
            routes.push((CLAUDE_FILE, reply));
        }
        routes
    })
}

/// A project with no lockfile, and the download cache it builds with.
struct Settling {
    scratch: Scratch,
    dir: PathBuf,
    cache: PathBuf,
    /// The architecture of the guest that it settles for.
    arch: Arch,
}

impl Settling {
    fn new(name: &str, agentfile: &str) -> Settling {
        let scratch = Scratch::new(name);
        let dir = scratch.project("notes", agentfile);
        fs::remove_file(dir.join("Agentfile.lock")).unwrap();
        let cache = scratch.home.join(".cache/ap");
        fs::remove_dir_all(&cache).unwrap();
        Settling {
            scratch,
            dir,
            cache,
            arch: Arch::HOST,
        }
    }

    /// Settles the harness the Agentfile names against `server`, from the
    /// lockfile on disk, as `ap build` does after approval.
    fn settle(&self, server: &common::Server) -> std::io::Result<bool> {
        self.settle_with(server, false, false)
    }

    /// Settles as `ap update` does, once it forgets what it resolves again.
    fn update(&self, server: &common::Server) -> std::io::Result<bool> {
        self.settle_with(server, false, true)
    }

    /// Settles as [`Settling::settle`] does, when the store has the harness
    /// layer if `stored`, and as [`Settling::update`] does if `update`.
    fn settle_with(
        &self,
        server: &common::Server,
        stored: bool,
        update: bool,
    ) -> std::io::Result<bool> {
        let source = fs::read_to_string(self.dir.join("Agentfile")).unwrap();
        let instructions = agentfile::parse(&source).unwrap();
        let settings = agentfile::Settings::read(&instructions).unwrap();
        let agent = settings.agent;
        let path = self.dir.join("Agentfile.lock");
        let mut lock = match fs::read_to_string(&path) {
            Ok(text) => ap::lock::Lock::read(&text).unwrap(),
            Err(_) => ap::lock::Lock::default(),
        };
        if update {
            lock.forget(&agent);
        } else {
            lock.retain_model(agent.harness, settings.model.as_deref());
        }
        ap::lock::settle(
            &path,
            &mut lock,
            &agent,
            &common::trusting_client(),
            &ap::lock::Origins {
                arch: self.arch,
                claude: &server.url(RELEASES),
                codex_api: &server.url(CODEX_API),
                codex: &server.url(CODEX),
                antigravity_api: &server.url(ANTIGRAVITY_API),
                antigravity: &server.url(ANTIGRAVITY),
                opencode_api: &server.url(OPENCODE_API),
                opencode: &server.url(OPENCODE),
            },
            &self.cache,
            |_| stored,
        )
    }

    fn lockfile(&self) -> Option<String> {
        fs::read_to_string(self.dir.join("Agentfile.lock")).ok()
    }

    /// The files in the download cache, by name.
    fn cached(&self) -> Vec<String> {
        let Ok(entries) = fs::read_dir(&self.cache) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn paths(server: &common::Server) -> Vec<String> {
        server.paths.lock().unwrap().clone()
    }
}

// spec(Build): **Lockfile.** `ap build` writes `Agentfile.lock` next to the Agentfile.
// spec(Build): It records the resolved harness version and digest, the OS image digest, the commit for every source, and the digest of every file `ap` downloads.
// spec(AGENT): **Redistribution.** `ap` downloads each proprietary harness from its vendor on your machine during the build, verifies it against the lockfile, and never redistributes it.
// spec(AGENT): | `claude` | Claude Code |
// spec(AGENT): `<version>` is an exact version or a channel the harness publishes, such as `latest` or `stable`.
#[test]
fn claude_stable_resolves_downloads_and_writes_the_lock() {
    let digest = common::digest(common::HARNESS);
    let server = anthropic(&digest);
    let settling = Settling::new("settle-stable", "AGENT claude:stable\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        settling.lockfile().unwrap(),
        format!("LOCK 1\nHARNESS claude 2.1.311 {}\n", listed(&digest))
    );
    assert_eq!(
        Settling::paths(&server),
        [
            "/claude-code-releases/stable",
            "/claude-code-releases/2.1.311/manifest.json",
            CLAUDE_FILE,
        ]
    );
    assert_eq!(settling.cached(), [digest.as_str()]);
    assert_eq!(
        fs::read(settling.cache.join(&digest)).unwrap(),
        common::HARNESS
    );
    // The build takes the harness from the cache, through the lock.
    let out = settling.scratch.build(&settling.dir, &[]);
    assert!(out.contains("built AGENT claude:2.1.311\n"), "{out}");
}

#[test]
fn a_rebuild_reuses_the_lock_and_downloads_nothing() {
    let digest = common::digest(common::HARNESS);
    let server = anthropic(&digest);
    let settling = Settling::new("settle-reuse", "AGENT claude:stable\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    let lock = settling.lockfile().unwrap();
    let requests = server.requests();
    assert!(!settling.settle(&server).unwrap());
    assert_eq!(server.requests(), requests);
    assert_eq!(settling.lockfile().unwrap(), lock);
}

#[test]
fn a_download_with_the_wrong_digest_stores_nothing_and_writes_no_lock() {
    let server = anthropic(&common::digest(b"another file"));
    let settling = Settling::new("settle-digest", "AGENT claude:stable\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains(&common::digest(common::HARNESS)), "{error}");
    assert!(error.contains("claude:2.1.311"), "{error}");
    assert_eq!(settling.lockfile(), None);
    assert!(settling.cached().is_empty(), "{:?}", settling.cached());
}

// spec(Build): When the connection ends before a download is complete, or a server answers with status 618, which GitHub sends for a download link that has expired, `ap` starts the download over from its first URL and its first byte, at most 3 more times.
#[test]
fn a_download_the_server_ends_early_starts_over() {
    let digest = common::digest(common::HARNESS);
    let early = common::ends_early(common::HARNESS);
    let server = anthropic_with(&digest, vec![early, common::ok(common::HARNESS)]);
    let settling = Settling::new("settle-early", "AGENT claude:stable\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        Settling::paths(&server),
        [
            "/claude-code-releases/stable",
            "/claude-code-releases/2.1.311/manifest.json",
            CLAUDE_FILE,
            CLAUDE_FILE,
        ]
    );
    assert_eq!(
        settling.cached(),
        [digest.as_str()],
        "no partial file remains"
    );
    assert_eq!(
        fs::read(settling.cache.join(&digest)).unwrap(),
        common::HARNESS
    );
}

// spec(Build): When the connection ends before a download is complete, or a server answers with status 618, which GitHub sends for a download link that has expired, `ap` starts the download over from its first URL and its first byte, at most 3 more times.
// spec(Build): If the last try fails too, the error is that try's, and says so when the link expired.
#[test]
fn a_download_that_always_ends_early_fails_after_4_tries() {
    let digest = common::digest(common::HARNESS);
    let server = anthropic_with(&digest, vec![common::ends_early(common::HARNESS)]);
    let settling = Settling::new("settle-always-early", "AGENT claude:stable\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert_eq!(
        error,
        "downloading `AGENT claude:2.1.311`: the download ended early"
    );
    let paths = Settling::paths(&server);
    assert_eq!(paths[2..], [CLAUDE_FILE; 4]);
    assert_eq!(settling.lockfile(), None);
    assert!(settling.cached().is_empty(), "{:?}", settling.cached());
}

// spec(AGENT): Without a version, `ap` uses `latest`.
// spec(AGENT): `<version>` is an exact version or a channel the harness publishes, such as `latest` or `stable`.
#[test]
fn claude_without_a_version_resolves_latest() {
    let digest = common::digest(common::HARNESS);
    let server = anthropic(&digest);
    let settling = Settling::new("settle-latest", "AGENT claude\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(Settling::paths(&server)[0], "/claude-code-releases/latest");
    assert_eq!(
        settling.lockfile().unwrap(),
        format!("LOCK 1\nHARNESS claude 2.1.311 {}\n", listed(&digest))
    );
}

// spec(AGENT): `<version>` is an exact version or a channel the harness publishes, such as `latest` or `stable`.
#[test]
fn an_exact_version_resolves_without_a_channel() {
    let digest = common::digest(common::HARNESS);
    let server = anthropic(&digest);
    let settling = Settling::new("settle-exact", "AGENT claude:2.1.311\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        Settling::paths(&server),
        ["/claude-code-releases/2.1.311/manifest.json", CLAUDE_FILE,]
    );
    assert_eq!(
        settling.lockfile().unwrap(),
        format!("LOCK 1\nHARNESS claude 2.1.311 {}\n", listed(&digest))
    );
}

#[test]
fn a_lock_for_another_version_or_harness_resolves_again() {
    let digest = common::digest(common::HARNESS);
    for (name, lock) in [
        ("settle-version", format!("HARNESS claude 2.1.3 {digest}\n")),
        (
            "settle-harness",
            format!("HARNESS codex 2.1.311 {digest}\n"),
        ),
    ] {
        let server = anthropic(&digest);
        let settling = Settling::new(name, "AGENT claude:2.1.311\nOS minimal\n");
        fs::write(settling.dir.join("Agentfile.lock"), lock).unwrap();
        assert!(settling.settle(&server).unwrap(), "{name}");
        assert_eq!(
            settling.lockfile().unwrap(),
            format!("LOCK 1\nHARNESS claude 2.1.311 {}\n", listed(&digest)),
            "{name}"
        );
    }
}

// spec(Run): The harness version changes only through the Agentfile and the lockfile.
#[test]
fn the_harness_version_moves_only_with_the_agentfile_or_the_lockfile() {
    let digest = common::digest(common::HARNESS);
    let settling = Settling::new("settle-moves", "AGENT claude\nOS minimal\n");
    let harness = || common::locked_harness(&settling.lockfile().unwrap()).to_string();
    assert!(settling.settle(&anthropic(&digest)).unwrap());
    let locked = format!("HARNESS claude 2.1.311 {}", listed(&digest));
    assert_eq!(harness(), locked);

    // Anthropic offers a newer version, and the build keeps the locked one.
    const NEWER: &[u8] = b"#!/bin/sh\necho a newer harness\n";
    let newer = common::digest(NEWER);
    let manifests = [manifest("2.1.311", &digest), manifest("2.1.312", &newer)];
    let newer_file: &'static str = CLAUDE_FILE.replace("2.1.311", "2.1.312").leak();
    let server = common::Server::start(move |_| {
        vec![
            ("/claude-code-releases/latest", common::ok(b"2.1.312\n")),
            (
                "/claude-code-releases/2.1.311/manifest.json",
                common::ok(&manifests[0]),
            ),
            (
                "/claude-code-releases/2.1.312/manifest.json",
                common::ok(&manifests[1]),
            ),
            (newer_file, common::ok(NEWER)),
        ]
    });
    assert!(!settling.settle(&server).unwrap());
    assert_eq!(server.requests(), 0);
    let out = settling.scratch.build(&settling.dir, &[]);
    assert!(out.contains("built AGENT claude:2.1.311\n"), "{out}");
    assert_eq!(harness(), locked);

    // `ap update` writes the lockfile again, with the newer version.
    assert!(settling.update(&server).unwrap());
    assert_eq!(
        harness(),
        format!("HARNESS claude 2.1.312 {}", listed(&newer))
    );
    let out = settling.scratch.build(&settling.dir, &[]);
    assert!(out.contains("built AGENT claude:2.1.312\n"), "{out}");

    // So does a change to the `AGENT` line.
    let agentfile = "AGENT claude:2.1.311\nOS minimal\n";
    fs::write(settling.dir.join("Agentfile"), agentfile).unwrap();
    assert!(settling.settle(&server).unwrap());
    assert_eq!(harness(), locked);
    let out = settling.scratch.build(&settling.dir, &[]);
    assert!(out.contains("built AGENT claude:2.1.311\n"), "{out}");
    assert_eq!(
        Settling::paths(&server),
        [
            "/claude-code-releases/latest",
            "/claude-code-releases/2.1.312/manifest.json",
            newer_file,
            "/claude-code-releases/2.1.311/manifest.json",
        ]
    );
}

#[test]
fn a_locked_harness_missing_from_the_cache_is_downloaded_by_its_lock() {
    let digest = common::digest(common::HARNESS);
    // The manifest disagrees with the lock, and the lock wins.
    let server = anthropic(&common::digest(b"another file"));
    let settling = Settling::new("settle-uncached", "AGENT claude:stable\nOS minimal\n");
    let lock = format!("HARNESS claude 2.1.311 {}\n", listed(&digest));
    fs::write(settling.dir.join("Agentfile.lock"), &lock).unwrap();
    assert!(!settling.settle(&server).unwrap());
    assert_eq!(Settling::paths(&server), [CLAUDE_FILE]);
    assert_eq!(settling.cached(), [digest]);
    assert_eq!(settling.lockfile().unwrap(), lock);
}

// spec(Build): A kernel, OS, or harness layer is downloaded once, however many agents use it.
#[test]
fn a_harness_layer_in_the_store_is_not_downloaded_again() {
    let digest = common::digest(common::HARNESS);
    let server = anthropic(&digest);
    let settling = Settling::new("settle-stored", "AGENT claude:stable\nOS minimal\n");
    assert!(settling.settle_with(&server, true, false).unwrap());
    assert_eq!(
        Settling::paths(&server),
        [
            "/claude-code-releases/stable",
            "/claude-code-releases/2.1.311/manifest.json",
        ]
    );
    assert!(settling.cached().is_empty());
    assert_eq!(
        settling.lockfile().unwrap(),
        format!("LOCK 1\nHARNESS claude 2.1.311 {}\n", listed(&digest))
    );
}

#[test]
fn a_cached_file_with_the_wrong_digest_writes_no_lock() {
    let digest = common::digest(common::HARNESS);
    let server = anthropic(&digest);
    let settling = Settling::new("settle-corrupt", "AGENT claude:stable\nOS minimal\n");
    fs::create_dir_all(&settling.cache).unwrap();
    fs::write(settling.cache.join(&digest), "something else\n").unwrap();
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(
        error.contains(&common::digest(b"something else\n")),
        "{error}"
    );
    assert_eq!(settling.lockfile(), None);
    assert_eq!(
        Settling::paths(&server),
        [
            "/claude-code-releases/stable",
            "/claude-code-releases/2.1.311/manifest.json",
        ]
    );
}

#[test]
fn a_channel_anthropic_does_not_publish_fails_and_writes_no_lock() {
    let server = anthropic(&common::digest(common::HARNESS));
    let settling = Settling::new("settle-unknown", "AGENT claude:beta\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains("claude:beta"), "{error}");
    assert!(error.contains("404"), "{error}");
    assert_eq!(settling.lockfile(), None);
    assert!(settling.cached().is_empty());
}

#[test]
fn a_version_that_is_not_one_path_segment_is_refused() {
    let server = anthropic(&common::digest(common::HARNESS));
    let settling = Settling::new("settle-path", "AGENT claude:../stable\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains("isn't a version"), "{error}");
    assert_eq!(server.requests(), 0);
    assert_eq!(settling.lockfile(), None);
}

/// The path under which [`openai`] serves Codex's releases in GitHub's API.
const CODEX_API: &str = "/repos/openai/codex";

/// The path under which [`openai`] serves Codex's files.
const CODEX: &str = "/openai/codex";

/// The path of Codex 0.169.0's file, under [`CODEX`].
const CODEX_FILE: &str = match Arch::HOST {
    Arch::X86_64 => {
        "/openai/codex/releases/download/rust-v0.169.0/codex-x86_64-unknown-linux-musl.zst"
    }
    Arch::Arm64 => {
        "/openai/codex/releases/download/rust-v0.169.0/codex-aarch64-unknown-linux-musl.zst"
    }
};

/// A GitHub release of Codex, as its API sends one, whose Linux asset for
/// this host has the digest `sha256`, with other assets around it.
fn release(tag: &str, sha256: &str) -> Vec<u8> {
    let [arch, other_arch] = CODEX_ARCHES;
    let other = other_digest();
    format!(
        r#"{{"tag_name":"{tag}","name":"0.169.0","body":"Fixes \"codex-{arch}-unknown-linux-musl.zst\"","assets":[
{{"name":"codex-{arch}-unknown-linux-musl.tar.gz","uploader":{{"login":"x"}},"size":1,"digest":"sha256:{other}"}},
{{"name":"codex-{arch}-unknown-linux-musl.zst","uploader":{{"login":"x"}},"size":1,"digest":"sha256:{sha256}"}},
{{"name":"codex-{other_arch}-unknown-linux-musl.zst","uploader":{{"login":"x"}},"size":1,"digest":"sha256:{other}"}}
]}}"#
    )
    .into_bytes()
}

/// `release`, with the asset that `name` gives for each architecture: this
/// host's has the digest `sha256`.
fn with_asset(release: Vec<u8>, name: &str, sha256: &str) -> Vec<u8> {
    let assets: String = [sha256, &other_digest()]
        .iter()
        .zip(CODEX_ARCHES)
        .map(|(digest, arch)| {
            format!(
                r#"{{"name":"{name}-{arch}-unknown-linux-musl.zst","size":1,"digest":"sha256:{digest}"}},"#
            )
        })
        .collect();
    let release = String::from_utf8(release).unwrap();
    release
        .replacen("\"assets\":[\n", &format!("\"assets\":[\n{assets}\n"), 1)
        .into_bytes()
}

/// Serves Codex 0.169.0 as GitHub does, as its latest release, with `file`
/// as its Linux asset for this host and `release` as what the API says of it.
fn openai_with(file: Vec<u8>, release: Vec<u8>) -> common::Server {
    common::Server::start(move |_| {
        vec![
            ("/repos/openai/codex/releases/latest", common::ok(&release)),
            (
                "/repos/openai/codex/releases/tags/rust-v0.169.0",
                common::ok(&release),
            ),
            (CODEX_FILE, common::ok(&file)),
        ]
    })
}

/// Serves Codex 0.169.0 as GitHub does, with [`common::codex_file`] as its
/// Linux asset for this host, which the API gives the digest `sha256`.
fn openai(sha256: &str) -> common::Server {
    openai_with(common::codex_file(), release("rust-v0.169.0", sha256))
}

/// The path of Codex 0.169.0's code-mode host, under [`CODEX`].
const HOST_FILE: &str = match Arch::HOST {
    Arch::X86_64 => {
        "/openai/codex/releases/download/rust-v0.169.0/codex-code-mode-host-x86_64-unknown-linux-musl.zst"
    }
    Arch::Arm64 => {
        "/openai/codex/releases/download/rust-v0.169.0/codex-code-mode-host-aarch64-unknown-linux-musl.zst"
    }
};

/// The code-mode host the tests lock, and the file Codex's release ships
/// it in: one zstd frame.
const HOST: &[u8] = b"#!/bin/sh\necho a code-mode host\n";
fn host_file() -> Vec<u8> {
    store::compress(HOST, 3)
}

/// [`release`], with a code-mode host whose asset has the digest `host`.
fn release_with_host(sha256: &str, host: &str) -> Vec<u8> {
    with_asset(
        release("rust-v0.169.0", sha256),
        "codex-code-mode-host",
        host,
    )
}

/// Serves Codex 0.169.0 as [`openai`] does, with [`host_file`] as its
/// code-mode host, which the API gives the digest `host`.
fn openai_with_host(host: &str) -> common::Server {
    openai_with_companions(host, None)
}

/// The path of Codex 0.169.0's bubblewrap, under [`CODEX`].
const BWRAP_FILE: &str = match Arch::HOST {
    Arch::X86_64 => {
        "/openai/codex/releases/download/rust-v0.169.0/bwrap-x86_64-unknown-linux-musl.zst"
    }
    Arch::Arm64 => {
        "/openai/codex/releases/download/rust-v0.169.0/bwrap-aarch64-unknown-linux-musl.zst"
    }
};

/// The bubblewrap the tests lock, and the file Codex's release ships it in:
/// one zstd frame.
const BWRAP: &[u8] = b"#!/bin/sh\necho a bubblewrap\n";
fn bwrap_file() -> Vec<u8> {
    store::compress(BWRAP, 3)
}

/// Serves Codex 0.169.0 as [`openai_with_host`] does, and if `bwrap` names
/// a digest, with [`bwrap_file`] as its bubblewrap, which the API gives that
/// digest.
fn openai_with_companions(host: &str, bwrap: Option<&str>) -> common::Server {
    let mut release = release_with_host(&common::digest(&common::codex_file()), host);
    if let Some(bwrap) = bwrap {
        release = with_asset(release, "bwrap", bwrap);
    }
    let (file, host, bwrap) = (common::codex_file(), host_file(), bwrap_file());
    common::Server::start(move |_| {
        vec![
            ("/repos/openai/codex/releases/latest", common::ok(&release)),
            (
                "/repos/openai/codex/releases/tags/rust-v0.169.0",
                common::ok(&release),
            ),
            (CODEX_FILE, common::ok(&file)),
            (HOST_FILE, common::ok(&host)),
            (BWRAP_FILE, common::ok(&bwrap)),
        ]
    })
}

// spec(AGENT under Codex): A Codex release that publishes bubblewrap, which Codex's sandbox runs commands in, has it installed where Codex looks for its own, and the lockfile records its digest.
#[test]
fn a_codex_release_with_bubblewrap_locks_downloads_and_installs_it() {
    let digest = common::digest(&common::codex_file());
    let (host, bwrap) = (common::digest(&host_file()), common::digest(&bwrap_file()));
    let server = openai_with_companions(&host, Some(&bwrap));
    let settling = Settling::new("settle-codex-bwrap", "AGENT codex\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        settling.lockfile().unwrap(),
        format!(
            "LOCK 1\nHARNESS codex 0.169.0 {}\n",
            listed(&format!("{digest} {host} {bwrap}"))
        )
    );
    assert_eq!(
        Settling::paths(&server),
        [
            "/repos/openai/codex/releases/latest",
            CODEX_FILE,
            HOST_FILE,
            BWRAP_FILE
        ]
    );
    let out = settling.scratch.build(&settling.dir, &[]);
    assert!(out.contains("built AGENT codex:0.169.0\n"), "{out}");
    let layers = settling.scratch.agent("notes").layers;
    let image = Layers::new(settling.scratch.store())
        .get(&layers[1].digest)
        .unwrap();
    assert!(holds(&image, std::str::from_utf8(BWRAP).unwrap()));
    assert!(holds(&image, "codex-resources"));
    assert!(holds(&image, "bwrap"));
    assert_eq!(
        ap::adapter::codex::BWRAP,
        "/usr/local/bin/codex-resources/bwrap"
    );
}

#[test]
fn bubblewrap_with_the_wrong_digest_is_not_stored_and_writes_no_lock() {
    let host = common::digest(&host_file());
    let server = openai_with_companions(&host, Some(&common::digest(b"another bwrap")));
    let settling = Settling::new("settle-codex-bwrap-digest", "AGENT codex\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains(&common::digest(&bwrap_file())), "{error}");
    assert!(
        error.contains("bubblewrap of `AGENT codex:0.169.0`"),
        "{error}"
    );
    assert_eq!(settling.lockfile(), None);
    let mut cached = [common::digest(&common::codex_file()), host];
    cached.sort();
    assert_eq!(settling.cached(), cached);
}

// spec(AGENT under Codex): A lockfile from before `ap` recorded bubblewrap resolves the Codex version it locks again.
#[test]
fn a_codex_lock_from_before_bubblewrap_resolves_its_version_again_and_gets_it() {
    let digest = common::digest(&common::codex_file());
    let (host, bwrap) = (common::digest(&host_file()), common::digest(&bwrap_file()));
    let server = openai_with_companions(&host, Some(&bwrap));
    let settling = Settling::new("settle-codex-old-bwrap", "AGENT codex\nOS minimal\n");
    let old = format!(
        "HARNESS codex 0.169.0 {}\n",
        own(&format!("{digest} {host}"))
    );
    fs::write(settling.dir.join("Agentfile.lock"), &old).unwrap();
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        settling.lockfile().unwrap(),
        format!(
            "LOCK 1\nHARNESS codex 0.169.0 {}\n",
            listed(&format!("{digest} {host} {bwrap}"))
        )
    );
    assert_eq!(
        Settling::paths(&server)[0],
        "/repos/openai/codex/releases/tags/rust-v0.169.0"
    );
    // A lock whose Codex digest GitHub no longer gives fails, and says
    // what the lock lacks.
    let settling = Settling::new("settle-codex-old-bwrap-digest", "AGENT codex\nOS minimal\n");
    let locked = common::digest(b"another codex");
    let old = format!(
        "HARNESS codex 0.169.0 {}\n",
        own(&format!("{locked} {host}"))
    );
    fs::write(settling.dir.join("Agentfile.lock"), &old).unwrap();
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains(&locked), "{error}");
    assert!(
        error.contains("doesn't record bubblewrap of `AGENT codex:0.169.0`"),
        "{error}"
    );
    assert_eq!(settling.lockfile().unwrap(), old);
    // So does a lock whose code-mode host GitHub now gives another digest,
    // or none.
    for (name, recorded) in [
        (
            "settle-codex-old-bwrap-host",
            common::digest(b"another host"),
        ),
        ("settle-codex-old-bwrap-none", "-".to_string()),
    ] {
        let settling = Settling::new(name, "AGENT codex\nOS minimal\n");
        let old = format!(
            "HARNESS codex 0.169.0 {}\n",
            own(&format!("{digest} {recorded}"))
        );
        fs::write(settling.dir.join("Agentfile.lock"), &old).unwrap();
        let error = settling.settle(&server).unwrap_err().to_string();
        assert!(error.contains("its code-mode host the digest"), "{error}");
        assert!(error.contains(&format!("not the {recorded} ")), "{error}");
        assert_eq!(settling.lockfile().unwrap(), old, "{name}");
        assert!(settling.cached().is_empty(), "{:?}", settling.cached());
    }
}

// spec(AGENT under Codex): A Codex release that publishes a code-mode host, which Codex runs its tools through, has it installed beside Codex, and the lockfile records its digest.
#[test]
fn a_codex_release_with_a_code_mode_host_locks_downloads_and_installs_it() {
    let digest = common::digest(&common::codex_file());
    let host = common::digest(&host_file());
    let server = openai_with_host(&host);
    let settling = Settling::new("settle-codex-host", "AGENT codex\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        settling.lockfile().unwrap(),
        format!(
            "LOCK 1\nHARNESS codex 0.169.0 {}\n",
            listed(&format!("{digest} {host} -"))
        )
    );
    assert_eq!(
        Settling::paths(&server),
        ["/repos/openai/codex/releases/latest", CODEX_FILE, HOST_FILE]
    );
    let mut cached = [digest.clone(), host.clone()];
    cached.sort();
    assert_eq!(settling.cached(), cached);
    let out = settling.scratch.build(&settling.dir, &[]);
    assert!(out.contains("built AGENT codex:0.169.0\n"), "{out}");
    let layers = settling.scratch.agent("notes").layers;
    let image = Layers::new(settling.scratch.store())
        .get(&layers[1].digest)
        .unwrap();
    assert!(holds(&image, std::str::from_utf8(common::HARNESS).unwrap()));
    assert!(holds(&image, std::str::from_utf8(HOST).unwrap()));
    assert!(holds(&image, "codex-code-mode-host"));
    // A rebuild takes both from the cache, and one that lacks the host
    // downloads only the host.
    fs::remove_file(settling.cache.join(&host)).unwrap();
    assert!(!settling.settle(&server).unwrap());
    assert_eq!(Settling::paths(&server)[3..], [HOST_FILE]);
}

#[test]
fn a_code_mode_host_with_the_wrong_digest_is_not_stored_and_writes_no_lock() {
    let wrong = common::digest(b"another host");
    let server = openai_with_host(&wrong);
    let settling = Settling::new("settle-codex-host-digest", "AGENT codex\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains(&common::digest(&host_file())), "{error}");
    assert!(error.contains("code-mode host"), "{error}");
    assert!(error.contains("codex:0.169.0"), "{error}");
    assert_eq!(settling.lockfile(), None);
    assert_eq!(settling.cached(), [common::digest(&common::codex_file())]);
}

#[test]
fn a_build_whose_cached_code_mode_host_has_another_digest_fails() {
    let host = common::digest(&host_file());
    let server = openai_with_host(&host);
    let settling = Settling::new("build-codex-host-digest", "AGENT codex\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    fs::write(
        settling.cache.join(&host),
        store::compress(b"another host", 3),
    )
    .unwrap();
    let output = settling.scratch.ap(&settling.dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:1: "), "{message}");
    assert!(message.contains(&host), "{message}");
    assert!(settling.scratch.agents().list().unwrap().agents.is_empty());
}

// spec(AGENT under Codex): A lockfile from before `ap` recorded the host resolves the Codex version it locks again.
#[test]
fn an_old_codex_lock_resolves_its_version_again_and_gets_the_host() {
    let digest = common::digest(&common::codex_file());
    let host = common::digest(&host_file());
    let server = openai_with_host(&host);
    // `AGENT codex` names the channel, but the lock's own version resolves.
    let settling = Settling::new("settle-codex-old", "AGENT codex\nOS minimal\n");
    let old = format!("HARNESS codex 0.169.0 {}\n", own(&digest));
    fs::write(settling.dir.join("Agentfile.lock"), &old).unwrap();
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        settling.lockfile().unwrap(),
        format!(
            "LOCK 1\nHARNESS codex 0.169.0 {}\n",
            listed(&format!("{digest} {host} -"))
        )
    );
    assert_eq!(
        Settling::paths(&server),
        [
            "/repos/openai/codex/releases/tags/rust-v0.169.0",
            CODEX_FILE,
            HOST_FILE
        ]
    );
    // A lock that records the release publishes no host resolves nothing
    // again.
    let settling = Settling::new("settle-codex-none", "AGENT codex\nOS minimal\n");
    let none = format!(
        "HARNESS codex 0.169.0 {}\n",
        listed(&format!("{digest} - -"))
    );
    fs::write(settling.dir.join("Agentfile.lock"), &none).unwrap();
    let requests = server.requests();
    assert!(!settling.settle(&server).unwrap());
    assert_eq!(server.requests(), requests + 1);
    assert_eq!(Settling::paths(&server).last().unwrap(), CODEX_FILE);
    assert_eq!(settling.lockfile().unwrap(), none);
}

#[test]
fn an_old_codex_lock_whose_digest_github_no_longer_gives_fails() {
    let server = openai_with_host(&common::digest(&host_file()));
    let settling = Settling::new("settle-codex-old-digest", "AGENT codex\nOS minimal\n");
    let locked = common::digest(b"another codex");
    let old = format!("HARNESS codex 0.169.0 {}\n", own(&locked));
    fs::write(settling.dir.join("Agentfile.lock"), &old).unwrap();
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains(&locked), "{error}");
    assert!(
        error.contains("code-mode host of `AGENT codex:0.169.0`"),
        "{error}"
    );
    assert_eq!(
        Settling::paths(&server),
        ["/repos/openai/codex/releases/tags/rust-v0.169.0"]
    );
    assert_eq!(settling.lockfile().unwrap(), old);
    assert!(settling.cached().is_empty(), "{:?}", settling.cached());
}

#[test]
fn a_code_mode_host_asset_without_a_digest_writes_no_lock() {
    let digest = common::digest(&common::codex_file());
    let release = String::from_utf8(release_with_host(&digest, "00ff")).unwrap();
    let release = release.replace(",\"digest\":\"sha256:00ff\"", "");
    let server = openai_with(common::codex_file(), release.into_bytes());
    let settling = Settling::new("settle-codex-host-none", "AGENT codex\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains("codex-code-mode-host"), "{error}");
    assert_eq!(server.requests(), 1);
    assert_eq!(settling.lockfile(), None);
}

/// A `HARNESS` line's digests are each architecture's, after its name, and
/// one with no name is x86_64's, from a lockfile that held no other.
#[test]
fn a_lock_reads_and_writes_the_harness_for_each_architecture() {
    let [a, b, c] = ["a", "b", "c"].map(|letter| letter.repeat(64));
    let digest = |digest: &str| Recorded::Digest(digest.to_string());
    let codex = |program, code_mode_host, bwrap| Files {
        program,
        code_mode_host,
        bwrap,
    };
    let other = |program| codex(program, Recorded::Unpublished, Recorded::Unpublished);
    let (none, unsaid) = (Recorded::Unpublished, Recorded::Unrecorded);
    let absent = codex(unsaid.clone(), unsaid.clone(), unsaid.clone());
    for (line, x86_64, arm64, written) in [
        (
            format!("codex 1.2.3 arm64 {b} - {c} x86_64 {a} {b} {c}"),
            codex(digest(&a), digest(&b), digest(&c)),
            codex(digest(&b), none.clone(), digest(&c)),
            format!("codex 1.2.3 x86_64 {a} {b} {c} arm64 {b} - {c}"),
        ),
        (
            format!("codex 1.2.3 {a} {b}"),
            codex(digest(&a), digest(&b), unsaid.clone()),
            absent.clone(),
            format!("codex 1.2.3 x86_64 {a} {b}"),
        ),
        (
            format!("codex 1.2.3 {a} arm64 -"),
            codex(digest(&a), unsaid.clone(), unsaid.clone()),
            codex(none.clone(), unsaid.clone(), unsaid.clone()),
            format!("codex 1.2.3 x86_64 {a} arm64 -"),
        ),
        (
            format!("claude 1.2.3 arm64 {b}"),
            absent.clone(),
            other(digest(&b)),
            format!("claude 1.2.3 arm64 {b}"),
        ),
        (
            format!("claude 1.2.3 {a}"),
            other(digest(&a)),
            absent.clone(),
            format!("claude 1.2.3 x86_64 {a}"),
        ),
        (
            format!("claude 1.2.3 x86_64 - arm64 {b}"),
            other(none.clone()),
            other(digest(&b)),
            format!("claude 1.2.3 x86_64 - arm64 {b}"),
        ),
    ] {
        let lock = ap::lock::Lock::read(&format!("HARNESS {line}\n")).unwrap();
        let files = &lock.harness.as_ref().unwrap().files;
        assert_eq!((&files.x86_64, &files.arm64), (&x86_64, &arm64), "{line}");
        assert_eq!(lock.text(), format!("LOCK 1\nHARNESS {written}\n"));
    }
    for bad in [
        "claude 1.2.3".to_string(),
        "claude 1.2.3 -".to_string(),
        "claude 1.2.3 x86_64".to_string(),
        "claude 1.2.3 x86_64 - arm64 -".to_string(),
        "codex 1.2.3 x86_64 - - -".to_string(),
        format!("claude 1.2.3 x86_64 {a} arm64"),
        format!("claude 1.2.3 x86_64 arm64 {a}"),
        format!("claude 1.2.3 x86_64 {a} x86_64 {a}"),
        format!("claude 1.2.3 {a} x86_64 {a}"),
        format!("claude 1.2.3 riscv64 {a}"),
        format!("claude 1.2.3 {a} {b}"),
        format!("claude 1.2.3 {a} -"),
        format!("claude 1.2.3 x86_64 {a} arm64 {b} -"),
        format!("codex 1.2.3 {a} 00ff"),
        format!("codex 1.2.3 {a} {b} 00ff"),
        format!("codex 1.2.3 {a} {b} {c} {c}"),
        format!("codex 1.2.3 x86_64 {a} arm64 {a} {b} {c} {c}"),
    ] {
        let error = ap::lock::Lock::read(&format!("HARNESS {bad}\n")).unwrap_err();
        assert_eq!(error.line, 1, "{bad}");
    }
}

// spec(Build): **Lockfile.** `ap build` writes `Agentfile.lock` next to the Agentfile.
// spec(Build): It records the resolved harness version and digest, the OS image digest, the commit for every source, and the digest of every file `ap` downloads.
// spec(AGENT): | `codex` | OpenAI Codex CLI |
// spec(AGENT): Open-source harnesses, such as Codex, ship inside images as-is.
// spec(Build): Apart from the harness's own program, a file that a release publishes for neither architecture, such as bubblewrap in an older Codex release, needs no digest.
#[test]
fn codex_latest_resolves_downloads_and_writes_the_lock() {
    let file = common::codex_file();
    let digest = common::digest(&file);
    let server = openai(&digest);
    let settling = Settling::new("settle-codex", "AGENT codex:latest\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        settling.lockfile().unwrap(),
        format!(
            "LOCK 1\nHARNESS codex 0.169.0 {}\n",
            listed(&format!("{digest} - -"))
        )
    );
    assert_eq!(
        Settling::paths(&server),
        ["/repos/openai/codex/releases/latest", CODEX_FILE]
    );
    assert_eq!(settling.cached(), [digest.as_str()]);
    assert_eq!(fs::read(settling.cache.join(&digest)).unwrap(), file);
    // The build takes the file from the cache, through the lock, and puts
    // the binary it holds where the adapter starts it.
    let out = settling.scratch.build(&settling.dir, &[]);
    assert!(out.contains("built AGENT codex:0.169.0\n"), "{out}");
    let layer = layer_image(&settling.scratch, "notes", "AGENT codex:0.169.0");
    let (entries, _) = common::erofs::read_image(&layer);
    assert_eq!(
        entries.get("/usr/local/bin/codex"),
        Some(&common::erofs::Entry::File(0o755, common::HARNESS.to_vec()))
    );
}

// spec(AGENT): Without a version, `ap` uses `latest`.
#[test]
fn codex_without_a_version_resolves_latest() {
    let digest = common::digest(&common::codex_file());
    let server = openai(&digest);
    let settling = Settling::new("settle-codex-bare", "AGENT codex\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        Settling::paths(&server)[0],
        "/repos/openai/codex/releases/latest"
    );
    assert_eq!(
        settling.lockfile().unwrap(),
        format!(
            "LOCK 1\nHARNESS codex 0.169.0 {}\n",
            listed(&format!("{digest} - -"))
        )
    );
}

#[test]
fn a_codex_rebuild_reuses_the_lock_and_downloads_nothing() {
    let server = openai(&common::digest(&common::codex_file()));
    let settling = Settling::new("settle-codex-reuse", "AGENT codex:latest\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    let lock = settling.lockfile().unwrap();
    let requests = server.requests();
    assert!(!settling.settle(&server).unwrap());
    assert_eq!(server.requests(), requests);
    assert_eq!(settling.lockfile().unwrap(), lock);
}

// spec(Build): A kernel, OS, or harness layer is downloaded once, however many agents use it.
#[test]
fn a_codex_file_in_the_cache_or_store_is_not_downloaded_again() {
    let digest = common::digest(&common::codex_file());
    let server = openai(&digest);
    let first = Settling::new("settle-codex-once", "AGENT codex:latest\nOS minimal\n");
    assert!(first.settle(&server).unwrap());
    // A second project resolves the same release, and the cache has its file.
    let second = first
        .scratch
        .project("two", "AGENT codex:latest\nOS minimal\n");
    fs::remove_file(second.join("Agentfile.lock")).unwrap();
    let path = second.join("Agentfile.lock");
    let source = fs::read_to_string(second.join("Agentfile")).unwrap();
    let instructions = agentfile::parse(&source).unwrap();
    let agent = agentfile::Settings::read(&instructions).unwrap().agent;
    let origins = ap::lock::Origins {
        arch: Arch::HOST,
        claude: &server.url(RELEASES),
        codex_api: &server.url(CODEX_API),
        codex: &server.url(CODEX),
        antigravity_api: &server.url(ANTIGRAVITY_API),
        antigravity: &server.url(ANTIGRAVITY),
        opencode_api: &server.url(OPENCODE_API),
        opencode: &server.url(OPENCODE),
    };
    let mut lock = ap::lock::Lock::default();
    let client = common::trusting_client();
    assert!(
        ap::lock::settle(
            &path,
            &mut lock,
            &agent,
            &client,
            &origins,
            &first.cache,
            |_| false
        )
        .unwrap()
    );
    // And one whose store has the harness layer needs no cached file.
    let third = Settling::new("settle-codex-stored", "AGENT codex:latest\nOS minimal\n");
    assert!(third.settle_with(&server, true, false).unwrap());
    assert!(third.cached().is_empty());
    assert_eq!(
        Settling::paths(&server),
        [
            "/repos/openai/codex/releases/latest",
            CODEX_FILE,
            "/repos/openai/codex/releases/latest",
            "/repos/openai/codex/releases/latest",
        ]
    );
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        format!(
            "LOCK 1\nHARNESS codex 0.169.0 {}\n",
            listed(&format!("{digest} - -"))
        )
    );
}

#[test]
fn a_codex_download_with_the_wrong_digest_stores_nothing_and_writes_no_lock() {
    let server = openai(&common::digest(b"another file"));
    let settling = Settling::new("settle-codex-digest", "AGENT codex:latest\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(
        error.contains(&common::digest(&common::codex_file())),
        "{error}"
    );
    assert!(error.contains("codex:0.169.0"), "{error}");
    assert_eq!(settling.lockfile(), None);
    assert!(settling.cached().is_empty(), "{:?}", settling.cached());
}

#[test]
fn a_codex_download_that_does_not_match_the_lock_stores_nothing() {
    let server = openai_with(b"another file".to_vec(), Vec::new());
    let settling = Settling::new("settle-codex-locked", "AGENT codex:latest\nOS minimal\n");
    let digest = common::digest(&common::codex_file());
    let lock = format!(
        "HARNESS codex 0.169.0 {}\n",
        listed(&format!("{digest} - -"))
    );
    fs::write(settling.dir.join("Agentfile.lock"), &lock).unwrap();
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains(&common::digest(b"another file")), "{error}");
    assert!(error.contains("codex:0.169.0"), "{error}");
    assert_eq!(Settling::paths(&server), [CODEX_FILE]);
    assert_eq!(settling.lockfile().unwrap(), lock);
    assert!(settling.cached().is_empty(), "{:?}", settling.cached());
}

#[test]
fn a_codex_download_that_fails_stores_nothing_and_writes_no_lock() {
    let digest = common::digest(&common::codex_file());
    let release = release("rust-v0.169.0", &digest);
    let server = common::Server::start(move |_| {
        vec![("/repos/openai/codex/releases/latest", common::ok(&release))]
    });
    let settling = Settling::new("settle-codex-404", "AGENT codex:latest\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains("codex:0.169.0"), "{error}");
    assert!(error.contains("404"), "{error}");
    assert_eq!(settling.lockfile(), None);
    assert!(settling.cached().is_empty(), "{:?}", settling.cached());
}

#[test]
fn an_exact_codex_version_resolves_its_own_release() {
    let digest = common::digest(&common::codex_file());
    let server = openai(&digest);
    let settling = Settling::new("settle-codex-exact", "AGENT codex:0.169.0\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        Settling::paths(&server),
        [
            "/repos/openai/codex/releases/tags/rust-v0.169.0",
            CODEX_FILE
        ]
    );
    assert_eq!(
        settling.lockfile().unwrap(),
        format!(
            "LOCK 1\nHARNESS codex 0.169.0 {}\n",
            listed(&format!("{digest} - -"))
        )
    );
}

const ANTIGRAVITY_API: &str = "/repos/google-antigravity/antigravity-cli";
const ANTIGRAVITY: &str = "/google-antigravity/antigravity-cli";
const ANTIGRAVITY_FILE: &str = match Arch::HOST {
    Arch::X86_64 => {
        "/google-antigravity/antigravity-cli/releases/download/1.5.30/agy_cli_linux_x64.tar.gz"
    }
    Arch::Arm64 => {
        "/google-antigravity/antigravity-cli/releases/download/1.5.30/agy_cli_linux_arm64.tar.gz"
    }
};

/// Builds a real `.tar.gz` archive via `tar` (the reference oracle) holding
/// `entries`, each `(relative_path, content)`, keeping all scratch files
/// inside `CARGO_TARGET_TMPDIR`.
fn oracle_targz(name: &str, entries: &[(&str, &[u8])], extra_args: &[&str]) -> Vec<u8> {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("ap-targz-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let src = dir.join("src");
    fs::create_dir_all(&src).unwrap();
    let mut names = Vec::new();
    for (path, content) in entries {
        let full = src.join(path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&full, content).unwrap();
        names.push(*path);
    }
    let out = dir.join("archive.tar.gz");
    let status = Command::new("tar")
        .args(extra_args)
        .arg("-czf")
        .arg(&out)
        .arg("-C")
        .arg(&src)
        .args(&names)
        .status()
        .unwrap();
    assert!(status.success(), "tar failed: {status}");
    let bytes = fs::read(&out).unwrap();
    let _ = fs::remove_dir_all(&dir);
    bytes
}

/// Serves the GitHub release tagged `tag`, at the paths `latest` and `exact`,
/// and its Linux file for this host, `archive`, at `file`. The release lists
/// `sha256` as that file's digest, after a musl file with another, and before
/// the other architecture's.
fn one_release(
    [latest, exact, file]: [&'static str; 3],
    tag: &str,
    archive: &[u8],
    sha256: &str,
) -> common::Server {
    let name = file.rsplit('/').next().unwrap();
    let musl = name.replace(".tar.gz", "_musl.tar.gz");
    let [arch, other_arch] = ARCHES;
    let other_name = name.replace(arch, other_arch);
    let other = other_digest();
    let release = format!(
        r#"{{"tag_name":"{tag}","assets":[
  {{"name":"{musl}","digest":"sha256:{other}"}},
  {{"name":"{name}","digest":"sha256:{sha256}"}},
  {{"name":"{other_name}","digest":"sha256:{other}"}}
]}}"#
    );
    let (release, archive) = (common::ok(release.as_bytes()), common::ok(archive));
    common::Server::start(move |_| {
        vec![
            (latest, release.clone()),
            (exact, release.clone()),
            (file, archive.clone()),
        ]
    })
}

fn google_antigravity(archive: &[u8], sha256: &str) -> common::Server {
    let paths = [
        "/repos/google-antigravity/antigravity-cli/releases/latest",
        "/repos/google-antigravity/antigravity-cli/releases/tags/1.5.30",
        ANTIGRAVITY_FILE,
    ];
    one_release(paths, "1.5.30", archive, sha256)
}

// spec(AGENT): | `antigravity` | Google Antigravity CLI |
// spec(AGENT under Antigravity): The only channel for `antigravity` is `latest`.
#[test]
fn antigravity_resolves_downloads_locks_and_unpacks_from_oracle_targz() {
    let archive = oracle_targz("ok", &[("antigravity", common::HARNESS)], &[]);
    let digest = common::digest(&archive);
    let server = google_antigravity(&archive, &digest);
    let settling = Settling::new("settle-agy-latest", "AGENT antigravity\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        settling.lockfile().unwrap(),
        format!("LOCK 1\nHARNESS antigravity 1.5.30 {}\n", listed(&digest))
    );
    assert_eq!(
        Settling::paths(&server),
        [
            "/repos/google-antigravity/antigravity-cli/releases/latest",
            ANTIGRAVITY_FILE,
        ]
    );
    assert_eq!(settling.cached(), [digest.as_str()]);
    // The build unpacks `antigravity` from the `.tar.gz` into `/usr/local/bin/agy`.
    let out = settling.scratch.build(&settling.dir, &[]);
    assert!(out.contains("built AGENT antigravity:1.5.30\n"), "{out}");
    let layer = layer_image(&settling.scratch, "notes", "AGENT antigravity:1.5.30");
    let (entries, _) = common::erofs::read_image(&layer);
    assert_eq!(
        entries.get("/usr/local/bin/agy"),
        Some(&common::erofs::Entry::File(0o755, common::HARNESS.to_vec()))
    );
    // Exact version resolves its tag directly.
    let exact = Settling::new("settle-agy-exact", "AGENT antigravity:1.5.30\nOS minimal\n");
    let server = google_antigravity(&archive, &digest);
    assert!(exact.settle(&server).unwrap());
    assert_eq!(
        Settling::paths(&server),
        [
            "/repos/google-antigravity/antigravity-cli/releases/tags/1.5.30",
            ANTIGRAVITY_FILE,
        ]
    );
    // Any channel other than `latest` is refused before contacting GitHub.
    let server = common::Server::start(|_| Vec::new());
    let stable = Settling::new(
        "settle-agy-stable",
        "AGENT antigravity:stable\nOS minimal\n",
    );
    let error = stable.settle(&server).unwrap_err().to_string();
    assert!(error.contains("`latest`"), "{error}");
    assert_eq!(server.requests(), 0);
}

const OPENCODE_API: &str = "/repos/anomalyco/opencode";
const OPENCODE: &str = "/anomalyco/opencode";
const OPENCODE_LATEST: &str = "/repos/anomalyco/opencode/releases/latest";
const OPENCODE_TAG: &str = "/repos/anomalyco/opencode/releases/tags/v2.5.1";
const OPENCODE_FILE: &str = match Arch::HOST {
    Arch::X86_64 => "/anomalyco/opencode/releases/download/v2.5.1/opencode-linux-x64.tar.gz",
    Arch::Arm64 => "/anomalyco/opencode/releases/download/v2.5.1/opencode-linux-arm64.tar.gz",
};

/// Serves OpenCode 2.5.1, whose Linux file for this host is `archive`, and whose
/// release lists `sha256` as its digest.
fn opencode_releases(archive: &[u8], sha256: &str) -> common::Server {
    let paths = [OPENCODE_LATEST, OPENCODE_TAG, OPENCODE_FILE];
    one_release(paths, "v2.5.1", archive, sha256)
}

// spec(AGENT): | `opencode` | OpenCode |
// spec(AGENT under OpenCode): OpenCode publishes one channel, `latest`.
// spec(AGENT under OpenCode): OpenCode is open source, under the MIT license, so it ships inside images as-is.
#[test]
fn opencode_resolves_downloads_locks_and_ships_as_it_is() {
    let archive = oracle_targz("opencode", &[("opencode", common::HARNESS)], &[]);
    let digest = common::digest(&archive);
    for (name, agent, release) in [
        ("latest", "opencode", OPENCODE_LATEST),
        ("exact", "opencode:2.5.1", OPENCODE_TAG),
    ] {
        let server = opencode_releases(&archive, &digest);
        let settling = Settling::new(
            &format!("settle-opencode-{name}"),
            &format!("AGENT {agent}\nOS minimal\nPOLICY -stranger\n"),
        );
        assert!(settling.settle(&server).unwrap());
        assert_eq!(
            settling.lockfile().unwrap(),
            format!("LOCK 1\nHARNESS opencode 2.5.1 {}\n", listed(&digest))
        );
        assert_eq!(Settling::paths(&server), [release, OPENCODE_FILE]);
        assert_eq!(settling.cached(), [digest.as_str()]);
        let out = settling.scratch.build(&settling.dir, &[]);
        assert!(out.contains("built AGENT opencode:2.5.1\n"), "{out}");
        let layer = layer_image(&settling.scratch, "notes", "AGENT opencode:2.5.1");
        let (entries, _) = common::erofs::read_image(&layer);
        assert_eq!(
            entries.get("/usr/local/bin/opencode"),
            Some(&common::erofs::Entry::File(0o755, common::HARNESS.to_vec()))
        );
    }
    // Any channel but `latest` is refused before contacting GitHub.
    let server = common::Server::start(|_| Vec::new());
    let stable = Settling::new("settle-opencode-stable", "AGENT opencode:stable\n");
    let error = stable.settle(&server).unwrap_err().to_string();
    assert!(
        error.contains("OpenCode publishes no channel but `latest`"),
        "{error}"
    );
    assert_eq!(server.requests(), 0);
}

#[test]
fn an_opencode_file_without_the_digest_its_release_lists_is_not_stored() {
    let listed = common::digest(b"another file");
    let server = opencode_releases(b"not that file", &listed);
    let settling = Settling::new("settle-opencode-digest", "AGENT opencode\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains(&listed), "{error}");
    assert!(error.contains("opencode:2.5.1"), "{error}");
    assert_eq!(settling.lockfile(), None);
    assert!(settling.cached().is_empty(), "{:?}", settling.cached());
}

// spec(MODEL under OpenCode): A `MODEL` with no `/`, or with nothing before its first `/`, or between that `/` and a `#` or the end, is a build error under OpenCode, and the error names the line.
// spec(EFFORT under OpenCode): A variant belongs to a model, so `EFFORT` with no `MODEL` is a build error under OpenCode, and the error says that `EFFORT` needs `MODEL`.
// spec(EFFORT under OpenCode): `EFFORT` with a `MODEL` that already names a variant, after a `#`, is a build error under OpenCode too, and the error names both lines.
// spec(AUTH under OpenCode): Under OpenCode, `AUTH key` with no `MODEL` is a build error, and the error says that `AUTH key` needs `MODEL` to know the provider.
// spec(AUTH under OpenCode): Under OpenCode, `AUTH key` with a provider outside the table is a build error.
// spec(AUTH under OpenCode): The error says to write a `SECRET` line for the provider's key, bound to its host, and a `NETWORK` rule for that host, in its place.
// spec(PERSIST under OpenCode): Under OpenCode, `PERSIST sessions` or `PERSIST home` without `AUTH login` is a build error, and the error says to add `AUTH login`.
#[test]
fn a_line_that_opencode_cant_take_fails_the_build_on_it() {
    let scratch = Scratch::new("opencode-model-errors");
    for (name, lines, expected) in [
        (
            "model",
            "MODEL opus",
            "Agentfile:3: OpenCode's `MODEL` is `<provider>/<model>`, such as `anthropic/claude-haiku-5-5`, with an optional `#<variant>` after it, but found `opus`\n",
        ),
        (
            "model-with-key",
            "MODEL opus\nAUTH key",
            "Agentfile:3: OpenCode's `MODEL` is `<provider>/<model>`, such as `anthropic/claude-haiku-5-5`, with an optional `#<variant>` after it, but found `opus`\n",
        ),
        (
            "effort",
            "EFFORT high",
            "Agentfile:3: `EFFORT` needs `MODEL` under OpenCode, because an effort is a variant of one model\n",
        ),
        (
            "variant",
            "MODEL anthropic/claude-haiku-5-5#low\nEFFORT high",
            "Agentfile:4: `MODEL` on line 3 already names the variant `low`, so `EFFORT` can't set one. Remove one of them\n",
        ),
        (
            "no-model",
            "AUTH key",
            "Agentfile:3: `AUTH key` needs `MODEL` under OpenCode, to know the provider whose key it reads\n",
        ),
        (
            "unknown-provider",
            "MODEL google/gemini-4-flash\nAUTH key",
            "Agentfile:4: `AUTH key` doesn't know the key of `google`, the provider that `MODEL` on line 3 names. In its place, write a `SECRET` line for that key, bound to the provider's host, and a `NETWORK` rule for that host, such as `SECRET <name> @<host>` and `NETWORK +<host>`\n",
        ),
        (
            "sessions",
            "PERSIST sessions",
            "Agentfile:3: `PERSIST sessions` needs `AUTH login` under OpenCode, because OpenCode keeps its history and its sign-in in one database. Add `AUTH login`\n",
        ),
        (
            "home-with-key",
            "MODEL anthropic/claude-haiku-5-5\nAUTH key\nPERSIST home",
            "Agentfile:5: `PERSIST home` needs `AUTH login` under OpenCode, because OpenCode keeps its history and its sign-in in one database. Add `AUTH login`\n",
        ),
    ] {
        let agentfile = format!("AGENT opencode:2.5.1\nOS minimal\n{lines}\n");
        let dir = scratch.project(name, &agentfile);
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(stderr(&output), expected);
    }
}

// spec(EFFORT under OpenCode): OpenCode takes every level as the name of a variant, so no level is a build warning under OpenCode.
// spec(Guest environment): | `~/.claude`, `~/.codex`, `~/.gemini`, `~/.config/opencode`, `/etc/opencode`, `~/.agents/skills` | Harness configuration generated by the adapter |
#[test]
fn opencode_builds_with_system_and_each_effort_and_warns_about_none() {
    let archive = oracle_targz("opencode-efforts", &[("opencode", common::HARNESS)], &[]);
    let digest = common::digest(&archive);
    for level in ["low", "medium", "high", "xhigh", "max"] {
        let settling = Settling::new(
            &format!("opencode-effort-{level}"),
            &format!(
                "AGENT opencode:2.5.1\nOS minimal\nSYSTEM \"Be careful.\"\n\
                 MODEL anthropic/claude-haiku-5-5\nEFFORT {level}\n"
            ),
        );
        let server = opencode_releases(&archive, &digest);
        assert!(settling.settle(&server).unwrap());
        let output = settling.scratch.ap(&settling.dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert!(!stderr(&output).contains("warning"), "{output:?}");
        let layer = layer_image(&settling.scratch, "notes", "harness configuration");
        let (entries, _) = common::erofs::read_image(&layer);
        assert_eq!(
            entries.get("/home/agent/.config/opencode/AGENTS.md"),
            Some(&common::erofs::Entry::File(
                0o644,
                b"Be careful.\n".to_vec()
            ))
        );
        // A run writes the adapter's file here, at every start.
        assert!(entries.contains_key("/etc/opencode"), "{entries:?}");
    }
}

/// A release of a harness, and what its publisher publishes in it for Linux.
struct Released {
    harness: &'static str,
    version: &'static str,
    /// Where the publisher lists the files of the version, and their digests.
    listing: &'static str,
    /// Where it has each file that a guest of the architecture is installed
    /// from, in the order of the lockfile.
    x86_64: &'static [&'static str],
    arm64: &'static [&'static str],
}

const RELEASED: [Released; 4] = [
    Released {
        harness: "claude",
        version: "2.1.311",
        listing: "/claude-code-releases/2.1.311/manifest.json",
        x86_64: &["/claude-code-releases/2.1.311/linux-x64/claude"],
        arm64: &["/claude-code-releases/2.1.311/linux-arm64/claude"],
    },
    Released {
        harness: "codex",
        version: "0.169.0",
        listing: "/repos/openai/codex/releases/tags/rust-v0.169.0",
        x86_64: &[
            "/openai/codex/releases/download/rust-v0.169.0/codex-x86_64-unknown-linux-musl.zst",
            "/openai/codex/releases/download/rust-v0.169.0/codex-code-mode-host-x86_64-unknown-linux-musl.zst",
            "/openai/codex/releases/download/rust-v0.169.0/bwrap-x86_64-unknown-linux-musl.zst",
        ],
        arm64: &[
            "/openai/codex/releases/download/rust-v0.169.0/codex-aarch64-unknown-linux-musl.zst",
            "/openai/codex/releases/download/rust-v0.169.0/codex-code-mode-host-aarch64-unknown-linux-musl.zst",
            "/openai/codex/releases/download/rust-v0.169.0/bwrap-aarch64-unknown-linux-musl.zst",
        ],
    },
    Released {
        harness: "antigravity",
        version: "1.5.30",
        listing: "/repos/google-antigravity/antigravity-cli/releases/tags/1.5.30",
        x86_64: &[
            "/google-antigravity/antigravity-cli/releases/download/1.5.30/agy_cli_linux_x64.tar.gz",
        ],
        arm64: &[
            "/google-antigravity/antigravity-cli/releases/download/1.5.30/agy_cli_linux_arm64.tar.gz",
        ],
    },
    Released {
        harness: "opencode",
        version: "2.5.1",
        listing: "/repos/anomalyco/opencode/releases/tags/v2.5.1",
        x86_64: &["/anomalyco/opencode/releases/download/v2.5.1/opencode-linux-x64.tar.gz"],
        arm64: &["/anomalyco/opencode/releases/download/v2.5.1/opencode-linux-arm64.tar.gz"],
    },
];

impl Released {
    fn files(&self, arch: Arch) -> &'static [&'static str] {
        match arch {
            Arch::X86_64 => self.x86_64,
            Arch::Arm64 => self.arm64,
        }
    }

    /// The digest of the file at `path`, which holds its own path.
    fn digest(path: &str) -> String {
        common::digest(path.as_bytes())
    }

    /// Serves the release as its publisher does, without the file at `lacks`.
    fn serve(&self, lacks: Option<&str>) -> common::Server {
        self.serve_listing(lacks, None)
    }

    /// Serves the release as [`Released::serve`] does, and lists the file at
    /// `bare` with no digest.
    fn serve_listing(&self, lacks: Option<&str>, bare: Option<&str>) -> common::Server {
        let files: Vec<&'static str> = (self.x86_64.iter().chain(self.arm64).copied())
            .filter(|path| Some(*path) != lacks)
            .collect();
        let entries = files.iter().map(|path| {
            let digest = match bare == Some(*path) {
                true => String::new(),
                false => Released::digest(path),
            };
            let mut names = path.rsplit('/');
            let name = names.next().unwrap();
            match self.harness {
                "claude" => format!(r#""{}": {{"checksum": "{digest}"}}"#, names.next().unwrap()),
                _ => format!(r#"{{"name": "{name}", "digest": "sha256:{digest}"}}"#),
            }
        });
        let entries = entries.collect::<Vec<_>>().join(", ");
        let tag = self.listing.rsplit('/').next().unwrap();
        let listed = match self.harness {
            "claude" => format!(r#"{{"platforms": {{{entries}}}}}"#),
            _ => format!(r#"{{"tag_name": "{tag}", "assets": [{entries}]}}"#),
        };
        let listing = (self.listing, common::ok(listed.as_bytes()));
        common::Server::start(move |_| {
            let files = files
                .iter()
                .map(|path| (*path, common::ok(path.as_bytes())));
            std::iter::once(listing).chain(files).collect()
        })
    }

    /// What the lockfile records of the release for `arch`, which `lacks` a
    /// file.
    fn recorded(&self, arch: Arch, lacks: Option<&str>) -> String {
        let files = self.files(arch).iter().map(|path| match lacks {
            Some(lacked) if lacked == *path => "-".to_string(),
            _ => Released::digest(path),
        });
        format!("{} {}", arch.name(), files.collect::<Vec<_>>().join(" "))
    }

    /// The lockfile that records `fields` of the release.
    fn lock(&self, fields: &str) -> String {
        format!(
            "LOCK 1\nHARNESS {} {} {fields}\n",
            self.harness, self.version
        )
    }

    /// The lockfile that records the release for both architectures, which
    /// `lacks` a file.
    fn whole(&self, lacks: Option<&str>) -> String {
        self.lock(&Arch::ALL.map(|arch| self.recorded(arch, lacks)).join(" "))
    }

    /// A project with the release as its harness, which settles for a guest of
    /// `arch`, from `lock` if there is one. Calls can share a `name`.
    fn settling(&self, name: &str, arch: Arch, lock: Option<&str>) -> Settling {
        let agentfile = format!("AGENT {}:{}\nOS minimal\n", self.harness, self.version);
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let call = CALLS.fetch_add(1, Ordering::Relaxed);
        let name = format!("{name}-{}-{call}", self.harness);
        let mut settling = Settling::new(&name, &agentfile);
        settling.arch = arch;
        if let Some(lock) = lock {
            fs::write(settling.dir.join("Agentfile.lock"), lock).unwrap();
        }
        settling
    }
}

/// The two architectures, each as a guest's, with the other one.
const GUESTS: [(Arch, Arch); 2] = [(Arch::X86_64, Arch::Arm64), (Arch::Arm64, Arch::X86_64)];

// spec(Build): For each file that the harness is installed from, and for each layer of the OS image, the lockfile records a digest for x86_64 and one for arm64, whichever your host is.
// spec(Build): `ap build` downloads the harness and the OS image for its own architecture only.
#[test]
fn a_build_locks_every_harness_for_both_architectures_and_downloads_its_own() {
    for release in &RELEASED {
        for (arch, _) in GUESTS {
            let server = release.serve(None);
            let settling = release.settling("arches", arch, None);
            assert!(settling.settle(&server).unwrap());
            assert_eq!(settling.lockfile().unwrap(), release.whole(None));
            let own = release.files(arch);
            assert_eq!(Settling::paths(&server)[0], release.listing);
            assert_eq!(&Settling::paths(&server)[1..], own);
            let mut digests: Vec<String> = own.iter().map(|path| Released::digest(path)).collect();
            digests.sort();
            assert_eq!(settling.cached(), digests);
            // The next build has nothing to ask for.
            assert!(!settling.settle(&server).unwrap());
            assert_eq!(server.requests(), 1 + own.len());
        }
    }
}

// spec(Build): A lockfile that has a digest for only one architecture gets the other's at the next build, for the version it records, and keeps the one it has.
#[test]
fn a_lock_for_one_architecture_gets_the_other_ones_digests() {
    for release in &RELEASED {
        for (arch, _) in GUESTS {
            for (recorded, _) in GUESTS {
                let one = release.recorded(recorded, None);
                let mut locks = vec![release.lock(&one)];
                // A lockfile from before it named an architecture held x86_64's.
                locks.extend(one.strip_prefix("x86_64 ").map(|one| release.lock(one)));
                for lock in locks {
                    let server = release.serve(None);
                    let settling = release.settling("arches-one", arch, Some(&lock));
                    // The channel moves to no other version.
                    let agentfile = format!("AGENT {}\nOS minimal\n", release.harness);
                    fs::write(settling.dir.join("Agentfile"), agentfile).unwrap();
                    assert!(settling.settle(&server).unwrap(), "{lock}");
                    assert_eq!(settling.lockfile().unwrap(), release.whole(None), "{lock}");
                    assert_eq!(Settling::paths(&server)[0], release.listing);
                    assert_eq!(&Settling::paths(&server)[1..], release.files(arch));
                }
            }
        }
    }
}

/// A release whose files its publisher replaced gives a lockfile no digest,
/// because the lockfile's two architectures would then be two builds of it.
// spec(Build): A lockfile that has a digest for only one architecture gets the other's at the next build, for the version it records, and keeps the one it has.
#[test]
fn a_release_that_changed_gives_a_lock_no_digest() {
    for release in &RELEASED {
        for (arch, other) in GUESTS {
            let server = release.serve(None);
            let earlier = common::digest(b"the file before");
            let replaced = |recorded: Arch| {
                let now = Released::digest(release.files(recorded)[0]);
                release.lock(&release.recorded(recorded, None).replace(&now, &earlier))
            };
            // The guest's own digests are enough, and the store has its layer.
            let lock = replaced(arch);
            let settling = release.settling("arches-replaced", arch, Some(&lock));
            assert!(!settling.settle_with(&server, true, false).unwrap());
            assert_eq!(settling.lockfile().unwrap(), lock);
            assert_eq!(Settling::paths(&server), [release.listing]);

            let lock = replaced(other);
            let settling = release.settling("arches-replaced", arch, Some(&lock));
            let error = settling.settle(&server).unwrap_err().to_string();
            assert!(error.contains(&format!("not the {earlier} ")), "{error}");
            assert!(error.contains(other.name()), "{error}");
            assert_eq!(settling.lockfile().unwrap(), lock);
            assert!(settling.cached().is_empty());
        }
    }
}

// spec(Build): When a build has no digest for its own architecture and can't get one, as when the harness's publisher has no file for it, the build fails, and says which file and which architecture.
// spec(Build): When the publisher has no file for the other architecture, the lockfile records `-` in place of its digest, and later builds on this architecture don't ask for it again.
#[test]
fn a_file_that_one_architecture_lacks_fails_the_build_only_there() {
    for release in &RELEASED {
        for (arch, other) in GUESTS {
            for lacked in release.files(arch) {
                let server = release.serve(Some(lacked));
                let whole = release.whole(Some(lacked));
                let settling = release.settling("arches-lacked", arch, None);
                let error = settling.settle(&server).unwrap_err().to_string();
                let file = lacked.rsplit('/').next().unwrap();
                assert!(error.contains(file), "{error}");
                assert!(error.contains(&format!("for {}", arch.name())), "{error}");
                assert_eq!(settling.lockfile(), None);
                assert!(settling.cached().is_empty());

                let settling = release.settling("arches-lacked", other, None);
                assert!(settling.settle(&server).unwrap(), "{lacked}");
                assert_eq!(settling.lockfile().unwrap(), whole);
                let requests = server.requests();
                assert!(!settling.settle(&server).unwrap());
                assert_eq!(server.requests(), requests);

                // That lockfile fails the build that lacks the file too, until
                // the publisher adds it.
                let settling = release.settling("arches-lacked", arch, Some(&whole));
                let error = settling.settle(&server).unwrap_err().to_string();
                assert!(error.contains(file), "{error}");
                assert_eq!(settling.lockfile().unwrap(), whole);
                assert!(settling.settle(&release.serve(None)).unwrap());
                assert_eq!(settling.lockfile().unwrap(), release.whole(None));
            }
        }
    }
}

// spec(Build): When a build can't get the other architecture's digest, it goes on without it, and prints nothing about it.
// spec(Build): When a build has no digest for its own architecture and can't get one, as when the harness's publisher has no file for it, the build fails, and says which file and which architecture.
#[test]
fn a_publisher_that_cant_be_asked_stops_only_a_build_that_needs_its_answer() {
    let refused = b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n";
    let gone = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
    for release in &RELEASED {
        for (arch, other) in GUESTS {
            for (reply, says) in [
                (refused.to_vec(), "status 503"),
                (common::ok(b"not JSON"), "sent a "),
                (gone.to_vec(), "status 404"),
            ] {
                let answered = reply == gone;
                let server = common::Server::start(move |_| vec![(release.listing, reply)]);
                let own = release.recorded(arch, None);
                let lock = release.lock(&own);
                let settling = release.settling("arches-unasked", arch, Some(&lock));
                let changed = settling.settle_with(&server, true, false).unwrap();
                assert_eq!(changed, answered, "{says}");
                // A version that the publisher no longer has gets no other
                // file, so no later build asks for one.
                let none = vec!["-"; release.files(other).len()].join(" ");
                let without = match arch {
                    Arch::X86_64 => format!("{own} arm64 {none}"),
                    Arch::Arm64 => format!("x86_64 {none} {own}"),
                };
                let expected = if answered {
                    release.lock(&without)
                } else {
                    lock
                };
                assert_eq!(settling.lockfile().unwrap(), expected, "{says}");
                assert!(!settling.settle_with(&server, true, false).unwrap());
                assert_eq!(server.requests(), if answered { 1 } else { 2 }, "{says}");

                let lock = release.lock(&release.recorded(other, None));
                let settling = release.settling("arches-unasked", arch, Some(&lock));
                let error = settling.settle(&server).unwrap_err().to_string();
                let agent = format!("`AGENT {}:{}`", release.harness, release.version);
                assert!(
                    error.starts_with(&format!(
                        "Agentfile.lock doesn't record {agent} for {}",
                        arch.name()
                    )),
                    "{error}"
                );
                assert!(error.contains(says), "{error}");
                assert_eq!(settling.lockfile().unwrap(), lock);
            }
        }
    }
}

/// A publisher can list a file and not its digest. The lockfile then ends the
/// architecture's digests there, and a later build finds nothing to write.
// spec(Build): When a build can't get the other architecture's digest, it goes on without it, and prints nothing about it.
#[test]
fn a_file_listed_without_a_digest_changes_the_lockfile_once() {
    for release in &RELEASED {
        for (arch, other) in GUESTS {
            for (place, bare) in release.files(other).iter().enumerate() {
                let server = release.serve_listing(None, Some(bare));
                let settling = release.settling("arches-bare", arch, None);
                assert!(settling.settle(&server).unwrap());
                let both = Arch::ALL.map(|each| {
                    let fields = release.recorded(each, None);
                    // The architecture's name, and the digests before `bare`'s.
                    let kept = if place == 0 { 0 } else { 1 + place };
                    match each == other {
                        true => fields.split(' ').take(kept).collect::<Vec<_>>().join(" "),
                        false => fields,
                    }
                });
                let fields = both.join(" ");
                assert_eq!(settling.lockfile().unwrap(), release.lock(fields.trim()));
                assert!(!settling.settle(&server).unwrap(), "{bare}");
            }
        }
    }
}

// spec(Build): The other architecture's digests are part of no layer's key.
#[test]
fn a_digest_for_the_other_architecture_builds_no_layer_again() {
    let scratch = Scratch::new("arches-key");
    for Released {
        harness, version, ..
    } in &RELEASED
    {
        let agentfile = format!("AGENT {harness}:{version}\nOS minimal\nSYSTEM Be careful.\n");
        let dir = scratch.project("notes", &agentfile);
        let lines = layer_lines(&scratch.build(&dir, &[]));
        let layers = scratch.agent("notes").layers;
        let path = dir.join("Agentfile.lock");
        let mut lock = ap::lock::Lock::read(&fs::read_to_string(&path).unwrap()).unwrap();
        let another = common::digest(b"another file");
        let files = &mut lock.harness.as_mut().unwrap().files;
        let (files, sha256) = match Arch::HOST {
            Arch::X86_64 => (&mut files.arm64, &mut lock.os[0].sha256.arm64),
            Arch::Arm64 => (&mut files.x86_64, &mut lock.os[0].sha256.x86_64),
        };
        files.program = Recorded::Digest(another.clone());
        *sha256 = Some(another);
        fs::write(&path, lock.text()).unwrap();

        let again = layer_lines(&scratch.build(&dir, &[]));
        assert!(again.iter().all(|(status, _)| status == "hit"), "{again:?}");
        assert_eq!(again.len(), lines.len());
        assert_eq!(scratch.agent("notes").layers, layers);
        assert_eq!(fs::read_to_string(&path).unwrap(), lock.text());
    }
}

// spec(Build): For each file that the harness is installed from, and for each layer of the OS image, the lockfile records a digest for x86_64 and one for arm64, whichever your host is.
// spec(Build): A lockfile that has a digest for only one architecture gets the other's at the next build, for the version it records, and keeps the one it has.
// spec(Build): When a build can't get the other architecture's digest, it goes on without it, and prints nothing about it.
// spec(Build): `ap build` downloads the harness and the OS image for its own architecture only.
#[test]
fn a_lock_with_one_architectures_os_image_gets_the_other_ones_that_ap_pins() {
    let scratch = Scratch::new("arches-os");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    let path = dir.join("Agentfile.lock");
    let lock = fs::read_to_string(&path).unwrap();
    let harness = common::locked_harness(&lock);
    let version = ap::fetch::os_version("minimal");
    let [x86_64, arm64] = Arch::ALL.map(|arch| {
        ap::fetch::os_on(arch, "minimal")
            .unwrap()
            .sha256
            .to_string()
    });
    let whole = format!("OS minimal {version} x86_64 {x86_64} arm64 {arm64}\n");
    assert_eq!(lock, format!("LOCK 1\n{harness}\n{whole}"));
    for line in [
        format!("OS minimal {version} {x86_64}\n"),
        format!("OS minimal {version} x86_64 {x86_64}\n"),
        format!("OS minimal {version} arm64 {arm64}\n"),
        format!("OS minimal {version} arm64 {arm64} x86_64 {x86_64}\n"),
    ] {
        fs::write(&path, format!("LOCK 1\n{harness}\n{line}")).unwrap();
        scratch.build(&dir, &[]);
        let own = ap::fetch::os("minimal").sha256;
        assert_eq!(scratch.agent("notes").layers[0].digest, own);
        // The order says nothing, so it alone changes no lockfile.
        if !(line.contains(&x86_64) && line.contains(&arm64)) {
            assert_eq!(fs::read_to_string(&path).unwrap(), lock, "{line}");
        }
    }

    // `ap` doesn't know the other digest of an image that it doesn't pin.
    let another = common::digest(b"another OS image");
    common::seed_layer(&scratch.store(), &another);
    let one = format!("LOCK 1\n{harness}\nOS minimal 99-ap.1 {}\n", own(&another));
    fs::write(&path, &one).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let printed = format!("{}{}", stdout(&output), stderr(&output));
    let other = Arch::HOST.other().name();
    for word in [other, "digest", "warning"] {
        assert!(!printed.contains(word), "{printed}");
    }
    assert_eq!(scratch.agent("notes").layers[0].digest, another);
    assert_eq!(fs::read_to_string(&path).unwrap(), one);
}

// spec(Build): When a build has no digest for its own architecture and can't get one, as when the harness's publisher has no file for it, the build fails, and says which file and which architecture.
// spec(Build): When that file is a layer of the OS image, and `ap` pins a version with a digest for that architecture, the error says to run `ap update`.
#[test]
fn an_os_layer_without_a_digest_for_this_architecture_fails() {
    let scratch = Scratch::new("arches-os-lacked");
    let dir = scratch.project("notes", "AGENT claude:2.1.3\nOS minimal\n");
    let path = dir.join("Agentfile.lock");
    let lock = fs::read_to_string(&path).unwrap();
    let harness = common::locked_harness(&lock);
    let (own, other) = (Arch::HOST.name(), Arch::HOST.other().name());
    let digest = common::digest(b"another OS image");
    let one = format!("LOCK 1\n{harness}\nOS minimal 99-ap.1 {other} {digest}\n");
    fs::write(&path, &one).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        format!(
            "Agentfile.lock: OS minimal 99-ap.1 has no digest for {own}. \
             Run `ap update` to lock the image `ap` pins\n"
        )
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), one);
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(fs::read_to_string(&path).unwrap(), lock);

    // `ap update` can't help on an architecture that `ap` pins no layer for,
    // so there the build says only that.
    for image in ap::lock::pinned(Os::Desktop) {
        let (name, version) = (image.layer.name(), &image.version);
        for arch in Arch::ALL {
            assert_eq!(image.unsupported(arch), None);
        }
        if image.own().is_some() {
            continue;
        }
        fs::write(dir.join("Agentfile"), "AGENT claude:2.1.3\nOS desktop\n").unwrap();
        fs::write(&path, format!("LOCK 1\n{harness}\n")).unwrap();
        for command in ["build", "update"] {
            let output = scratch.ap(&dir, &[command]);
            assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
            assert_eq!(
                stderr(&output),
                format!("ap: OS {name} {version} has no digest for {own}\n")
            );
        }
        break;
    }
}

#[test]
fn antigravity_unpack_handles_dot_slash_prefix_and_rejects_corrupt_archives() {
    // GNU tar with `./antigravity` and an extra sibling file.
    let dot_slash = oracle_targz(
        "dotslash",
        &[
            ("README", b"ignore me\n"),
            ("./antigravity", common::HARNESS),
        ],
        &[],
    );
    let digest = common::digest(&dot_slash);
    let settling = Settling::new(
        "unpack-agy-dotslash",
        "AGENT antigravity:1.5.30\nOS minimal\n",
    );
    fs::create_dir_all(&settling.cache).unwrap();
    fs::write(settling.cache.join(&digest), &dot_slash).unwrap();
    fs::write(
        settling.dir.join("Agentfile.lock"),
        format!("HARNESS antigravity 1.5.30 {}\n", listed(&digest)),
    )
    .unwrap();
    let out = settling.scratch.build(&settling.dir, &[]);
    assert!(out.contains("built AGENT antigravity:1.5.30\n"), "{out}");
    let layer = layer_image(&settling.scratch, "notes", "AGENT antigravity:1.5.30");
    let (entries, _) = common::erofs::read_image(&layer);
    assert_eq!(
        entries.get("/usr/local/bin/agy"),
        Some(&common::erofs::Entry::File(0o755, common::HARNESS.to_vec()))
    );

    // Corrupt gzip CRC-32, missing member, and non-gzip bytes are each refused.
    let mut bad_crc = dot_slash.clone();
    let crc_at = bad_crc.len() - 6;
    bad_crc[crc_at] ^= 0xff;
    let missing = oracle_targz("missing", &[("other", b"not agy")], &[]);
    for (case, bytes, expected) in [
        ("bad-crc", bad_crc, "CRC-32"),
        ("missing", missing, "antigravity"),
        ("not-gzip", b"not a gzip archive".to_vec(), "not a gzip"),
    ] {
        let digest = common::digest(&bytes);
        let s = Settling::new(
            &format!("unpack-agy-{case}"),
            "AGENT antigravity:1.5.30\nOS minimal\n",
        );
        fs::create_dir_all(&s.cache).unwrap();
        fs::write(s.cache.join(&digest), &bytes).unwrap();
        fs::write(
            s.dir.join("Agentfile.lock"),
            format!("HARNESS antigravity 1.5.30 {}\n", listed(&digest)),
        )
        .unwrap();
        let output = s.scratch.ap(&s.dir, &["build"]);
        assert_ne!(output.status.code(), Some(0), "{case}: build should fail");
        let failed = stderr(&output);
        assert!(failed.contains(expected), "{case}: {failed}");
    }

    // Compare `ap::targz` directly against the `tar` oracle on a >64 KiB
    // multi-chunk payload across archive formats.
    use std::io::Read as _;
    let large: Vec<u8> = (0..150_000).map(|i| ((i * 37) ^ (i >> 5)) as u8).collect();
    #[cfg(target_os = "linux")]
    let formats: &[(&str, &[&str])] = &[
        ("ustar", &["--format=ustar"]),
        ("gnu", &["--format=gnu"]),
        ("posix", &["--format=posix"]),
    ];
    #[cfg(not(target_os = "linux"))]
    let formats: &[(&str, &[&str])] = &[("default", &[])];
    for (label, extra) in formats {
        let archive = oracle_targz(
            &format!("large-{label}"),
            &[("README", b"sibling"), ("./antigravity", &large)],
            extra,
        );
        let (offset, size) = ap::targz::find_tar_member(
            ap::targz::GzipReader::new(&archive[..]).unwrap(),
            "antigravity",
        )
        .unwrap();
        assert_eq!(size, large.len() as u64, "{label}");
        let mut reader = ap::targz::GzipReader::new(&archive[..]).unwrap();
        std::io::copy(&mut reader.by_ref().take(offset), &mut std::io::sink()).unwrap();
        let mut got = Vec::new();
        reader.take(size).read_to_end(&mut got).unwrap();
        assert_eq!(got, large, "{label}");
    }
}

/// `body` as a chunked response, in chunks of up to `size` bytes, with a
/// chunk extension and a trailer, as HTTP/1.1 allows.
fn chunked(body: &[u8], size: usize) -> Vec<u8> {
    let mut reply = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    for chunk in body.chunks(size) {
        reply.extend_from_slice(format!("{:X};name=value\r\n", chunk.len()).as_bytes());
        reply.extend_from_slice(chunk);
        reply.extend_from_slice(b"\r\n");
    }
    reply.extend_from_slice(b"0\r\nTrailer: value\r\n\r\n");
    reply
}

// GitHub's API sends some releases chunked.
#[test]
fn a_chunked_codex_release_resolves() {
    let digest = common::digest(&common::codex_file());
    let release = chunked(&release("rust-v0.169.0", &digest), 100);
    let file = common::codex_file();
    let server = common::Server::start(move |_| {
        vec![
            ("/repos/openai/codex/releases/tags/rust-v0.169.0", release),
            (CODEX_FILE, common::ok(&file)),
        ]
    });
    let settling = Settling::new("settle-codex-chunked", "AGENT codex:0.169.0\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        settling.lockfile().unwrap(),
        format!(
            "LOCK 1\nHARNESS codex 0.169.0 {}\n",
            listed(&format!("{digest} - -"))
        )
    );
}

#[test]
fn a_chunked_release_that_ends_early_or_is_too_large_fails() {
    let digest = common::digest(&common::codex_file());
    let whole = chunked(&release("rust-v0.169.0", &digest), 100);
    let mut large = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    large.extend_from_slice(b"400001\r\n");
    large.extend(std::iter::repeat_n(b' ', 0x400001));
    large.extend_from_slice(b"\r\n0\r\n\r\n");
    for (name, reply) in [
        ("settle-codex-cut", whole[..whole.len() - 7].to_vec()),
        ("settle-codex-large", large),
        (
            "settle-codex-gzip",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n0\r\n\r\n".to_vec(),
        ),
    ] {
        let server =
            common::Server::start(move |_| vec![("/repos/openai/codex/releases/latest", reply)]);
        let settling = Settling::new(name, "AGENT codex\nOS minimal\n");
        let error = settling.settle(&server).unwrap_err().to_string();
        assert!(error.contains("codex:latest"), "{name}: {error}");
        assert_eq!(settling.lockfile(), None, "{name}");
    }
}

#[test]
fn a_codex_channel_other_than_latest_fails_without_a_request() {
    let server = openai(&common::digest(&common::codex_file()));
    let settling = Settling::new("settle-codex-stable", "AGENT codex:stable\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains("codex:stable"), "{error}");
    assert_eq!(server.requests(), 0);
    assert_eq!(settling.lockfile(), None);
}

#[test]
fn a_codex_release_that_does_not_say_what_to_lock_writes_no_lock() {
    let digest = common::digest(&common::codex_file());
    for (name, agent, release) in [
        ("settle-codex-tag", "latest", release("rust-v../x", &digest)),
        (
            "settle-codex-other",
            "0.169.0",
            release("rust-v0.168.0", &digest),
        ),
        (
            "settle-codex-nodigest",
            "latest",
            release("rust-v0.169.0", "00ff"),
        ),
        ("settle-codex-json", "latest", b"{\"tag_name\":".to_vec()),
    ] {
        let server = openai_with(common::codex_file(), release);
        let settling = Settling::new(name, &format!("AGENT codex:{agent}\nOS minimal\n"));
        let error = settling.settle(&server).unwrap_err().to_string();
        assert!(error.contains(&format!("codex:{agent}")), "{name}: {error}");
        assert_eq!(server.requests(), 1, "{name}");
        assert_eq!(settling.lockfile(), None, "{name}");
        assert!(settling.cached().is_empty(), "{name}");
    }
}

#[test]
fn a_cached_codex_file_that_is_not_zstd_fails_the_build() {
    let scratch = Scratch::new("harness-codex-zstd");
    let dir = scratch.project("notes", "AGENT codex:0.169.0\nOS minimal\n");
    let digest = common::digest(b"not zstd\n");
    fs::write(common::cached(&scratch.home, &digest), "not zstd\n").unwrap();
    fs::write(
        dir.join("Agentfile.lock"),
        format!(
            "HARNESS codex 0.169.0 {}\n",
            listed(&format!("{digest} - -"))
        ),
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:1: "), "{message}");
    assert!(
        message.contains("unpacking `AGENT codex:0.169.0`"),
        "{message}"
    );
    assert_eq!(scratch.layer_files(), [ap::fetch::os("minimal").sha256]);
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(ENV): None of the three can use a name that the adapter sets, such as `CLAUDE_CONFIG_DIR`, another name whose value the run would replace, such as `HOME`, `USER`, `LOGNAME`, or a certificate variable under [SECRET](#secret), or a name that the harness reads for sign-in, because only [`AUTH`](#auth) signs the harness in.
#[test]
fn env_cannot_set_what_the_adapter_sets_or_a_sign_in_name() {
    let scratch = Scratch::new("env-reserved");
    for (agent, key) in [
        ("claude", "CLAUDE_CONFIG_DIR"),
        ("claude", "SSL_CERT_FILE"),
        ("claude", "NODE_EXTRA_CA_CERTS"),
        ("claude", "ANTHROPIC_API_KEY"),
        ("claude", "CLAUDE_CODE_OAUTH_TOKEN"),
        ("claude", "ANTHROPIC_CUSTOM_HEADERS"),
        ("codex", "GIT_SSL_CAINFO"),
        ("codex", "OPENAI_API_KEY"),
        ("codex", "CODEX_API_KEY"),
    ] {
        let dir = scratch.project(
            &format!("{agent}-{key}"),
            &format!("AGENT {agent}\nOS minimal\nENV OK 1\nENV {key} x\n"),
        );
        let output = scratch.ap(&dir, &["build", "-t", "notes"]);
        assert_eq!(output.status.code(), Some(1), "{agent} {key}");
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        assert!(message.starts_with("Agentfile:4: "), "{message}");
        assert!(message.contains(&format!("`{key}`")), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(ENV): None of the three can use a name that the adapter sets, such as `CLAUDE_CONFIG_DIR`, another name whose value the run would replace, such as `HOME`, `USER`, `LOGNAME`, or a certificate variable under [SECRET](#secret), or a name that the harness reads for sign-in, because only [`AUTH`](#auth) signs the harness in.
#[test]
fn only_the_desktop_tier_keeps_the_display_variables() {
    let scratch = Scratch::new("display-reserved");
    common::seed_os_layers(&scratch.store());
    // An Agentfile with no `OS` is in the `desktop` tier.
    for (at, (os, line, key)) in [
        ("OS desktop", "ENV WAYLAND_DISPLAY x", "WAYLAND_DISPLAY"),
        ("OS desktop", "ENV XDG_RUNTIME_DIR x", "XDG_RUNTIME_DIR"),
        ("OS desktop", "ENV DISPLAY x", "DISPLAY"),
        ("OS desktop", "SECRET DISPLAY visible", "DISPLAY"),
        ("OS desktop", "SEAL DISPLAY visible", "DISPLAY"),
        ("", "ENV DISPLAY x", "DISPLAY"),
    ]
    .into_iter()
    .enumerate()
    {
        let dir = scratch.project(
            &format!("desktop-{at}"),
            &format!("AGENT claude\n{os}\nENV OK 1\n{line}\n"),
        );
        let output = scratch.ap(&dir, &["build", "-t", "notes"]);
        assert_eq!(output.status.code(), Some(1), "{os} {line}");
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        assert!(message.starts_with("Agentfile:4: "), "{message}");
        assert!(message.contains(&format!("`{key}`")), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
    // `ap` sets none of them in the other tiers.
    for os in ["minimal", "standard"] {
        let dir = scratch.project(os, &format!("AGENT claude\nOS {os}\nENV DISPLAY :1\n"));
        scratch.build(&dir, &[]);
    }
}

// spec(SECRET): A bound host that is one of the harness's own hosts is an error.
// spec(ENV): None of the three can use a name that the adapter sets, such as `CLAUDE_CONFIG_DIR`, another name whose value the run would replace, such as `HOME`, `USER`, `LOGNAME`, or a certificate variable under [SECRET](#secret), or a name that the harness reads for sign-in, because only [`AUTH`](#auth) signs the harness in.
// spec(SECRET): A bound host matches in any case, with or without a final dot.
#[test]
fn a_secret_cannot_bind_a_harness_host_or_use_a_sign_in_name() {
    let scratch = Scratch::new("secret-reserved");
    for (agent, line, named) in [
        (
            "claude",
            "SECRET MINE @api.anthropic.com",
            "api.anthropic.com",
        ),
        (
            "claude",
            "SECRET MINE @API.Anthropic.com.",
            "API.Anthropic.com.",
        ),
        (
            "claude",
            "SECRET MINE @Api.Anthropic.Com",
            "Api.Anthropic.Com",
        ),
        (
            "claude",
            "SECRET MINE @platform.claude.com visible",
            "platform.claude.com",
        ),
        ("claude", "SECRET ANTHROPIC_API_KEY", "ANTHROPIC_API_KEY"),
        (
            "claude",
            "SECRET ANTHROPIC_AUTH_TOKEN @example.com",
            "ANTHROPIC_AUTH_TOKEN",
        ),
        ("codex", "SECRET MINE @chatgpt.com", "chatgpt.com"),
        ("codex", "SECRET OPENAI_API_KEY", "OPENAI_API_KEY"),
        (
            "codex",
            "SECRET CODEX_ACCESS_TOKEN visible",
            "CODEX_ACCESS_TOKEN",
        ),
    ] {
        let dir = scratch.project(
            &format!("{agent}-{named}"),
            &format!("AGENT {agent}\nOS minimal\nSECRET OK @example.com\n{line}\nNETWORK +\n"),
        );
        let output = scratch.ap(&dir, &["build", "-t", "notes"]);
        assert_eq!(output.status.code(), Some(1), "{agent} {line}");
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        assert!(message.starts_with("Agentfile:4: "), "{message}");
        assert!(message.contains(&format!("`{named}`")), "{message}");
        assert!(message.contains("`AUTH`"), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(NETWORK): Names match in any case, with or without a final dot.
#[test]
fn a_rule_allows_a_bound_host_with_a_final_dot() {
    let scratch = Scratch::new("final-dot");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nNETWORK -\nNETWORK +github.com\n\
         SECRET GH_TOKEN @github.com. @API.GitHub.com.\n",
    );
    scratch.build(&dir, &[]);
    assert_eq!(scratch.agents().list().unwrap().agents.len(), 1);
}

// spec(SECRET): A bound host that `NETWORK` denies is an error.
#[test]
fn a_denied_bound_host_with_a_final_dot_suggests_a_rule_that_parses() {
    let scratch = Scratch::new("final-dot-denied");
    let agentfile = "AGENT claude\nOS minimal\nNETWORK -\nSECRET X @github.com.\n";
    let dir = scratch.project("notes", agentfile);
    let output = scratch.ap(&dir, &["build", "-t", "notes"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:4: "), "{message}");
    let rule = message
        .split_once("`NETWORK +")
        .and_then(|(_, after)| after.split_once('`'))
        .map(|(host, _)| format!("NETWORK +{host}"))
        .unwrap_or_else(|| panic!("no rule in {message}"));
    assert_eq!(rule, "NETWORK +github.com", "{message}");
    let dir = scratch.project("allowed", &format!("{agentfile}{rule}\n"));
    scratch.build(&dir, &[]);
    assert_eq!(scratch.agents().list().unwrap().agents.len(), 1);
}

// spec(SECRET): Any other bound host, such as `@.`, `@a..com`, `@-a.com`, `@1.2.3`, or a name with a label longer than 63 characters, is an error.
#[test]
fn a_bound_host_with_an_empty_label_is_an_error() {
    let scratch = Scratch::new("empty-label");
    for host in [".", "..", "a..com", ".com"] {
        let dir = scratch.project(
            &format!("x{}", host.replace('.', "d")),
            &format!("AGENT claude\nOS minimal\nSECRET X @{host}\n"),
        );
        let output = scratch.ap(&dir, &["build", "-t", "notes"]);
        assert_eq!(output.status.code(), Some(1), "{host}");
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        assert!(message.starts_with("Agentfile:3: "), "{message}");
        assert!(message.contains(&format!("`@{host}`")), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(ENV): None of the three can use a name that the adapter sets, such as `CLAUDE_CONFIG_DIR`, another name whose value the run would replace, such as `HOME`, `USER`, `LOGNAME`, or a certificate variable under [SECRET](#secret), or a name that the harness reads for sign-in, because only [`AUTH`](#auth) signs the harness in.
#[test]
fn env_cannot_set_what_every_run_sets() {
    let scratch = Scratch::new("env-run-set");
    for (agent, key) in [("claude", "HOME"), ("claude", "USER"), ("codex", "LOGNAME")] {
        let dir = scratch.project(
            &format!("{agent}-{key}"),
            &format!("AGENT {agent}\nOS minimal\nENV OK 1\nENV {key} x\n"),
        );
        let output = scratch.ap(&dir, &["build", "-t", "notes"]);
        assert_eq!(output.status.code(), Some(1), "{agent} {key}");
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        assert!(message.starts_with("Agentfile:4: "), "{message}");
        assert!(message.contains(&format!("`{key}`")), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(ENV): None of the three can use a name that the adapter sets, such as `CLAUDE_CONFIG_DIR`, another name whose value the run would replace, such as `HOME`, `USER`, `LOGNAME`, or a certificate variable under [SECRET](#secret), or a name that the harness reads for sign-in, because only [`AUTH`](#auth) signs the harness in.
#[test]
fn a_secret_cannot_use_a_name_ap_or_the_adapter_sets() {
    let scratch = Scratch::new("secret-set");
    for (agent, line, named) in [
        ("claude", "SECRET HOME @example.com", "HOME"),
        ("claude", "SECRET USER visible", "USER"),
        ("codex", "SECRET LOGNAME visible", "LOGNAME"),
        (
            "claude",
            "SECRET CLAUDE_CONFIG_DIR @example.com",
            "CLAUDE_CONFIG_DIR",
        ),
        ("claude", "SECRET SSL_CERT_FILE visible", "SSL_CERT_FILE"),
        (
            "codex",
            "SECRET GIT_SSL_CAINFO @example.com",
            "GIT_SSL_CAINFO",
        ),
    ] {
        let dir = scratch.project(
            &format!("{agent}-{named}"),
            &format!("AGENT {agent}\nOS minimal\nSECRET OK @example.com\n{line}\nNETWORK +\n"),
        );
        let output = scratch.ap(&dir, &["build", "-t", "notes"]);
        assert_eq!(output.status.code(), Some(1), "{agent} {line}");
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        assert!(message.starts_with("Agentfile:4: "), "{message}");
        assert!(message.contains(&format!("`{named}`")), "{message}");
        assert!(message.contains("`SECRET`"), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(ENV): None of the three can use a name that the adapter sets, such as `CLAUDE_CONFIG_DIR`, another name whose value the run would replace, such as `HOME`, `USER`, `LOGNAME`, or a certificate variable under [SECRET](#secret), or a name that the harness reads for sign-in, because only [`AUTH`](#auth) signs the harness in.
// spec(SECRET): A bound host that is one of the harness's own hosts is an error.
#[test]
fn a_seal_cannot_use_a_reserved_name_or_bind_a_harness_host() {
    let scratch = Scratch::new("seal-reserved");
    for (agent, line, named, says) in [
        ("claude", "SEAL HOME @example.com", "HOME", "`SEAL`"),
        ("codex", "SEAL LOGNAME visible", "LOGNAME", "`SEAL`"),
        (
            "claude",
            "SEAL SSL_CERT_FILE visible",
            "SSL_CERT_FILE",
            "`SEAL`",
        ),
        (
            "claude",
            "SEAL ANTHROPIC_API_KEY",
            "ANTHROPIC_API_KEY",
            "`SEAL`. Use `AUTH`",
        ),
        (
            "codex",
            "SEAL CODEX_ACCESS_TOKEN visible",
            "CODEX_ACCESS_TOKEN",
            "`SEAL`. Use `AUTH`",
        ),
        (
            "claude",
            "SEAL MINE @api.anthropic.com",
            "api.anthropic.com",
            "`AUTH`",
        ),
        ("codex", "SEAL MINE @chatgpt.com", "chatgpt.com", "`AUTH`"),
    ] {
        let dir = scratch.project(
            &format!("{agent}-{named}"),
            &format!("AGENT {agent}\nOS minimal\nSEAL OK @example.com\n{line}\nNETWORK +\n"),
        );
        let output = scratch.ap(&dir, &["build", "-t", "notes"]);
        assert_eq!(output.status.code(), Some(1), "{agent} {line}");
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        assert!(message.starts_with("Agentfile:4: "), "{message}");
        assert!(message.contains(&format!("`{named}`")), "{message}");
        assert!(message.contains(says), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(Overview): `ap build` reports every error it can find in the Agentfile itself.
#[test]
fn a_reserved_name_is_reported_with_other_errors() {
    let scratch = Scratch::new("reserved-with-others");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nENV ANTHROPIC_API_KEY x\nNOPE x\n",
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 2, "{message}");
    assert!(lines[0].starts_with("Agentfile:3: "), "{message}");
    assert!(lines[1].starts_with("Agentfile:4: "), "{message}");
}

// spec(NETWORK): **Harness hosts are never decrypted for a rule.** A rule set that would need it, such as a URL rule for a harness host or `-console.anthropic.com` under `+anthropic.com`, is a build error, because those connections can carry your subscription sign-in.
#[test]
fn a_rule_that_would_decrypt_a_harness_host_fails_the_build() {
    let scratch = Scratch::new("decrypt-harness");
    for (agent, rules, rule, named) in [
        (
            "claude",
            "NETWORK +https://api.anthropic.com/v1/messages",
            "+https://api.anthropic.com/v1/messages",
            "api.anthropic.com",
        ),
        (
            "claude",
            "NETWORK +anthropic.com\nNETWORK -console.anthropic.com",
            "-console.anthropic.com",
            "api.anthropic.com",
        ),
        (
            "codex:0.169.0",
            "NETWORK -https://chatgpt.com/backend-api",
            "-https://chatgpt.com/backend-api",
            "chatgpt.com",
        ),
        (
            "codex:0.169.0",
            "NETWORK +openai.com\nNETWORK -https://platform.openai.com/docs",
            "-https://platform.openai.com/docs",
            "api.openai.com",
        ),
    ] {
        let dir = scratch.project(
            &format!("{}-{named}", agent.replace(':', "-")),
            &format!("AGENT {agent}\nOS minimal\nNETWORK +example.com\n{rules}\n"),
        );
        let output = scratch.ap(&dir, &["build", "-t", "notes"]);
        assert_eq!(output.status.code(), Some(1), "{agent} {rules}");
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        let at = 3 + rules.lines().count();
        assert!(
            message.starts_with(&format!("Agentfile:{at}: ")),
            "{message}"
        );
        assert!(message.contains(&format!("`{rule}`")), "{message}");
        assert!(message.contains(&format!("`{named}`")), "{message}");
        assert!(message.contains("subscription sign-in"), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(NETWORK): **Harness hosts are never decrypted for a rule.** A rule set that would need it, such as a URL rule for a harness host or `-console.anthropic.com` under `+anthropic.com`, is a build error, because those connections can carry your subscription sign-in.
#[test]
fn the_same_rules_on_another_harnesss_hosts_build() {
    let scratch = Scratch::new("decrypt-other");
    for (agent, rules) in [
        (
            "codex:0.169.0",
            "NETWORK +https://api.anthropic.com/v1/messages",
        ),
        (
            "codex:0.169.0",
            "NETWORK +anthropic.com\nNETWORK -console.anthropic.com",
        ),
        ("claude", "NETWORK -https://chatgpt.com/backend-api"),
        (
            "claude",
            "NETWORK +openai.com\nNETWORK -https://platform.openai.com/docs",
        ),
        // The harness's own hosts are denied, so nothing decrypts them.
        (
            "claude",
            "NETWORK +anthropic.com\nNETWORK -api.anthropic.com\nNETWORK -console.anthropic.com",
        ),
    ] {
        let dir = scratch.project(
            &format!("{}-{}", agent.replace(':', "-"), rules.len()),
            &format!("AGENT {agent}\nOS minimal\n{rules}\n"),
        );
        let output = scratch.ap(&dir, &["build", "-t", "notes", "--replace"]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{agent} {rules}: {}",
            stderr(&output)
        );
    }
}

/// A git server for the repositories under `root`, for those `access` lets
/// fetch, whose certificate a scratch's `git` trusts.
fn git_server(root: &Path, access: Access) -> common::git_server::GitServer {
    common::git_server::GitServer::start(root, access, common::tls_config())
}

/// A repository that the tests' git server serves, and the work tree its
/// commits come from. Its first commit has a file, a script, a symlink, a
/// Git LFS pointer, and a submodule, and its second changes the file.
struct Remote {
    server: common::git_server::GitServer,
    work: PathBuf,
    bare: PathBuf,
    url: String,
    /// The commits, oldest first.
    commits: Vec<String>,
}

/// A Git LFS pointer, which `REPO` leaves as it is.
const POINTER: &str = "version https://git-lfs.github.com/spec/v1\n\
     oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\n\
     size 12345\n";

/// Adds a file, a script, a symlink, a Git LFS pointer, and a submodule to
/// the index of the repository `work`.
fn fill_tools(work: &Path) {
    fs::create_dir_all(work.join("bin")).unwrap();
    fs::write(work.join("bin/run.sh"), "#!/bin/sh\necho run\n").unwrap();
    fs::set_permissions(
        work.join("bin/run.sh"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    symlink("bin/run.sh", work.join("run")).unwrap();
    fs::write(work.join("big.bin"), POINTER).unwrap();
    fs::write(
        work.join(".gitattributes"),
        "big.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    fs::write(
        work.join(".gitmodules"),
        "[submodule \"vendor/lib\"]\n\tpath = vendor/lib\n\turl = https://localhost/lib\n",
    )
    .unwrap();
    common::repo::run(work, &["add", "."]);
    let gitlink = "160000,0123456789012345678901234567890123456789,vendor/lib";
    common::repo::run(work, &["update-index", "--add", "--cacheinfo", gitlink]);
}

impl Remote {
    fn new(scratch: &Scratch, name: &str) -> Remote {
        Remote::serve(scratch, name, Access::Public)
    }

    /// A remote whose server lets `access` fetch.
    fn serve(scratch: &Scratch, name: &str, access: Access) -> Remote {
        Remote::serve_at(scratch, &format!("{name}.git"), access, fill_tools)
    }

    /// A remote that its server serves at `path`, to those `access` lets
    /// fetch. Its first commit holds what `fill` adds to the index, and
    /// `README.md`, and its second changes `README.md`.
    fn serve_at(scratch: &Scratch, path: &str, access: Access, fill: impl FnOnce(&Path)) -> Remote {
        let served = scratch.root.join("served");
        let work = scratch.root.join("work").join(path);
        fs::create_dir_all(&work).unwrap();
        common::repo::run(&work, &["init", "-q"]);
        fill(&work);
        let first = common::repo::commit(&work, "README.md", "one\n", "one");
        let second = common::repo::commit(&work, "README.md", "two\n", "two");
        let bare = served.join(path);
        fs::create_dir_all(bare.parent().unwrap()).unwrap();
        let output = common::repo::git(&served)
            .args(["clone", "-q", "--bare"])
            .arg(&work)
            .arg(&bare)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        let server = git_server(&served, access);
        let url = server.url(path);
        Remote {
            server,
            work,
            bare,
            url,
            commits: vec![first, second],
        }
    }

    /// Commits a change to the remote's branch, and returns the commit.
    fn advance(&mut self, data: &str) -> String {
        common::repo::commit(&self.work, "README.md", data, data);
        self.push()
    }

    /// Pushes the work tree's branch to the remote, and returns its commit.
    fn push(&mut self) -> String {
        common::repo::run(
            &self.work,
            &["push", "-q", self.bare.to_str().unwrap(), "main"],
        );
        let commit = common::repo::run(&self.work, &["rev-parse", "HEAD"]);
        self.commits.push(commit.clone());
        commit
    }

    fn head(&self) -> &str {
        self.commits.last().unwrap()
    }
}

/// The image of the layer an agent's line put, by its label.
fn layer_image(scratch: &Scratch, name: &str, label: &str) -> Vec<u8> {
    let agent = scratch.agent(name);
    let layer = (agent.layers.iter())
        .find(|layer| layer.instruction == label)
        .unwrap_or_else(|| panic!("no layer {label} in {:?}", agent.layers));
    Layers::new(scratch.store()).get(&layer.digest).unwrap()
}

/// Writes the repository at `at` in `image` into a directory of the test's
/// own, and returns it.
fn unpacked(scratch: &Scratch, image: &[u8], at: &str) -> PathBuf {
    let dir = scratch
        .root
        .join("unpacked")
        .join(at.trim_start_matches('/'));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    common::erofs::unpack(image, at, &dir);
    dir
}

/// The lines of `Agentfile.lock` in `dir` that lock a source.
fn source_lines(dir: &Path) -> Vec<String> {
    let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    lock.lines()
        .filter(|line| line.starts_with("SOURCE "))
        .map(str::to_string)
        .collect()
}

/// Checks the repository at `repo` with the host's `git` as the oracle: it
/// is clean at `commit`, `git fsck --strict` finds nothing, and its index
/// is the commit's tree.
fn check_clone(repo: &Path, work: &Path, commit: &str) {
    let git = |args: &[&str]| common::repo::run(repo, args);
    assert_eq!(git(&["rev-parse", "HEAD"]), commit);
    assert_eq!(git(&["status", "--porcelain", "--untracked-files=all"]), "");
    git(&["fsck", "--strict", "--no-progress"]);
    let tree: Vec<String> = common::repo::run(work, &["ls-tree", "-r", commit])
        .lines()
        .map(|line| {
            let (meta, path) = line.split_once('\t').unwrap();
            let fields: Vec<&str> = meta.split(' ').collect();
            format!("{} {} 0\t{path}", fields[0], fields[2])
        })
        .collect();
    assert_eq!(
        git(&["ls-files", "--stage"]).lines().collect::<Vec<_>>(),
        tree
    );
}

/// An Agentfile that locks an exact harness, so `ap update` resolves only
/// its sources, with `lines` after it.
fn with_repo(lines: &str) -> String {
    format!("AGENT claude:2.1.3\nOS minimal\n{lines}")
}

// spec(REPO): `REPO` clones a git repository into the image at a pinned commit.
// spec(REPO): Without `<dest>`, the repository lands in `~/git/<repository name>`.
// spec(Sources): Every ref resolves to a commit at build time and is recorded in the lockfile.
// spec(Sources): `ap build` fetches a remote source, which is any form but a local path, with the `git` on your host.
// spec(REPO): The `origin` of a remote source's clone is the source's repository, and the clone's branch tracks the branch on `origin`.
// spec(REPO): The clone is on the branch that the ref names, or that a local repository's `HEAD` names.
#[test]
fn a_repo_lands_in_git_under_home_at_its_pinned_commit() {
    let scratch = Scratch::new("repo-lands");
    let remote = Remote::new(&scratch, "tools");
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));
    let out = scratch.build(&dir, &[]);
    let label = format!("REPO {}", remote.url);
    assert!(
        layer_lines(&out).contains(&("built".to_string(), label.clone())),
        "{out}"
    );
    assert_eq!(
        source_lines(&dir),
        [format!(
            "SOURCE {} HEAD refs/heads/main {}",
            remote.url,
            remote.head()
        )]
    );

    let image = layer_image(&scratch, "notes", &label);
    let (found, owners) = common::erofs::read_image(&image);
    let at = "/home/agent/git/tools";
    assert_eq!(
        found[&format!("{at}/README.md")],
        common::erofs::Entry::File(0o644, b"two\n".to_vec())
    );
    assert_eq!(
        found[&format!("{at}/bin/run.sh")],
        common::erofs::Entry::File(0o755, b"#!/bin/sh\necho run\n".to_vec())
    );
    assert_eq!(
        found[&format!("{at}/run")],
        common::erofs::Entry::Symlink(b"bin/run.sh".to_vec())
    );
    let agent = (guest::agent::ID as u16, guest::agent::ID as u16);
    for (path, owner) in &owners {
        if path.starts_with("/home/agent") {
            assert_eq!(*owner, agent, "{path}");
        } else {
            assert_eq!(*owner, (0, 0), "{path}");
        }
    }

    let repo = unpacked(&scratch, &image, at);
    check_clone(&repo, &remote.work, remote.head());
    let git = |args: &[&str]| common::repo::run(&repo, args);
    assert_eq!(git(&["symbolic-ref", "HEAD"]), "refs/heads/main");
    assert_eq!(git(&["remote", "get-url", "origin"]), remote.url);
    assert_eq!(git(&["rev-parse", "@{upstream}"]), remote.head());
}

// spec(REPO): By default, `REPO` stores only the pinned commit (depth 1), leaves Git LFS pointers unresolved, and does not fetch submodules.
// spec(REPO): `history` stores the full history.
// spec(REPO): In the guest, the repository belongs to the user `agent`.
// spec(REPO): A directory that `REPO` makes above it, outside `/home/agent`, belongs to root.
#[test]
fn a_repo_keeps_one_commit_unless_it_asks_for_history() {
    let scratch = Scratch::new("repo-history");
    let remote = Remote::new(&scratch, "tools");
    let url = &remote.url;
    let dir = scratch.project(
        "notes",
        &with_repo(&format!("REPO {url}\nREPO {url} /opt/full history\n")),
    );
    let out = scratch.build(&dir, &[]);
    let lines = layer_lines(&out);
    assert!(
        lines.contains(&("built".to_string(), format!("REPO {url}"))),
        "{out}"
    );
    let full = format!("REPO {url} /opt/full history");
    assert!(
        lines.contains(&("built".to_string(), full.clone())),
        "{out}"
    );
    // One ref of one repository is locked once.
    assert_eq!(source_lines(&dir).len(), 1);

    let shallow = layer_image(&scratch, "notes", &format!("REPO {url}"));
    let shallow = unpacked(&scratch, &shallow, "/home/agent/git/tools");
    let whole = layer_image(&scratch, "notes", &full);
    let agent = (guest::agent::ID as u16, guest::agent::ID as u16);
    for (path, owner) in common::erofs::read_image(&whole).1 {
        let ours = path.starts_with("/opt/full");
        assert_eq!(owner, if ours { agent } else { (0, 0) }, "{path}");
    }
    let whole = unpacked(&scratch, &whole, "/opt/full");
    for repo in [&shallow, &whole] {
        check_clone(repo, &remote.work, remote.head());
        assert_eq!(fs::read_to_string(repo.join("big.bin")).unwrap(), POINTER);
        assert!(repo.join("vendor/lib").is_dir());
        assert_eq!(fs::read_dir(repo.join("vendor/lib")).unwrap().count(), 0);
    }
    let count = |repo: &Path| common::repo::run(repo, &["rev-list", "--count", "HEAD"]);
    assert_eq!(count(&shallow), "1");
    assert_eq!(
        fs::read_to_string(shallow.join(".git/shallow")).unwrap(),
        format!("{}\n", remote.head())
    );
    assert_eq!(count(&whole), "2");
    assert!(!whole.join(".git/shallow").exists());
}

// spec(Build): Builds reuse locked resolutions; `ap update` resolves them again and rebuilds the agent.
// spec(Build): An `AGENT` that names an exact version keeps the digest the lockfile records for it.
// spec(Commands): Where a command takes `[dir]`, it defaults to the current directory.
#[test]
fn a_rebuild_reuses_the_locked_commit_and_update_resolves_it_again() {
    let scratch = Scratch::new("repo-locked");
    let mut remote = Remote::new(&scratch, "tools");
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));
    let label = format!("REPO {}", remote.url);
    scratch.build(&dir, &[]);
    let locked = remote.head().to_string();
    let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    assert!(remote.server.requests() > 0);

    // An update while the remote is still at the locked commit resolves it
    // again, and keeps the layer.
    let requests = remote.server.requests();
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(
        layer_lines(&out).contains(&("hit".to_string(), label.clone())),
        "{out}"
    );
    assert!(remote.server.requests() > requests);
    let image = layer_image(&scratch, "notes", &label);
    check_clone(
        &unpacked(&scratch, &image, "/home/agent/git/tools"),
        &remote.work,
        &locked,
    );

    let moved = remote.advance("three\n");
    rebuild_hits(&scratch, &dir, &remote.server);
    assert_eq!(
        fs::read_to_string(dir.join("Agentfile.lock")).unwrap(),
        lock
    );

    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(
        layer_lines(&out).contains(&("built".to_string(), label.clone())),
        "{out}"
    );
    assert_eq!(
        source_lines(&dir),
        [format!(
            "SOURCE {} HEAD refs/heads/main {moved}",
            remote.url
        )]
    );
    let updated = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    assert_eq!(
        common::locked_harness(&updated),
        common::locked_harness(&lock)
    );
    assert!(
        updated.starts_with("LOCK 1\nHARNESS claude 2.1.3 "),
        "{updated}"
    );
    let image = layer_image(&scratch, "notes", &label);
    check_clone(
        &unpacked(&scratch, &image, "/home/agent/git/tools"),
        &remote.work,
        &moved,
    );
    assert_ne!(moved, locked);

    // A source the Agentfile no longer names leaves the lock.
    scratch.write_agentfile(&dir, &with_repo(""));
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(source_lines(&dir).is_empty());
}

// spec(ap update): `ap update [dir]` updates the agent whose Agentfile is in `dir`, and rewrites `Agentfile.lock` there.
#[test]
fn update_rewrites_the_lockfile_in_the_directory_it_names() {
    let scratch = Scratch::new("update-dir");
    let mut remote = Remote::new(&scratch, "tools");
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));
    scratch.build(&dir, &[]);
    let moved = remote.advance("three\n");

    let elsewhere = scratch.root.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let output = scratch.ap(&elsewhere, &["update", dir.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let source = format!("SOURCE {} HEAD refs/heads/main {moved}", remote.url);
    assert_eq!(source_lines(&dir), [source]);
    let image = layer_image(&scratch, "notes", &format!("REPO {}", remote.url));
    check_clone(
        &unpacked(&scratch, &image, "/home/agent/git/tools"),
        &remote.work,
        &moved,
    );
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
}

// spec(ap update): `ap update` takes `-t <name>`, `--strict`, `--replace`, and `--approve=<file>`, as `ap build` does.
#[test]
fn update_takes_the_flags_that_build_takes() {
    let scratch = Scratch::new("update-flags");
    let one = scratch.project("one", &with_repo("EFFORT xhigh\n"));
    let two = scratch.project("two", &with_repo(""));

    // Without a terminal, only `--approve` approves the grants.
    let output = scratch
        .ap_command(&scratch.root)
        .args(["update", "two"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.contains("`--approve=<file>`"), "{message}");

    // `Scratch::ap` passes `--approve` to each of these. The effort in `one`
    // is a warning, and the name is taken when `two` asks for it.
    for (args, status, says, owner) in [
        (&["--strict", "-t", "agent", "one"][..], 1, "xhigh", None),
        (&["-t", "agent", "one"], 0, "xhigh", Some(&one)),
        (&["-t", "agent", "two"], 1, "--replace", Some(&one)),
        (&["--replace", "-t", "agent", "two"], 0, "", Some(&two)),
    ] {
        let output = scratch.ap(&scratch.root, &[&["update"], args].concat());
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(status), "{args:?}: {message}");
        assert!(message.contains(says), "{args:?}: {message}");
        let agents = scratch.agents().list().unwrap().agents;
        let built: Vec<_> = agents
            .iter()
            .map(|agent| (agent.name.as_str(), Path::new(&agent.directory)))
            .collect();
        let expected: Vec<_> = owner.iter().map(|dir| ("agent", dir.as_path())).collect();
        assert_eq!(built, expected, "{args:?}");
    }
}

// spec(Build): It records the resolved harness version and digest, the OS image digest, the commit for every source, and the digest of every file `ap` downloads.
// spec(Build): A lockfile that records no OS image for the agent's tier, because it is from before `ap` recorded one or because `OS` changed, gets the one that `ap` pins for that tier.
// spec(Build): Builds reuse locked resolutions; `ap update` resolves them again and rebuilds the agent.
// spec(OS): Images are read-only, versioned with `ap` releases, pinned by the lockfile, and updated with `ap update`.
#[test]
fn the_lockfile_records_the_os_image_and_a_build_reuses_it() {
    let scratch = Scratch::new("os-locked");
    let dir = scratch.project("notes", "AGENT claude:2.1.3\nOS minimal\n");
    let os_layer = || {
        let agent = scratch.agent("notes");
        let layer = agent
            .layers
            .iter()
            .find(|layer| layer.instruction == "OS minimal");
        layer.expect("no OS layer").digest.clone()
    };
    let path = dir.join("Agentfile.lock");
    let lock = fs::read_to_string(&path).unwrap();
    let harness = common::locked_harness(&lock);

    // A lockfile from before `ap` recorded the OS image gets the one `ap`
    // pins.
    fs::write(&path, format!("{harness}\n")).unwrap();
    scratch.build(&dir, &[]);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!("LOCK 1\n{harness}\n{}", common::os_line())
    );
    assert_eq!(os_layer(), ap::fetch::os("minimal").sha256);

    // A build reuses the image the lockfile records, not the one `ap` pins.
    let older = common::digest(b"an older OS image");
    common::seed_layer(&scratch.store(), &older);
    let locked = format!(
        "LOCK 1\n{harness}\nOS minimal {} {}\n",
        ap::fetch::os_version("minimal"),
        own(&older)
    );
    fs::write(&path, &locked).unwrap();
    let out = scratch.build(&dir, &[]);
    assert!(
        layer_lines(&out).contains(&("hit".to_string(), "OS minimal".to_string())),
        "{out}"
    );
    assert_eq!(os_layer(), older);
    assert_eq!(fs::read_to_string(&path).unwrap(), locked);

    // An update that fails before it stores the image `ap` pins keeps the
    // image the lockfile records, though it writes a source it resolved
    // again.
    let mut remote = Remote::new(&scratch, "tools");
    let repo = format!("REPO {}\n", remote.url);
    scratch.write_agentfile(&dir, &with_repo(&repo));
    scratch.build(&dir, &[]);
    let moved = remote.advance("three\n");
    scratch.write_agentfile(&dir, &with_repo(&format!("EFFORT xhigh\n{repo}")));
    let output = scratch.ap(&dir, &["update", "--strict"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let source = format!("SOURCE {} HEAD refs/heads/main {moved}", remote.url);
    assert_eq!(source_lines(&dir), std::slice::from_ref(&source));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!("{locked}{source}\n")
    );
    assert_eq!(os_layer(), older);
    scratch.write_agentfile(&dir, &with_repo(&repo));

    // `ap update` takes the image `ap` pins, which the store dropped when
    // the agent stopped using it.
    common::seed_os(&scratch.store());
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!("LOCK 1\n{harness}\n{}{source}\n", common::os_line())
    );
    assert_eq!(os_layer(), ap::fetch::os("minimal").sha256);
}

/// Checks that the `ADD .` layer of `notes`, in `dir`, holds the lockfile on
/// disk, and that a build with nothing changed is all hits.
#[track_caller]
fn holds_the_lockfile(scratch: &Scratch, dir: &Path) {
    let image = layer_image(scratch, "notes", "ADD .");
    let copy = unpacked(scratch, &image, "/home/agent/notes").join("Agentfile.lock");
    let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    assert_eq!(fs::read_to_string(copy).unwrap(), lock);
    all_hits(scratch, dir);
}

// spec(Build): A layer that captures the lockfile, such as one from `ADD .`, holds it as the build leaves it, so the next build with nothing changed builds no layer again.
#[test]
fn an_add_layer_holds_the_lockfile_that_the_build_leaves() {
    let scratch = Scratch::new("add-lockfile");
    let dir = scratch.project("notes", "AGENT claude:2.1.3\nOS minimal\nADD .\n");
    let path = dir.join("Agentfile.lock");
    let lock = fs::read_to_string(&path).unwrap();

    // A new project's lockfile has no OS image once its harness settles.
    let harness = common::locked_harness(&lock);
    fs::write(&path, format!("LOCK 1\n{harness}\n")).unwrap();
    scratch.build(&dir, &[]);
    assert_eq!(fs::read_to_string(&path).unwrap(), lock);
    holds_the_lockfile(&scratch, &dir);

    // A headerless lockfile gains its first line.
    fs::write(&path, lock.strip_prefix("LOCK 1\n").unwrap()).unwrap();
    scratch.build(&dir, &[]);
    assert_eq!(fs::read_to_string(&path).unwrap(), lock);
    holds_the_lockfile(&scratch, &dir);

    // A model that the Agentfile doesn't name is dropped.
    fs::write(&path, format!("{lock}MODEL opus claude-opus-5-5\n")).unwrap();
    scratch.build(&dir, &[]);
    assert_eq!(fs::read_to_string(&path).unwrap(), lock);
    holds_the_lockfile(&scratch, &dir);

    // An update takes the OS image `ap` pins.
    let older = common::digest(b"an older OS image");
    common::seed_layer(&scratch.store(), &older);
    fs::write(&path, lock.replace(ap::fetch::os("minimal").sha256, &older)).unwrap();
    scratch.build(&dir, &[]);
    common::seed_os(&scratch.store());
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(fs::read_to_string(&path).unwrap(), lock);
    holds_the_lockfile(&scratch, &dir);
}

// spec(Build): A layer that captures the lockfile, such as one from `ADD .`, holds it as the build leaves it, so the next build with nothing changed builds no layer again.
#[test]
fn an_add_layer_holds_the_lockfile_without_the_source_that_an_update_drops() {
    let scratch = Scratch::new("add-lockfile-dropped");
    let remote = Remote::new(&scratch, "tools");
    let dir = scratch.project(
        "notes",
        &with_repo(&format!("ADD .\nREPO {}\n", remote.url)),
    );
    scratch.build(&dir, &[]);
    assert_eq!(source_lines(&dir).len(), 1);
    holds_the_lockfile(&scratch, &dir);

    scratch.write_agentfile(&dir, &with_repo("ADD .\n"));
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(source_lines(&dir).is_empty());
    holds_the_lockfile(&scratch, &dir);
}

/// A build finds out that a source needs your git credentials only as it
/// makes the source's layer. One that fails there puts the lockfile back, and
/// one that goes on keeps no layer that it made before it found out.
// spec(Build): A layer that captures the lockfile, such as one from `ADD .`, holds it as the build leaves it, so the next build with nothing changed builds no layer again.
// spec(Sources): The lockfile records it, so a later build asks before it fetches.
#[test]
fn an_add_layer_holds_the_credentials_that_the_build_records() {
    let scratch = Scratch::new("add-lockfile-credentials");
    let remote = Remote::serve(&scratch, "secret", Access::Password(SIGNED_IN));
    credential_helper(&scratch);
    let url = &remote.url;
    let dir = scratch.project("notes", &with_repo(&format!("ADD .\nREPO {url}\n")));
    let path = dir.join("Agentfile.lock");
    let source = format!("SOURCE {url} HEAD refs/heads/main {}", remote.head());
    let pinned = fs::read_to_string(&path).unwrap();
    // Without its first line, so that a rewrite of any kind shows.
    let harness = common::locked_harness(&pinned);
    let unmarked = format!("{harness}\n{source}\n");
    fs::write(&path, &unmarked).unwrap();

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let grant = format!("CREDENTIALS {url}\n");
    assert!(stderr(&output).contains(&grant), "{}", stderr(&output));
    assert_eq!(fs::read_to_string(&path).unwrap(), unmarked);

    let output = scratch.ap_granting(&dir, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!(
            "LOCK 1\n{harness}\n{}{source} credentials\n",
            common::os_line()
        )
    );
    let mut digests: Vec<String> = (scratch.agent("notes").layers.into_iter())
        .map(|layer| layer.digest)
        .collect();
    digests.sort();
    assert_eq!(scratch.layer_files(), digests);
    holds_the_lockfile(&scratch, &dir);
}

// spec(Build): Unless it is killed, a build or an update that fails keeps the OS image that the lockfile recorded.
#[test]
fn an_update_that_fails_as_it_makes_a_layer_keeps_the_locked_os_image() {
    let scratch = Scratch::new("os-kept");
    let dir = scratch.project("notes", "AGENT claude:2.1.3\nOS minimal\n");
    let path = dir.join("Agentfile.lock");
    let older = common::digest(b"an older OS image");
    let lock = fs::read_to_string(&path).unwrap();
    let lock = lock.replace(ap::fetch::os("minimal").sha256, &older);
    fs::write(&path, &lock).unwrap();
    // The harness layer is made from this file, which is checked only then.
    let harness = common::cached(&scratch.home, &common::digest(common::HARNESS));
    let good = fs::read(&harness).unwrap();
    fs::write(&harness, "another file").unwrap();
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let file = harness.file_name().unwrap().to_str().unwrap();
    assert!(stderr(&output).contains(file), "{}", stderr(&output));
    assert_eq!(fs::read_to_string(&path).unwrap(), lock);

    fs::write(&harness, good).unwrap();
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        lock.replace(&older, ap::fetch::os("minimal").sha256)
    );
}

// spec(Build): When no other build is storing layers, they also free every other layer that nothing needs, such as one that a failed or killed build stored.
#[test]
fn a_layer_that_a_failed_build_stored_is_freed_by_ap_rm() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new("failed-record");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nADD ./src\n");
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("src/data"), "one").unwrap();
    scratch.build(&dir, &[]);
    let recorded = scratch.agent("notes");
    let before = scratch.layer_files();

    // The rebuild stores the new layer, then can't write the record.
    fs::write(dir.join("src/data"), "two").unwrap();
    let agents = scratch.store().join("agents");
    let mode = |mode| fs::set_permissions(&agents, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o500);
    let failed = scratch.ap(&dir, &["build"]);
    mode(0o700);
    assert_eq!(failed.status.code(), Some(1), "{}", stderr(&failed));
    assert_eq!(scratch.agent("notes"), recorded);
    assert_eq!(scratch.layer_files().len(), before.len() + 1);

    let rm = scratch.ap(&dir, &["rm", "notes"]);
    assert_eq!(rm.status.code(), Some(0), "{}", stderr(&rm));
    assert_eq!(scratch.layer_files(), Vec::<String>::new());
}

// spec(Build): A build refuses a lockfile that records an OS image older than the oldest one `ap` builds with, and says to run `ap update`.
#[test]
fn a_locked_os_image_older_than_ap_builds_with_fails() {
    let scratch = Scratch::new("os-too-old");
    let dir = scratch.project("notes", "AGENT claude:2.1.3\nOS minimal\n");
    let path = dir.join("Agentfile.lock");
    let lock = fs::read_to_string(&path).unwrap();
    let harness = common::locked_harness(&lock);
    // The store holds the old image, so only the check refuses it.
    let older = common::digest(b"an older OS image");
    common::seed_layer(&scratch.store(), &older);
    for version in ["13-ap.1", "12-ap.9", "trixie"] {
        let locked = format!("{harness}\nOS minimal {version} {older}\n");
        fs::write(&path, &locked).unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert_eq!(
            stderr(&output),
            format!(
                "Agentfile.lock: OS minimal {version} is older than {}, the oldest image \
                 `ap` builds with. Run `ap update` to lock the image `ap` pins\n",
                ap::lock::OsLayer::Minimal.oldest()
            )
        );
        assert!(scratch.agents().get("notes").unwrap().is_none());
        assert_eq!(fs::read_to_string(&path).unwrap(), locked);
    }

    // `ap update` locks the image `ap` pins.
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!("LOCK 1\n{harness}\n{}", common::os_line())
    );
}

/// An `OS` line holds a layer of the OS image, its version, and its digest.
/// A lock holds each layer once, and writes them lowest first. A layer is
/// downloaded from the release its version names, and one older than `ap`
/// builds with is refused.
#[test]
fn a_lock_reads_and_writes_the_os_image() {
    let text = common::os_lines(Os::Desktop);
    let expected = format!("LOCK 1\n{text}");
    let lock = ap::lock::Lock::read(&text).unwrap();
    assert_eq!(lock.text(), expected);
    assert_eq!(lock.os.len(), 4);
    for image in &lock.os {
        let pin = ap::fetch::os_on(Arch::X86_64, image.layer.name()).unwrap();
        assert_eq!(image.url(Arch::X86_64), pin.url);
        assert_eq!(image.sha256.x86_64.as_deref(), Some(pin.sha256));
        assert_eq!(image.unsupported(Arch::X86_64), None);
    }
    let reversed: String = text.lines().rev().map(|line| format!("{line}\n")).collect();
    assert_eq!(ap::lock::Lock::read(&reversed).unwrap().text(), expected);
    let sha256 = ap::fetch::os("minimal").sha256;
    for bad in [
        "OS minimal 13-ap.2\n".to_string(),
        "OS minimal 13-ap.2 abc\n".to_string(),
        format!("OS tiny 13-ap.2 {sha256}\n"),
        format!("OS minimal ../13 {sha256}\n"),
        format!("OS minimal 13-ap.2 {sha256} more\n"),
        format!("OS minimal 13-ap.2 {sha256} {sha256}\n"),
        format!("OS minimal 13-ap.2 x86_64 {sha256} x86_64 {sha256}\n"),
        format!("OS minimal 13-ap.2 x86_64 {sha256} arm64 -\n"),
        format!("OS minimal 13-ap.2 x86_64 {sha256} arm64\n"),
        format!("{text}{text}"),
        format!("OS standard 13-ap.1 {sha256}\nOS standard 13-ap.2 {sha256}\n"),
    ] {
        assert!(ap::lock::Lock::read(&bad).is_err(), "{bad}");
    }
    let old = ap::lock::Lock::read(&format!("OS compositor 13-ap.2 {sha256}\n")).unwrap();
    assert_eq!(
        old.os[0].unsupported(Arch::X86_64).unwrap(),
        "OS compositor 13-ap.2 is older than 13-ap.3, the oldest image `ap` builds with. \
         Run `ap update` to lock the image `ap` pins"
    );
}

/// A commit the lockfile locks, which neither the store nor the download
/// cache holds, is fetched by its commit, even after its branch moved.
#[test]
fn a_locked_commit_missing_from_the_cache_is_fetched_by_its_commit() {
    let scratch = Scratch::new("repo-refetch");
    let mut remote = Remote::new(&scratch, "tools");
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));
    scratch.build(&dir, &[]);
    let locked = remote.head().to_string();
    remote.advance("three\n");
    let rm = scratch.ap(&dir, &["rm", "notes"]);
    assert_eq!(rm.status.code(), Some(0), "{}", stderr(&rm));
    common::seed_os(&scratch.store());
    fs::remove_dir_all(scratch.home.join(".cache/ap/git")).unwrap();
    let requests = remote.server.requests();

    let out = scratch.build(&dir, &[]);
    let label = format!("REPO {}", remote.url);
    assert!(
        layer_lines(&out).contains(&("built".to_string(), label.clone())),
        "{out}"
    );
    assert!(remote.server.requests() > requests);
    let image = layer_image(&scratch, "notes", &label);
    check_clone(
        &unpacked(&scratch, &image, "/home/agent/git/tools"),
        &remote.work,
        &locked,
    );
}

// spec(Sources): `ap build` fetches each source without credentials first.
#[test]
fn a_source_that_needs_credentials_fails_without_them_and_names_the_source() {
    let scratch = Scratch::new("repo-private");
    let remote = Remote::serve(&scratch, "secret", Access::Private);
    let marker = helper_ran(&scratch);
    let helper = format!(
        "[credential]\n\thelper = \"!f() {{ touch {}; echo username=u; echo password=p; }}; f\"\n",
        marker.display()
    );
    fs::write(scratch.home.join(".gitconfig"), &helper).unwrap();
    append(&scratch.system_config(), &helper);
    fs::write(
        scratch.home.join(".netrc"),
        "machine localhost login u password p\n",
    )
    .unwrap();
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));
    // Nor does the configuration of a repository the build runs in.
    common::repo::run(&dir, &["init", "-q"]);
    let helper = format!("!f() {{ touch {}; }}; f", marker.display());
    common::repo::run(&dir, &["config", "credential.helper", &helper]);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    // It asks for your git credentials, which the build didn't approve.
    let asked = format!("\n  CREDENTIALS {}\n", remote.url);
    assert!(message.contains(&asked), "{message}");
    assert!(!marker.exists(), "a credential helper ran");
    assert!(remote.server.requests() > 0);
    assert!(source_lines(&dir).is_empty());
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

/// A server that asks for a login gets none from the file that `NETRC` names,
/// and one that asks for a Kerberos ticket gets no second request. By
/// default, `git` makes one even when you have no ticket.
// spec(Sources): `ap build` fetches each source without credentials first.
#[test]
fn a_fetch_without_credentials_uses_neither_your_netrc_variable_nor_kerberos() {
    let sent = [
        ("repo-netrc-variable", Access::Private),
        ("repo-kerberos", Access::Kerberos),
    ]
    .map(|(name, access)| {
        let scratch = Scratch::new(name);
        let remote = Remote::serve(&scratch, "secret", access);
        let netrc = scratch.root.join("netrc");
        fs::write(&netrc, "machine localhost login u password p\n").unwrap();
        let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));
        let output = scratch.ap_with(&dir, &["build"], &[("NETRC", &netrc)]);
        assert_eq!(output.status.code(), Some(1));
        let message = stderr(&output);
        let asked = format!("\n  CREDENTIALS {}\n", remote.url);
        assert!(message.contains(&asked), "{message}");
        remote.server.authorizations()
    });
    assert_eq!(sent, [[None], [None]]);
}

/// The user and password that only the credential helper knows.
const USER: &str = "helper-user-3b1e";
const PASSWORD: &str = "helper-password-9c4d";

/// The `Authorization` header that signs in as [`USER`] with [`PASSWORD`].
const SIGNED_IN: &str = "Basic aGVscGVyLXVzZXItM2IxZTpoZWxwZXItcGFzc3dvcmQtOWM0ZA==";

/// A value that only the global git configuration holds.
const CONFIGURED: &str = "configured-value-71a8";

/// Writes a global git configuration into the test's home, with a credential
/// helper that gives [`USER`] and [`PASSWORD`], and [`CONFIGURED`]. It
/// returns the file the helper leaves when it gives them.
fn credential_helper(scratch: &Scratch) -> PathBuf {
    let marker = helper_ran(scratch);
    let helper = format!(
        "!f() {{ test \\\"$1\\\" = get || exit 0; touch {}; echo username={USER}; echo password={PASSWORD}; }}; f",
        marker.display()
    );
    fs::write(
        scratch.home.join(".gitconfig"),
        format!("[credential]\n\thelper = \"{helper}\"\n[apTest]\n\tvalue = {CONFIGURED}\n"),
    )
    .unwrap();
    marker
}

/// The file a test's credential helper, such as [`credential_helper`],
/// leaves when it runs.
fn helper_ran(scratch: &Scratch) -> PathBuf {
    scratch.root.join("helper-ran")
}

/// A git configuration that signs in to every host, with a header.
fn signed_in_header() -> String {
    format!("[http]\n\textraHeader = Authorization: {SIGNED_IN}\n")
}

/// Runs `ap build` in `dir` with no terminal and no `--approve`, so that it
/// can only use what you approved before.
fn build_unattended(scratch: &Scratch, dir: &Path) -> Output {
    scratch.ap_command(dir).arg("build").output().unwrap()
}

/// Rebuilds the agent in `dir` as [`build_unattended`] does, and fails the
/// test unless every layer is a hit.
#[track_caller]
fn all_hits(scratch: &Scratch, dir: &Path) {
    let output = build_unattended(scratch, dir);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(
        layer_lines(&out).iter().all(|(status, _)| status == "hit"),
        "{out}"
    );
}

/// Rebuilds the agent in `dir` as [`all_hits`] does, and fails the test
/// unless every layer is a hit, `server` saw no request, and no
/// credential helper ran.
fn rebuild_hits(scratch: &Scratch, dir: &Path, server: &common::git_server::GitServer) {
    let requests = server.requests();
    all_hits(scratch, dir);
    assert_eq!(server.requests(), requests, "a rebuild made a request");
    assert!(
        !helper_ran(scratch).exists(),
        "a rebuild ran the credential helper"
    );
}

// spec(Sources): A private source then uses your own git credentials: your ssh-agent and the credential helpers in your system and global git configuration.
// spec(Sources): They are used on your host, only during the build, and they never reach the guest.
// spec(Sources): A source that needs them is a [grant](#grants), because an Agentfile could otherwise copy your private code into its agent.
// spec(Grants): | Your git credentials, for sources that need them | `REPO`, `PLUGIN`, `SKILL`, `MCP` |
// spec(Grants): A grant widens when the Agentfile asks for anything in the table, other than network policy, that the approval doesn't hold, such as a new path, write access to an approved one, or a secret that becomes `visible`.
// spec(Sources): When the lockfile doesn't record that a source needs them, `ap build` finds out only when its fetch without them fails, and asks you for that grant then, before it uses them.
#[test]
fn a_private_source_uses_your_credential_helper_once_you_approve_it() {
    let scratch = Scratch::new("repo-credentials");
    let remote = Remote::serve(&scratch, "secret", Access::Password(SIGNED_IN));
    let marker = credential_helper(&scratch);
    let url = &remote.url;
    let dir = scratch.project("notes", &with_repo(&format!("REPO {url}\n")));
    let grant = format!("CREDENTIALS {url}\n");
    let signed_in = Some(SIGNED_IN.to_string());

    // A build that you don't approve them for fetches nothing with them.
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.contains(&format!("\n  {grant}")), "{message}");
    assert!(!marker.exists(), "a credential helper ran");
    assert!(remote.server.requests() > 0);
    assert!(
        remote.server.authorizations().iter().all(Option::is_none),
        "a request had credentials"
    );
    assert!(source_lines(&dir).is_empty());
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    // Once you do, the build fetches without them first, then with them.
    let first = remote.server.requests();
    let output = scratch.ap_granting(&dir, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(marker.exists(), "the credential helper didn't run");
    let sent = remote.server.authorizations();
    // The fetch without them is refused. Then git, with them, asks without
    // them, as it always does first, is refused, and signs in.
    assert_eq!(
        sent[first..first + 3],
        [None, None, signed_in.clone()],
        "{sent:?}"
    );
    assert_eq!(
        source_lines(&dir),
        [format!(
            "SOURCE {url} HEAD refs/heads/main {} credentials",
            remote.head()
        )]
    );
    let label = format!("REPO {url}");
    let image = layer_image(&scratch, "notes", &label);
    check_clone(
        &unpacked(&scratch, &image, "/home/agent/git/secret"),
        &remote.work,
        remote.head(),
    );
    // Nothing that the helper gave or your configuration holds reaches the
    // guest, nor the lockfile.
    let lockfile = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    for layer in &scratch.agent("notes").layers {
        if layer.instruction == "OS minimal" {
            continue;
        }
        let image = Layers::new(scratch.store()).get(&layer.digest).unwrap();
        for text in [USER, PASSWORD, CONFIGURED] {
            assert!(!holds(&image, text), "{} holds {text}", layer.instruction);
            assert!(!lockfile.contains(text), "the lockfile holds {text}");
        }
    }
    // `ap inspect` lists the grant.
    let inspect = scratch.ap(&dir, &["inspect", "notes"]);
    assert!(
        stdout(&inspect).contains(&format!("\n  {grant}")),
        "{}",
        stdout(&inspect)
    );
    let listed = scratch.ap(&dir, &["inspect", "--grants", "notes"]);
    assert!(stdout(&listed).contains(&grant), "{}", stdout(&listed));

    // A rebuild with nothing changed fetches nothing, and keeps the grant.
    fs::remove_file(&marker).unwrap();
    rebuild_hits(&scratch, &dir, &remote.server);
    let again = scratch.ap(&dir, &["inspect", "--grants", "notes"]);
    assert_eq!(stdout(&again), stdout(&listed));

    // A locked commit that neither the store nor the download cache holds
    // is fetched without credentials first, then with yours. A lock that
    // doesn't mark the source, such as one written while it was public,
    // gains the mark.
    let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    fs::write(
        dir.join("Agentfile.lock"),
        lock.replace(" credentials\n", "\n"),
    )
    .unwrap();
    let rm = scratch.ap(&dir, &["rm", "notes"]);
    assert_eq!(rm.status.code(), Some(0), "{}", stderr(&rm));
    common::seed_os(&scratch.store());
    fs::remove_dir_all(scratch.home.join(".cache/ap/git")).unwrap();
    let first = remote.server.requests();
    let output = scratch.ap_granting(&dir, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(marker.exists(), "the credential helper didn't run");
    let sent = remote.server.authorizations();
    // The fetch without them is refused. Then git, with them, asks without
    // them, as it always does first, is refused, and signs in.
    assert_eq!(
        sent[first..first + 3],
        [None, None, signed_in.clone()],
        "{sent:?}"
    );
    assert_eq!(
        fs::read_to_string(dir.join("Agentfile.lock")).unwrap(),
        lock
    );
    fs::remove_file(&marker).unwrap();

    // A rebuild that adds another private source asks again, and fetches
    // nothing with credentials until you approve them for it.
    let other = Remote::serve(&scratch, "hidden", Access::Password(SIGNED_IN));
    let both = with_repo(&format!("REPO {url}\nREPO {}\n", other.url));
    scratch.write_agentfile(&dir, &both);
    let output = build_unattended(&scratch, &dir);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let wider = format!(
        "asks for more than you approved:\n  CREDENTIALS {}\n",
        other.url
    );
    assert!(message.contains(&wider), "{message}");
    assert!(!marker.exists(), "a credential helper ran");
    assert!(other.server.authorizations().iter().all(Option::is_none));
    let output = scratch.ap_granting(&dir, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(1));
    assert!(!marker.exists(), "a credential helper ran");
    let more = format!("CREDENTIALS {}\n", other.url);
    let output = scratch.ap_granting(&dir, &["build"], &[], &format!("{grant}{more}"));
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(other.server.authorizations().contains(&signed_in));
}

/// What your credentials fetched is kept apart, so neither another source
/// that names its commit nor the same source without the grant takes it from
/// the download cache or the store.
// spec(Sources): A source that needs them is a [grant](#grants), because an Agentfile could otherwise copy your private code into its agent.
// spec(Sources): The lockfile records it, so a later build asks before it fetches.
#[test]
fn what_your_credentials_fetched_reaches_no_source_without_the_grant() {
    let scratch = Scratch::new("repo-credentials-apart");
    let remote = Remote::serve(&scratch, "secret", Access::Password(SIGNED_IN));
    let marker = credential_helper(&scratch);
    let url = &remote.url;
    let dir = scratch.project("notes", &with_repo(&format!("REPO {url}\n")));
    let grant = format!("CREDENTIALS {url}\n");
    let output = scratch.ap_granting(&dir, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    fs::remove_file(&marker).unwrap();

    let commit = remote.head();
    let elsewhere = format!("https://localhost:1/copy.git@{commit}");
    let other = scratch.project("other", &with_repo(&format!("REPO {elsewhere}\n")));
    let output = scratch.ap(&other, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("localhost:1"),
        "{}",
        stderr(&output)
    );

    // A lock that marks the source asks for the grant before it fetches,
    // even though the store holds the layer.
    let copy = scratch.project("copy", &with_repo(&format!("REPO {url}\n")));
    let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    assert!(lock.contains(" credentials\n"), "{lock}");
    fs::write(copy.join("Agentfile.lock"), &lock).unwrap();
    let requests = remote.server.requests();
    let output = scratch.ap(&copy, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains(&format!("\n  {grant}")),
        "{}",
        stderr(&output)
    );
    assert_eq!(
        remote.server.requests(),
        requests,
        "it fetched before it asked"
    );

    // A lock that doesn't mark it can't take the layer from the store.
    let unmarked = lock.replace(" credentials\n", "\n");
    fs::write(copy.join("Agentfile.lock"), unmarked).unwrap();
    let output = scratch.ap(&copy, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains(&format!("\n  {grant}")),
        "{}",
        stderr(&output)
    );
    assert!(remote.server.requests() > requests);
    assert!(!marker.exists(), "a credential helper ran");
    let built: Vec<String> = (scratch.agents().list().unwrap().agents.into_iter())
        .map(|agent| agent.name)
        .collect();
    assert_eq!(built, ["notes"]);
}

/// Your `~/.netrc`, and a header that your system or global configuration
/// sends.
// spec(Sources): With your credentials, `git` also reads the rest of your system and global configuration and your `~/.netrc`, as it always does.
#[test]
fn a_private_source_signs_in_from_your_netrc_or_configuration_once_you_approve_it() {
    let netrc = format!("machine localhost login {USER} password {PASSWORD}\n");
    let header = signed_in_header();
    signs_in_with("repo-netrc", |scratch| scratch.home.join(".netrc"), &netrc);
    signs_in_with(
        "repo-header",
        |scratch| scratch.home.join(".gitconfig"),
        &header,
    );
    signs_in_with("repo-system-header", Scratch::system_config, &header);
}

/// A credential helper that only your system configuration names, as
/// Xcode's and Homebrew's git name `osxkeychain`.
// spec(Sources): A private source then uses your own git credentials: your ssh-agent and the credential helpers in your system and global git configuration.
#[test]
fn a_private_source_uses_the_credential_helper_in_your_system_configuration() {
    let helper = format!(
        "[credential]\n\thelper = \"!f() {{ echo username={USER}; echo password={PASSWORD}; }}; f\"\n"
    );
    signs_in_with("repo-system-helper", Scratch::system_config, &helper);
}

/// The helper gives nothing unless both hold.
// spec(Sources): With them, a credential helper finds git's own programs on its `PATH`, and not where `git --exec-path` says.
#[test]
fn a_credential_helper_finds_the_programs_of_git_on_its_path() {
    let helper = format!(
        "[credential]\n\thelper = \"!f() {{ command -v git-remote-https > /dev/null || exit 1; \
         test ! -e $(git --exec-path)/git-remote-https || exit 1; \
         echo username={USER}; echo password={PASSWORD}; }}; f\"\n"
    );
    signs_in_with(
        "repo-helper-path",
        |scratch| scratch.home.join(".gitconfig"),
        &helper,
    );
}

/// Checks that a build signs in with what `text`, at the end of the file
/// that `file` names, gives, once you approve your git credentials, and not
/// before.
fn signs_in_with(name: &str, file: impl Fn(&Scratch) -> PathBuf, text: &str) {
    let scratch = Scratch::new(name);
    let remote = Remote::serve(&scratch, "secret", Access::Password(SIGNED_IN));
    append(&file(&scratch), text);
    let url = &remote.url;
    let dir = scratch.project("notes", &with_repo(&format!("REPO {url}\n")));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(remote.server.authorizations().iter().all(Option::is_none));
    let grant = format!("CREDENTIALS {url}\n");
    let output = scratch.ap_granting(&dir, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        (remote.server.authorizations()).contains(&Some(SIGNED_IN.to_string())),
        "{:?}",
        remote.server.authorizations()
    );
}

/// A remote that refuses a fetch for a reason other than credentials fails
/// the build, and isn't asked again with them, even when you approved them.
#[test]
fn a_remote_that_refuses_for_another_reason_is_not_asked_with_credentials() {
    let scratch = Scratch::new("repo-forbidden");
    let remote = Remote::serve(&scratch, "secret", Access::Forbidden);
    let marker = credential_helper(&scratch);
    let url = &remote.url;
    let dir = scratch.project("notes", &with_repo(&format!("REPO {url}\n")));
    let output = scratch.ap_granting(&dir, &["build"], &[], &format!("CREDENTIALS {url}\n"));
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(
        message.contains(url.as_str()) && message.contains("403"),
        "{message}"
    );
    assert!(!marker.exists(), "a credential helper ran");
    assert_eq!(remote.server.authorizations(), [None]);
    assert!(source_lines(&dir).is_empty());
}

/// A source whose server redirects to a private repository on another host
/// gets none of your credentials for that host, even once you approve them
/// for the source, and even when your configuration follows every redirect,
/// or the source's own. A source pinned to a commit skips `git ls-remote`,
/// and `git fetch` follows no redirect either.
// spec(Sources): With them, `git` follows no redirect, so they reach only the host of the source you approved them for.
// spec(Sources): With them, a source whose server redirects fails with an error that says so.
#[test]
fn a_source_that_redirects_gets_none_of_your_credentials() {
    let scratch = Scratch::new("repo-redirect");
    let private = Remote::serve(&scratch, "secret", Access::Password(SIGNED_IN));
    let empty = scratch.root.join("redirects");
    fs::create_dir_all(&empty).unwrap();
    let redirect = git_server(&empty, Access::Redirect(private.server.port));
    let marker = credential_helper(&scratch);
    let url = redirect.url("secret.git");
    let follow = "\tfollowRedirects = true\n";
    append(
        &scratch.home.join(".gitconfig"),
        &format!("[http]\n{follow}[http \"{url}\"]\n{follow}"),
    );
    let pinned = format!("{url}@{}", private.head());
    for (source, what) in [(url.as_str(), "ls-remote"), (&pinned, "fetch")] {
        let dir = scratch.project("notes", &with_repo(&format!("REPO {source}\n")));
        let requests = redirect.requests();
        let output = scratch.ap_granting(&dir, &["build"], &[], &format!("CREDENTIALS {url}\n"));
        assert!(redirect.requests() > requests);
        assert!(
            private.server.authorizations().iter().all(Option::is_none),
            "{:?}",
            private.server.authorizations()
        );
        assert!(!marker.exists(), "a credential helper ran");
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        let message = stderr(&output);
        assert!(message.starts_with("Agentfile:3: "), "{message}");
        let redirected = format!("git {what} failed, because the source redirected");
        assert!(
            message.contains(url.as_str()) && message.contains(&redirected),
            "{message}"
        );
        assert!(source_lines(&dir).is_empty());
        assert!(scratch.agents().list().unwrap().agents.is_empty());
    }
}

/// A source whose server names a URI on another host for a file gets none
/// of your credentials for that host, even when your configuration lets
/// `git` download packs from such a URI. The source's own server then sends
/// everything.
// spec(Sources): With them, `git` downloads nothing from another host that the source names, whatever your configuration says, so a source that leaves out objects for that host to send fails.
#[test]
fn a_source_that_names_a_packfile_uri_gets_none_of_your_credentials() {
    let scratch = Scratch::new("repo-packfile-uri");
    let (source, other) = private_source_and_other_host(&scratch, Access::Password(SIGNED_IN));
    name_packfile_uri(&source, &other);
    append(
        &scratch.home.join(".gitconfig"),
        "[fetch]\n\turiProtocols = https\n",
    );
    let asked = fetch_with_plain_git(&scratch, &source, &other);

    let url = &source.url;
    let dir = scratch.project("notes", &with_repo(&format!("REPO {url}\n")));
    let output = scratch.ap_granting(&dir, &["build"], &[], &format!("CREDENTIALS {url}\n"));
    assert_eq!(other.authorizations(), asked);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let image = layer_image(&scratch, "notes", &format!("REPO {url}"));
    check_clone(
        &unpacked(&scratch, &image, "/home/agent/git/secret"),
        &source.work,
        source.head(),
    );
}

/// A server can name such a URI to a `git` that didn't ask for one, whatever
/// your configuration says, and `git` downloads it all the same.
// spec(Sources): With them, `git` downloads nothing from another host that the source names, whatever your configuration says, so a source that leaves out objects for that host to send fails.
#[test]
fn a_source_that_insists_on_a_packfile_uri_gets_none_of_your_credentials() {
    let scratch = Scratch::new("repo-packfile-uri-unasked");
    let (source, other) = private_source_and_other_host(&scratch, Access::PackfileUris(SIGNED_IN));
    name_packfile_uri(&source, &other);
    let asked = fetch_with_plain_git(&scratch, &source, &other);

    let url = &source.url;
    let dir = scratch.project("notes", &with_repo(&format!("REPO {url}\n")));
    let output = scratch.ap_granting(&dir, &["build"], &[], &format!("CREDENTIALS {url}\n"));
    assert_eq!(other.authorizations(), asked);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let message = stderr(&output);
    assert!(
        message.contains(url.as_str()) && message.contains("named a URI to download them from"),
        "{message}"
    );
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

/// A `:` in the path of your download cache would split the directory that
/// keeps `git` from such a URI in two, so `git` fetches nothing there.
// spec(Sources): With them, a fetch fails with an error when the path of your cache directory contains a `:`.
#[test]
fn a_cache_path_with_a_colon_gives_no_host_your_credentials() {
    let scratch = Scratch::new("repo-cache-colon");
    let (source, other) = private_source_and_other_host(&scratch, Access::PackfileUris(SIGNED_IN));
    name_packfile_uri(&source, &other);
    let url = &source.url;
    let pinned = format!("{url}@{}", source.head());
    let dir = scratch.project("notes", &with_repo(&format!("REPO {pinned}\n")));
    let cache = scratch.root.join("ca:che");
    let output = scratch.ap_granting(
        &dir,
        &["build"],
        &[("XDG_CACHE_HOME", &cache)],
        &format!("CREDENTIALS {url}\n"),
    );
    assert_eq!(other.authorizations(), []);
    assert!(source.server.authorizations().iter().all(Option::is_none));
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let message = stderr(&output);
    assert!(
        message.contains(&format!("{}/ap contains a `:`", cache.display())),
        "{message}"
    );
}

/// Configures `source` to name a URI on `other` for its `README.md`.
fn name_packfile_uri(source: &Remote, other: &common::git_server::GitServer) {
    let blob = common::repo::run(&source.bare, &["rev-parse", "HEAD:README.md"]);
    let pack = "0".repeat(40);
    let uri = format!("{blob} {pack} {}", other.url("readme.pack"));
    // Git's server names a URI only to a client that takes its whole answer
    // in a sideband.
    for (name, value) in [
        ("uploadpack.blobPackfileUri", uri.as_str()),
        ("uploadpack.allowSidebandAll", "true"),
    ] {
        common::repo::run(&source.bare, &["config", name, value]);
    }
}

/// Fetches `source` with your configuration and a `git` that `ap` doesn't
/// run, checks that it asked `other` once, with your credentials, and
/// returns what it sent.
fn fetch_with_plain_git(
    scratch: &Scratch,
    source: &Remote,
    other: &common::git_server::GitServer,
) -> Vec<Option<String>> {
    let plain = scratch.root.join("plain.git");
    let init = ["init", "-q", "--bare", plain.to_str().unwrap()];
    common::repo::run(&scratch.root, &init);
    let output = Command::new(scratch.root.join("bin/git"))
        .arg("--git-dir")
        .arg(&plain)
        .args(["fetch", "-q", "--", &source.url, source.head()])
        .env_clear()
        .env("HOME", &scratch.home)
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_SSL_CAINFO", common::certificate(&scratch.root))
        .output()
        .unwrap();
    let asked = other.authorizations();
    assert_eq!(asked, [Some(SIGNED_IN.to_string())], "{}", stderr(&output));
    asked
}

/// A source whose server names another host as a promisor remote, which has
/// the objects that the source leaves out, gets none of your credentials
/// for that host, even when your configuration accepts it. The server sends
/// a delta without its base, which `git` would ask that host for. A `git`
/// too old to accept a remote that a server names asks it for nothing.
// spec(Sources): With them, `git` downloads nothing from another host that the source names, whatever your configuration says, so a source that leaves out objects for that host to send fails.
#[test]
fn a_source_that_names_a_promisor_remote_gets_none_of_your_credentials() {
    let scratch = Scratch::new("repo-promisor-remote");
    let (mut source, other) = private_source_and_other_host(&scratch, Access::Password(SIGNED_IN));
    append(
        &scratch.home.join(".gitconfig"),
        &format!("[promisor]\n\tacceptFromServerUrl = {}\n", other.url("*")),
    );
    for (name, value) in [
        ("remote.other.url", other.url("objects.git").as_str()),
        ("remote.other.promisor", "true"),
        ("promisor.advertise", "true"),
    ] {
        common::repo::run(&source.bare, &["config", name, value]);
    }
    // Long enough that git sends the second as a delta of the first.
    let lines: String = (0..1000).map(|line| format!("{line}\n")).collect();
    let before = source.advance(&lines);
    let after = source.advance(&format!("{lines}more\n"));
    let hook = scratch.root.join("pack-objects");
    let thin = format!(
        "cat > /dev/null\nprintf '%s\\n' {after} ^{before} |\n  \
         git --git-dir='{}/.git' pack-objects -q --revs --thin --stdout\n",
        source.work.display()
    );
    fs::write(&hook, thin).unwrap();
    fs::write(
        scratch.root.join("served/gitconfig"),
        format!("[uploadpack]\n\tpackObjectsHook = sh {}\n", hook.display()),
    )
    .unwrap();

    let url = &source.url;
    // Pinned to a commit, because `git ls-remote` outside a repository
    // crashes with this configuration.
    let dir = scratch.project("notes", &with_repo(&format!("REPO {url}@{after}\n")));
    let output = scratch.ap_granting(&dir, &["build"], &[], &format!("CREDENTIALS {url}\n"));
    assert_eq!(other.authorizations(), []);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let message = stderr(&output);
    assert!(
        message.contains(url.as_str()) && message.contains("unresolved delta"),
        "{message}"
    );
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

/// A source whose server lets `access` fetch, and a server on another host
/// that it can name, which has nothing to send. Your global git
/// configuration signs in to any host.
fn private_source_and_other_host(
    scratch: &Scratch,
    access: Access,
) -> (Remote, common::git_server::GitServer) {
    let source = Remote::serve(scratch, "secret", access);
    let empty = scratch.root.join("other");
    fs::create_dir_all(&empty).unwrap();
    let other = git_server(&empty, Access::Public);
    append(&scratch.home.join(".gitconfig"), &signed_in_header());
    (source, other)
}

/// A source that your configuration rewrites to another URL follows no
/// redirect from there either, even when your configuration follows every
/// redirect from that URL. The fetch without your credentials reads no
/// configuration, so it asks the source as the Agentfile names it.
// spec(Sources): With them, `git` follows no redirect, so they reach only the host of the source you approved them for.
#[test]
fn a_source_that_your_configuration_rewrites_follows_no_redirect() {
    let scratch = Scratch::new("repo-rewritten-redirect");
    let private = Remote::serve(&scratch, "secret", Access::Password(SIGNED_IN));
    let empty = scratch.root.join("redirects");
    fs::create_dir_all(&empty).unwrap();
    let named = git_server(&empty, Access::Private);
    let redirect = git_server(&empty, Access::Redirect(private.server.port));
    let marker = credential_helper(&scratch);
    let (from, to) = (named.url(""), redirect.url(""));
    append(
        &scratch.home.join(".gitconfig"),
        &format!(
            "[url \"{to}\"]\n\tinsteadOf = {from}\n[http \"{to}\"]\n\tfollowRedirects = true\n"
        ),
    );
    let url = named.url("secret.git");
    let pinned = format!("{url}@{}", private.head());
    for source in [&url, &pinned] {
        let dir = scratch.project("notes", &with_repo(&format!("REPO {source}\n")));
        let requests = redirect.requests();
        let output = scratch.ap_granting(&dir, &["build"], &[], &format!("CREDENTIALS {url}\n"));
        assert!(redirect.requests() > requests, "{}", stderr(&output));
        assert_eq!(private.server.authorizations(), []);
        assert!(!marker.exists(), "a credential helper ran");
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert!(
            stderr(&output).contains("because the source redirected"),
            "{}",
            stderr(&output)
        );
    }
}

// spec(Sources): A private source then uses your own git credentials: your ssh-agent and the credential helpers in your system and global git configuration.
// spec(Sources): With them, `ssh` signs in only with your ssh-agent, and reads none of your ssh configuration.
#[test]
fn a_private_ssh_source_uses_your_ssh_agent_once_you_approve_it() {
    let scratch = Scratch::new("repo-ssh-agent");
    let remote = Remote::new(&scratch, "tools");
    // An `ssh` that refuses a client that may not use an agent, as a host
    // does for a private repository, and otherwise runs git's command here.
    // It sits beside the `git` of [`Scratch::new`], on the `PATH` it has.
    let log = scratch.root.join("ssh.log");
    let ssh = scratch.root.join("bin/ssh");
    fs::write(
        &ssh,
        format!(
            "#!/bin/sh\n\
             echo \"agent=${{SSH_AUTH_SOCK:-}} $*\" >> {}\n\
             case \"$* \" in *IdentityAgent=none*) agent= ;; *) agent=$SSH_AUTH_SOCK ;; esac\n\
             if [ -z \"$agent\" ]; then echo 'git@localhost: Permission denied (publickey).' >&2; exit 255; fi\n\
             for command; do :; done\n\
             exec sh -c \"git ${{command#git-}}\"\n",
            log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let socket = scratch.root.join("agent.sock");
    let env = [("SSH_AUTH_SOCK", socket.as_path())];
    let url = format!("ssh://localhost{}", remote.bare.display());
    let dir = scratch.project("notes", &with_repo(&format!("REPO {url}\n")));

    let output = scratch.ap_granting(&dir, &["build"], &env, "");
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(
        message.contains(&format!("\n  CREDENTIALS {url}\n")),
        "{message}"
    );
    let tries = fs::read_to_string(&log).unwrap();
    assert!(
        tries.lines().all(|line| line.starts_with("agent= ")),
        "{tries}"
    );

    let grant = format!("CREDENTIALS {url}\n");
    fs::remove_file(&log).unwrap();
    let output = scratch.ap_granting(&dir, &["build"], &env, &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let tries = fs::read_to_string(&log).unwrap();
    let tries: Vec<&str> = tries.lines().collect();
    assert!(tries[0].starts_with("agent= "), "{tries:?}");
    let with = format!("agent={} ", socket.display());
    let used = tries.iter().find(|line| line.starts_with(&with));
    let used = used.unwrap_or_else(|| panic!("no try used your agent: {tries:?}"));
    // Only your agent signs in, with no key file or configuration of yours.
    assert!(used.contains("IdentityFile=none"), "{used}");
    assert!(used.contains("-F /dev/null"), "{used}");
    assert!(!used.contains("IdentityAgent=none"), "{used}");
    let image = layer_image(&scratch, "notes", &format!("REPO {url}"));
    check_clone(
        &unpacked(&scratch, &image, "/home/agent/git/tools"),
        &remote.work,
        remote.head(),
    );
}

/// Gives the remote `refs` more refs, and the `git` that `ap` starts a 32nd
/// of the memory that `ap` gives it, so that a ref here stands for 32.
#[cfg(target_os = "linux")]
fn list_refs(scratch: &Scratch, remote: &Remote, refs: u32) {
    use std::io::{BufWriter, Write};

    let git = scratch.root.join("bin/git");
    let script = fs::read_to_string(&git).unwrap();
    let scaled = "#!/bin/sh\n[ \"$(ulimit -Hd)\" = 3145728 ] && ulimit -d 98304\n";
    fs::write(&git, script.replacen("#!/bin/sh\n", scaled, 1)).unwrap();

    let packed = remote.bare.join("packed-refs");
    let before = fs::read_to_string(&packed).unwrap();
    let (header, own) = before.split_once('\n').unwrap();
    assert!(header.contains("sorted") && own.contains(" refs/heads/"));
    let head = remote.head();
    let mut file = BufWriter::new(fs::File::create(&packed).unwrap());
    writeln!(file, "{header}").unwrap();
    for change in 0..refs {
        writeln!(file, "{head} refs/changes/{change:08}/1").unwrap();
    }
    file.write_all(own.as_bytes()).unwrap();
    file.flush().unwrap();
}

/// A remote lists as many refs as 19 million here to a `git` that asks which
/// commit a ref names. A server that speaks only git's first protocol, over
/// `ssh`, lists them to one that fetches a commit too.
// spec(Sources): On Linux, `git` holds no more than 3 GiB of data in memory for a source, and neither does any program that it starts.
// spec(Sources): A source that needs more, such as one that lists 100 million refs, fails with an error that says so.
#[cfg(target_os = "linux")]
#[test]
fn the_refs_a_source_lists_can_t_use_up_the_memory() {
    let scratch = Scratch::new("repo-refs-too-many");
    let remote = Remote::new(&scratch, "tools");
    list_refs(&scratch, &remote, 600_000);
    let limit = scratch.root.join("limit");
    let ssh = scratch.root.join("bin/ssh");
    fs::write(
        &ssh,
        format!(
            "#!/bin/sh\n\
             ulimit -Hd > {}\n\
             unset GIT_PROTOCOL\n\
             for command; do :; done\n\
             exec sh -c \"git ${{command#git-}}\"\n",
            limit.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let first = format!("ssh://localhost{}", remote.bare.display());
    let pinned = format!("{first}@{}", remote.head());
    for (url, source, what) in [
        (&remote.url, &remote.url, "ls-remote"),
        (&first, &pinned, "fetch"),
    ] {
        let dir = scratch.project("notes", &with_repo(&format!("REPO {source}\n")));
        let output = scratch.ap_granting(&dir, &["build"], &[], "");
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{message}");
        let failed = format!(
            "Agentfile:3: {url}: git {what} failed, because it ran out of memory, and may have at most 3 GiB: "
        );
        assert!(message.starts_with(&failed), "{message}");
        assert!(source_lines(&dir).is_empty());
    }
    // What `git` starts has its limit.
    assert_eq!(fs::read_to_string(&limit).unwrap(), "98304\n");
}

/// In December 2026, chromium/src listed 10.4 million refs, the most of the
/// repositories that were counted. This one lists as many as 10.5 million.
#[cfg(target_os = "linux")]
#[test]
fn a_source_with_as_many_refs_as_the_largest_still_builds() {
    let scratch = Scratch::new("repo-refs-many");
    let remote = Remote::new(&scratch, "tools");
    list_refs(&scratch, &remote, 328_125);
    let url = &remote.url;
    let dir = scratch.project("notes", &with_repo(&format!("REPO {url}\n")));
    let output = scratch.ap_granting(&dir, &["build"], &[], "");
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let image = layer_image(&scratch, "notes", &format!("REPO {url}"));
    check_clone(
        &unpacked(&scratch, &image, "/home/agent/git/tools"),
        &remote.work,
        remote.head(),
    );
}

// spec(Sources): It allows `git` only the `https` and `ssh` transports, and `git` checks nothing out and runs no hook.
#[test]
fn git_fetches_only_over_https_or_ssh_into_a_bare_repository_and_runs_no_hook() {
    let scratch = Scratch::new("repo-transports");
    let remote = Remote::new(&scratch, "tools");
    let file = format!("file://localhost{}", remote.bare.display());
    let dir = scratch.project("files", &with_repo(&format!("REPO {file}\n")));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains(&file), "{message}");
    assert!(message.contains("not allowed"), "{message}");

    // Your own configuration can't give git a hook to run.
    let hooks = scratch.root.join("hooks");
    fs::create_dir_all(&hooks).unwrap();
    let marker = scratch.root.join("hook-ran");
    for hook in [
        "reference-transaction",
        "post-checkout",
        "post-index-change",
    ] {
        let path = hooks.join(hook);
        fs::write(&path, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }
    fs::write(
        scratch.home.join(".gitconfig"),
        format!("[core]\n\thooksPath = {}\n", hooks.display()),
    )
    .unwrap();
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));
    // Nor can the configuration of a repository the build runs in, which
    // would send git elsewhere.
    common::repo::run(&dir, &["init", "-q"]);
    let elsewhere = "url.https://localhost:1/.insteadOf";
    let origin = format!("https://localhost:{}/", remote.server.port);
    common::repo::run(&dir, &["config", elsewhere, &origin]);
    common::repo::run(&dir, &["config", "core.hooksPath", hooks.to_str().unwrap()]);
    scratch.build(&dir, &[]);
    assert!(!marker.exists(), "a hook ran");
    let fetched = scratch.home.join(".cache/ap/git");
    let entries: Vec<PathBuf> = fs::read_dir(&fetched)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1, "{entries:?}");
    for entry in entries {
        let bare = common::repo::run(&entry, &["rev-parse", "--is-bare-repository"]);
        assert_eq!(bare, "true", "{}", entry.display());
        assert!(!entry.join("README.md").exists());
    }
}

// spec(Host requirements): With no `git` on your host, a build with a remote source (see [Sources](#sources)) fails and says that it needs `git`.
#[test]
fn a_build_with_a_remote_source_and_no_git_says_it_needs_git() {
    let scratch = Scratch::new("repo-no-git");
    let empty = scratch.root.join("no-programs");
    fs::create_dir_all(&empty).unwrap();
    let dir = scratch.project("notes", &with_repo("REPO https://localhost:1/tools.git\n"));
    let output = scratch.ap_with(&dir, &["build"], &[("PATH", &empty)]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("needs `git`"), "{message}");
}

// spec(Build): **No compiler.** `ap build` never invokes a compiler.
// spec(Build): An Agentfile with no remote source needs nothing beyond the `ap` binary to build (see [Host requirements](#host-requirements)).
#[test]
fn a_build_with_no_remote_source_needs_nothing_on_its_path() {
    let scratch = Scratch::new("no-program");
    let empty = scratch.root.join("no-programs");
    fs::create_dir_all(&empty).unwrap();
    let dir = scratch.project("plain", "AGENT claude:2.1.3\nOS minimal\nADD ./data\n");
    fs::write(dir.join("data"), "one").unwrap();
    let output = scratch.ap_with(&dir, &["build"], &[("PATH", &empty)]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    // The image is the layers the build printed, and the store holds them
    // and nothing else.
    let printed: Vec<String> = (layer_lines(&stdout(&output)).into_iter())
        .map(|(_, label)| label)
        .collect();
    let layers = scratch.agent("plain").layers;
    let recorded: Vec<&str> = layers
        .iter()
        .map(|layer| layer.instruction.as_str())
        .collect();
    assert_eq!(printed, recorded);
    let mut digests: Vec<&str> = layers.iter().map(|layer| layer.digest.as_str()).collect();
    digests.sort();
    assert_eq!(scratch.layer_files(), digests);
}

// spec(Paths): Two destinations where one equals or contains the other are an error, whichever instructions they come from.
#[test]
fn two_repos_with_one_name_fail_before_any_fetch() {
    let scratch = Scratch::new("repo-one-name");
    let first = Remote::new(&scratch, "tools");
    let dir = scratch.project(
        "notes",
        &with_repo(&format!(
            "REPO {}\nREPO https://localhost:1/other/tools\n",
            first.url
        )),
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:4: "), "{message}");
    assert!(message.contains("destination"), "{message}");
    assert_eq!(first.server.requests(), 0);
}

/// The commit of a Forgejo page's branch, though a tag has its name, and of
/// a GitLab page, whose repository is fetched from its URL with `.git`.
// spec(Sources): | Forgejo | `https://<host>/<owner>/<repo>/src/branch/<ref>/<subdirectory>`, where `branch`, `tag`, or `commit` says what the ref is |
// spec(Sources): `ap build` fetches a GitLab page's repository from its URL with `.git` at the end, because GitLab redirects the URL without it.
#[test]
fn a_forge_page_resolves_to_the_commit_it_shows() {
    let scratch = Scratch::new("repo-pages");
    let forgejo = Remote::serve_at(&scratch, "team/forgejo", Access::Public, |_| {});
    let [first, second] = [&forgejo.commits[0], &forgejo.commits[1]];
    common::repo::run(&forgejo.bare, &["tag", "main", first]);
    let gitlab = Remote::serve_at(&scratch, "team/gitlab.git", Access::Public, |_| {});
    let page = gitlab.url.strip_suffix(".git").unwrap();
    let url = &forgejo.url;
    let dir = scratch.project(
        "notes",
        &with_repo(&format!(
            "REPO {url}/src/branch/main ~/branch\nREPO {url}/src/tag/main ~/tag\n\
             REPO {url}/src/commit/{first} ~/commit\nREPO {page}/-/tree/main ~/gitlab\n"
        )),
    );
    scratch.build(&dir, &[]);
    assert_eq!(
        source_lines(&dir),
        [
            format!("SOURCE {url} refs/heads/main refs/heads/main {second}"),
            format!("SOURCE {url} refs/tags/main refs/tags/main {first}"),
            format!("SOURCE {url} {first} - {first}"),
            format!("SOURCE {page}.git main refs/heads/main {}", gitlab.head()),
        ]
    );
}

/// A branch, an annotated tag, and a commit each resolve to the commit they
/// name. A ref that names nothing fails, and the error names the source.
// spec(REPO): When that names no branch, the clone's `HEAD` is detached at the commit.
#[test]
fn a_ref_resolves_to_the_commit_it_names() {
    let scratch = Scratch::new("repo-refs");
    let remote = Remote::new(&scratch, "tools");
    let [first, second] = [&remote.commits[0], &remote.commits[1]];
    let tag = ["tag", "-a", "-m", "v1", "v1", first.as_str()];
    common::repo::run(&remote.bare, &tag);
    // A branch name that git's configuration would read as a comment.
    common::repo::run(&remote.bare, &["branch", "odd#name", first.as_str()]);
    let url = &remote.url;
    let dir = scratch.project(
        "notes",
        &with_repo(&format!(
            "REPO {url}@main ~/branch\nREPO {url}@v1 ~/tag\nREPO {url}@{first} ~/commit\n\
             REPO {url}@odd#name ~/odd\n"
        )),
    );
    scratch.build(&dir, &[]);
    assert_eq!(
        source_lines(&dir),
        [
            format!("SOURCE {url} main refs/heads/main {second}"),
            format!("SOURCE {url} v1 refs/tags/v1 {first}"),
            format!("SOURCE {url} {first} - {first}"),
            format!("SOURCE {url} odd#name refs/heads/odd#name {first}"),
        ]
    );
    let odd = layer_image(&scratch, "notes", &format!("REPO {url}@odd#name ~/odd"));
    let odd = unpacked(&scratch, &odd, "/home/agent/odd");
    assert_eq!(
        common::repo::run(&odd, &["rev-parse", "@{upstream}"]),
        *first
    );
    for (at, commit, branch) in [
        ("branch", second, Some("refs/heads/main")),
        ("tag", first, None),
        ("commit", first, None),
    ] {
        let image = layer_image(
            &scratch,
            "notes",
            &format!(
                "REPO {url}@{} ~/{at}",
                match at {
                    "branch" => "main".to_string(),
                    "tag" => "v1".to_string(),
                    _ => first.clone(),
                }
            ),
        );
        let repo = unpacked(&scratch, &image, &format!("/home/agent/{at}"));
        check_clone(&repo, &remote.work, commit);
        let symbolic = common::repo::git(&repo)
            .args(["symbolic-ref", "-q", "HEAD"])
            .output()
            .unwrap();
        let symbolic = String::from_utf8(symbolic.stdout).unwrap();
        assert_eq!(symbolic.trim(), branch.unwrap_or(""), "{at}");
    }

    let dir = scratch.project("nothing", &with_repo(&format!("REPO {url}@nope\n")));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(
        message.contains(url.as_str()) && message.contains("`nope`"),
        "{message}"
    );

    // A commit the remote doesn't have fails, and the lock doesn't record it.
    let absent = "0123456789abcdef0123456789abcdef01234567";
    let dir = scratch.project("absent", &with_repo(&format!("REPO {url}@{absent}\n")));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains(url.as_str()), "{message}");
    assert!(source_lines(&dir).is_empty());
}

// spec(REPO): A source with a subdirectory is an error, because `REPO` clones a whole repository.
#[test]
fn a_repo_source_with_a_subdirectory_fails() {
    let scratch = Scratch::new("repo-subdirectory");
    let dir = scratch.project("notes", &with_repo("REPO jgabor/agent-plus/crates\n"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("subdirectory"), "{message}");
}

/// Makes a git repository at `work` whose first commit holds what
/// [`fill_tools`] adds, and `README.md`, and whose second changes
/// `README.md`. Returns the commits, oldest first.
fn local_repo(work: &Path) -> [String; 2] {
    fs::create_dir_all(work).unwrap();
    common::repo::run(work, &["init", "-q"]);
    fill_tools(work);
    let first = common::repo::commit(work, "README.md", "one\n", "one");
    [
        first,
        common::repo::commit(work, "README.md", "two\n", "two"),
    ]
}

/// The repository that the line `line` of the agent `notes` put at `at`.
fn cloned(scratch: &Scratch, line: &str, at: &str) -> PathBuf {
    let image = layer_image(scratch, "notes", line);
    unpacked(scratch, &image, at)
}

/// Whether `git` finds a ref or setting that `args` ask for in `repo`.
fn finds(repo: &Path, args: &[&str]) -> bool {
    let output = common::repo::git(repo).args(args).output().unwrap();
    output.status.success()
}

/// The clone of a local repository is its commit, whole, with none of what
/// the working tree and the index hold beside it. No `git` makes it.
// spec(Sources): In a `REPO`, a local path is a git repository, and `ap build` clones a commit of it instead (see [REPO](#repo)).
// spec(REPO): `REPO` clones the commit that a local repository's `HEAD` names when `ap build` runs.
// spec(REPO): What you haven't committed stays behind.
// spec(REPO): The clone is on the branch that the ref names, or that a local repository's `HEAD` names.
// spec(REPO): When that names no branch, the clone's `HEAD` is detached at the commit.
// spec(REPO): The clone of a local repository has no `origin`, because the agent can't reach a path on your host.
// spec(REPO): In the guest, the repository belongs to the user `agent`.
// spec(REPO): By default, `REPO` stores only the pinned commit (depth 1), leaves Git LFS pointers unresolved, and does not fetch submodules.
// spec(Build): An Agentfile with no remote source needs nothing beyond the `ap` binary to build (see [Host requirements](#host-requirements)).
#[test]
fn a_local_repo_is_the_commit_its_head_names() {
    let scratch = Scratch::new("local-repo");
    let dir = scratch.project("notes", &with_repo("REPO ./tools\n"));
    let work = dir.join("tools");
    let [_, head] = local_repo(&work);
    fs::write(work.join("README.md"), "changed\n").unwrap();
    fs::write(work.join("staged"), "staged\n").unwrap();
    common::repo::run(&work, &["add", "staged"]);
    fs::write(work.join("untracked"), "untracked\n").unwrap();
    let empty = scratch.root.join("no-programs");
    fs::create_dir_all(&empty).unwrap();
    let build = || {
        let output = scratch.ap_with(&dir, &["build"], &[("PATH", &empty)]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    };

    build();
    let image = layer_image(&scratch, "notes", "REPO ./tools");
    let agent = (guest::agent::ID as u16, guest::agent::ID as u16);
    for (path, owner) in common::erofs::read_image(&image).1 {
        let ours = path.starts_with("/home/agent");
        assert_eq!(owner, if ours { agent } else { (0, 0) }, "{path}");
    }
    let repo = cloned(&scratch, "REPO ./tools", "/home/agent/git/tools");
    check_clone(&repo, &work, &head);
    let git = |args: &[&str]| common::repo::run(&repo, args);
    assert_eq!(git(&["symbolic-ref", "HEAD"]), "refs/heads/main");
    assert_eq!(
        git(&["for-each-ref", "--format=%(refname)"]),
        "refs/heads/main"
    );
    assert_eq!(git(&["remote"]), "");
    assert_eq!(git(&["rev-list", "--count", "HEAD"]), "1");
    assert_eq!(fs::read_to_string(repo.join("README.md")).unwrap(), "two\n");
    assert_eq!(fs::read_to_string(repo.join("big.bin")).unwrap(), POINTER);
    assert_eq!(fs::read_dir(repo.join("vendor/lib")).unwrap().count(), 0);

    common::repo::run(&work, &["checkout", "-q", "--detach"]);
    build();
    let repo = cloned(&scratch, "REPO ./tools", "/home/agent/git/tools");
    check_clone(&repo, &work, &head);
    assert!(!finds(&repo, &["symbolic-ref", "-q", "HEAD"]));
}

/// With `history`, the clone has every commit, whether the repository's
/// objects are loose or packed, and nothing that `HEAD` doesn't reach.
// spec(REPO): `history` stores the full history.
// spec(REPO): With `history`, the clone of a shallow local repository has the history that the repository has.
// spec(REPO): A change in the repository makes a new layer only when `HEAD` names another commit or another branch, or when a `REPO` with `history` finds that a shallow repository has more or less of its history.
#[test]
fn a_local_repo_with_history_has_the_history_its_repository_has() {
    let scratch = Scratch::new("local-history");
    let dir = scratch.project("notes", &with_repo("REPO ./tools history\n"));
    let work = dir.join("tools");
    let [first, _] = local_repo(&work);
    let git = |args: &[&str]| common::repo::run(&work, args);
    git(&["checkout", "-q", "-b", "other", &first]);
    let other = common::repo::commit(&work, "other", "other\n", "other");
    git(&["checkout", "-q", "main"]);
    let text = |n: usize| (0..n).map(|n| format!("line {n}\n")).collect::<String>();
    let mut head = String::new();
    for n in 40..60 {
        head = common::repo::commit(&work, "README.md", &text(n), "more");
    }
    let clone = |commits: &str| {
        scratch.build(&dir, &[]);
        let repo = cloned(&scratch, "REPO ./tools history", "/home/agent/git/tools");
        check_clone(&repo, &work, &head);
        let count = common::repo::run(&repo, &["rev-list", "--count", "HEAD"]);
        assert_eq!(count, commits);
        assert!(!finds(&repo, &["cat-file", "-e", &other]));
        repo
    };
    let repo = clone("22");
    assert!(!repo.join(".git/shallow").exists());

    git(&["repack", "-q", "-a", "-d", "-f"]);
    // The same commit is a hit, so another branch makes the layer again.
    git(&["checkout", "-q", "-b", "packed"]);
    clone("22");

    let deep = scratch.root.join("deep");
    fs::rename(&work, &deep).unwrap();
    let url = format!("file://{}", deep.display());
    common::repo::run(
        &dir,
        &["clone", "-q", "--depth=5", "--no-local", &url, "tools"],
    );
    let repo = clone("5");
    assert_eq!(
        fs::read_to_string(repo.join(".git/shallow")).unwrap(),
        fs::read_to_string(work.join(".git/shallow")).unwrap()
    );
    git(&["fetch", "-q", "--unshallow"]);
    let repo = clone("22");
    assert!(!repo.join(".git/shallow").exists());
}

// spec(REPO): The lockfile records nothing for a local repository, and each build reads its `HEAD` again.
// spec(REPO): A change in the repository makes a new layer only when `HEAD` names another commit or another branch, or when a `REPO` with `history` finds that a shallow repository has more or less of its history.
#[test]
fn only_what_head_names_makes_a_local_repo_s_layer_again() {
    let scratch = Scratch::new("local-rebuild");
    let dir = scratch.project("notes", &with_repo("REPO ./tools\nADD ./data\n"));
    fs::write(dir.join("data"), "data\n").unwrap();
    let work = dir.join("tools");
    let [first, _] = local_repo(&work);
    let git = |args: &[&str]| common::repo::run(&work, args);
    let status = || {
        let lines = layer_lines(&scratch.build(&dir, &[]));
        let others = (lines.iter()).filter(|(_, label)| label != "REPO ./tools");
        let others: Vec<String> = others.map(|(status, _)| status.clone()).collect();
        let repo = lines.iter().find(|(_, label)| label == "REPO ./tools");
        (repo.unwrap().0.clone(), others)
    };
    assert_eq!(status().0, "built");
    assert!(source_lines(&dir).is_empty());
    let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();

    fs::write(work.join("README.md"), "changed\n").unwrap();
    fs::write(work.join("new"), "new\n").unwrap();
    git(&["add", "-A"]);
    git(&["branch", "other", &first]);
    git(&["tag", "v1"]);
    git(&["config", "user.name", "Someone"]);
    git(&["gc", "-q"]);
    let (repo, others) = status();
    assert_eq!(repo, "hit");
    assert!(others.iter().all(|status| status == "hit"), "{others:?}");

    let commit = common::repo::commit(&work, "README.md", "three\n", "three");
    let (repo, others) = status();
    assert_eq!(repo, "built");
    assert!(others.iter().all(|status| status == "hit"), "{others:?}");
    let repo = cloned(&scratch, "REPO ./tools", "/home/agent/git/tools");
    check_clone(&repo, &work, &commit);

    git(&["checkout", "-q", "-b", "next"]);
    assert_eq!(status().0, "built");
    let repo = cloned(&scratch, "REPO ./tools", "/home/agent/git/tools");
    let branch = common::repo::run(&repo, &["symbolic-ref", "HEAD"]);
    assert_eq!(branch, "refs/heads/next");
    let kept = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    assert_eq!(kept, lock);
}

/// A repository that names a program wherever its configuration, its
/// hooks, and its attributes can, and that git would run as it reads it.
// spec(REPO): `ap build` reads a local repository the way it reads any repository an agent wrote (see [SHARE](#share)), so it runs none of its hooks.
#[test]
fn a_local_repo_runs_nothing_that_its_repository_names() {
    let scratch = Scratch::new("local-hooks");
    let dir = scratch.project("notes", &with_repo("REPO ./tools history\n"));
    let work = dir.join("tools");
    let [_, head] = local_repo(&work);
    let marker = scratch.root.join("ran");
    let program = scratch.root.join("program");
    fs::write(
        &program,
        format!("#!/bin/sh\ntouch {}\ncat\n", marker.display()),
    )
    .unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    fs::set_permissions(&program, mode).unwrap();
    fs::create_dir_all(work.join(".git/hooks")).unwrap();
    for hook in [
        "post-index-change",
        "reference-transaction",
        "post-checkout",
    ] {
        symlink(&program, work.join(".git/hooks").join(hook)).unwrap();
    }
    let program = program.to_str().unwrap();
    for name in [
        "core.fsmonitor",
        "core.sshCommand",
        "core.alternateRefsCommand",
        "uploadpack.packObjectsHook",
        "filter.lfs.smudge",
        "filter.lfs.clean",
        "filter.lfs.process",
    ] {
        common::repo::run(&work, &["config", name, program]);
    }

    scratch.build(&dir, &[]);
    assert!(!marker.exists(), "the build ran a program");
    let repo = cloned(&scratch, "REPO ./tools history", "/home/agent/git/tools");
    assert!(!finds(&repo, &["config", "core.fsmonitor"]));
    assert!(!repo.join(".git/hooks").exists());
    // The oracle's own `git` would run what the repository names.
    fs::remove_file(work.join(".git/config")).unwrap();
    check_clone(&repo, &work, &head);
}

/// A bare repository, and one that keeps its refs in reftable, clone as any
/// other does.
// spec(REPO): A local path is the top directory of a git repository on your host, or a bare repository.
#[test]
fn a_local_repo_can_be_bare_or_keep_its_refs_in_reftable() {
    let scratch = Scratch::new("local-bare");
    let dir = scratch.project("notes", &with_repo("REPO ./tools.git\nREPO ./tables\n"));
    let work = scratch.root.join("work");
    let [_, head] = local_repo(&work);
    let from = work.to_str().unwrap();
    common::repo::run(&dir, &["clone", "-q", "--bare", from, "tools.git"]);
    let tables = ["clone", "-q", "--ref-format=reftable", from, "tables"];
    common::repo::run(&dir, &tables);
    scratch.build(&dir, &[]);
    for (line, name) in [("REPO ./tools.git", "tools"), ("REPO ./tables", "tables")] {
        let repo = cloned(&scratch, line, &format!("/home/agent/git/{name}"));
        check_clone(&repo, &work, &head);
        let branch = common::repo::run(&repo, &["symbolic-ref", "HEAD"]);
        assert_eq!(branch, "refs/heads/main");
    }
}

/// Each of these fails the build on its line, with an error that names the
/// path. A repository that a file or a symlink leads to is outside the path
/// you approved.
// spec(REPO): Any other local path is an error that names it.
// spec(REPO): In its git directory, `ap build` follows no symlink.
// spec(REPO): A local repository that keeps its git directory elsewhere, as a linked worktree and a submodule do, is an error.
// spec(REPO): So is one without an object that the clone needs, such as one that borrows objects from another repository.
// spec(REPO): So is one whose object format isn't SHA-1.
#[test]
fn a_local_repo_that_is_not_whole_in_its_directory_fails() {
    let scratch = Scratch::new("local-not-whole");
    let dir = scratch.project("notes", "");
    let work = scratch.root.join("work");
    let [_, head] = local_repo(&work);
    let from = work.to_str().unwrap();
    let git = |args: &[&str]| common::repo::run(&dir, args);
    let copy = |name: &str| {
        git(&["clone", "-q", "--no-hardlinks", from, name]);
        dir.join(name).join(".git")
    };

    fs::create_dir_all(dir.join("plain")).unwrap();
    fs::write(dir.join("file"), "file\n").unwrap();
    copy("inside");
    git(&["init", "-q", "unborn"]);
    let path = dir.join("linked");
    common::repo::run(&work, &["worktree", "add", "-q", path.to_str().unwrap()]);
    fs::create_dir_all(dir.join("symlink")).unwrap();
    symlink(work.join(".git"), dir.join("symlink/.git")).unwrap();
    let objects = copy("objects").join("objects");
    fs::remove_dir_all(&objects).unwrap();
    symlink(work.join(".git/objects"), &objects).unwrap();
    let object = Path::new("objects").join(&head[..2]).join(&head[2..]);
    let loose = copy("loose").join(&object);
    assert!(work.join(".git").join(&object).exists());
    fs::remove_file(&loose).unwrap();
    symlink(work.join(".git").join(&object), &loose).unwrap();
    git(&["clone", "-q", "--shared", from, "shared"]);
    git(&["init", "-q", "--object-format=sha256", "sha256"]);
    common::repo::commit(&dir.join("sha256"), "file", "file\n", "file");

    for (name, why) in [
        ("absent", "No such file"),
        ("plain", "isn't a git repository"),
        ("file", "isn't a git repository"),
        ("inside/bin", "isn't a git repository"),
        ("unborn", "`HEAD` names no commit"),
        ("linked", "`.git` is a file"),
        ("symlink", "is a symlink"),
        ("objects", "is a symlink"),
        ("loose", "is a symlink"),
        ("shared", "has no object"),
        ("sha256", "its object format is SHA-256"),
    ] {
        scratch.write_agentfile(&dir, &with_repo(&format!("REPO ./{name}\n")));
        let output = scratch.ap(&dir, &["build"]);
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{name}: {message}");
        // A path that isn't there has no canonical form, so it is as written.
        let message = message.replace("/./", "/");
        let start = format!("Agentfile:3: {}: ", dir.join(name).display());
        assert!(message.starts_with(&start), "{name}: {message}");
        assert!(message.contains(why), "{name}: {message}");
        assert_eq!(message.lines().count(), 1, "{name}: {message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(Grants): | Host paths outside the build context | Text paths, `ADD`, local sources, `SHARE` |
#[test]
fn a_local_repo_outside_the_context_is_a_grant() {
    let scratch = Scratch::new("local-outside");
    let dir = scratch.project("notes", &with_repo("REPO ../tools\n"));
    let work = scratch.root.join("tools");
    let [_, head] = local_repo(&work);
    let grants = fs::read_to_string(scratch.approval(&dir, &[], "").unwrap()).unwrap();
    let grant = format!("PATH {}\n", work.display());
    assert!(grants.contains(&grant), "{grants}");

    // Without that grant, nothing is built.
    let narrower = scratch.root.join("narrower-grants");
    fs::write(&narrower, grants.replace(&grant, "")).unwrap();
    let approve = format!("--approve={}", narrower.display());
    let output = scratch.ap_command(&dir).args(["build", &approve]).output();
    let output = output.unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    scratch.build(&dir, &[]);
    let repo = cloned(&scratch, "REPO ../tools", "/home/agent/git/tools");
    check_clone(&repo, &work, &head);
}

/// A local repository has the limits of a remote one, and fails before it
/// reads an object or a pack index past them, within a fixed memory.
// spec(REPO): `ap build` reads none of a `REPO`'s objects or pack indexes larger than 512 MiB.
// spec(REPO): At a larger one, it fails with an error that names the source.
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 512 MiB per object or pack index | `ap build` reads none of the source's objects or pack indexes larger than 512 MiB |
#[cfg(target_os = "linux")]
#[test]
fn a_local_repo_with_an_object_or_a_pack_index_larger_than_512_mib_fails() {
    let scratch = Scratch::new("local-large");
    let dir = scratch.project("notes", &with_repo("REPO ./tools\n"));
    let work = dir.join("tools");
    local_repo(&work);
    let fails = || {
        let mut command = scratch.command(&dir, &["build"], &[], "");
        common::repo::limit_memory(&mut command, 1 << 30);
        let output = command.output().unwrap();
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{message}");
        let start = format!("Agentfile:3: {}: ", work.display());
        assert!(message.starts_with(&start), "{message}");
        assert!(message.contains("larger than the limit"), "{message}");
    };
    common::repo::commit_zeros(&work, "big", (512 << 20) + 1, true);
    fails();
    common::repo::run(&work, &["reset", "-q", "--hard", "HEAD~1"]);
    common::repo::run(&work, &["repack", "-q", "-a", "-d"]);
    grow_pack_indexes(&work.join(".git/objects/pack"), (512 << 20) + 1);
    fails();
}

/// The repository's file is at the end of a chain of 2,049 deltas that each
/// make 512 MiB, in a small pack. `ap build` refuses it for the sizes the
/// deltas say, and the CPU limit only stops a hang.
// spec(REPO): `ap build` fails with an error that names a local repository when it would read more than 1 TiB of its objects in all, counted as [SHARE](#share) counts an agent's.
#[cfg(target_os = "linux")]
#[test]
fn a_local_repo_that_takes_more_than_1_tib_to_read_fails() {
    let scratch = Scratch::new("local-chain");
    let dir = scratch.project("notes", &with_repo("REPO ./tools\n"));
    let work = dir.join("tools");
    local_repo(&work);
    let tip = git::Id([1; 20]);
    plant::plant_pack(&work, &plant::chain(tip, 2049));
    let root = format!("100644 blob {tip}\tbig\n");
    let root = common::repo::run_with(&work, &["mktree", "--missing"], root.as_bytes());
    let commit = common::repo::run(&work, &["commit-tree", &root, "-m", "big"]);
    common::repo::run(&work, &["update-ref", "HEAD", &commit]);

    let mut command = scratch.command(&dir, &["build"], &[], "");
    common::repo::limit_cpu(&mut command, 60);
    let output = command.output().unwrap();

    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    let path = work.display();
    let why = "the objects take more than the limit in all to read";
    assert_eq!(message, format!("Agentfile:3: {path}: {why}\n"));
}

/// From #1057: the remote's tree names one tree from 62 entries, which
/// names one from 62, and so on, four deep, down to an empty file: about
/// 15 million entries from a few small objects. Each takes a block, so
/// `ap build` stops when the clone would take 4 GiB, within a fixed memory,
/// and the CPU limit only stops a hang.
// spec(REPO): It fails the same way when the clone would take more than 4 GiB in its layer, where each file, directory, and symlink in it, `.git` too, takes its size in whole blocks of 4 KiB, and at least one.
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 4 GiB in the layer | Fails when what the instruction installs would take more than 4 GiB in its layer, where each file, directory, and symlink, a clone's `.git` too, takes its size in whole blocks of 4 KiB, and at least one |
#[cfg(target_os = "linux")]
#[test]
fn a_repo_whose_tree_names_one_tree_many_times_fails_within_a_bound() {
    let scratch = Scratch::new("repo-wide");
    let mut remote = Remote::new(&scratch, "tools");
    common::repo::commit(&remote.work, "README", "", "README");
    common::repo::commit_wide(&remote.work, "wide", &[62, 62, 62, 62]);
    remote.push();
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));

    let mut command = scratch.command(&dir, &["build"], &[], "");
    common::repo::limit_cpu(&mut command, 600);
    common::repo::limit_memory(&mut command, 2 << 30);
    let output = command.output().unwrap();

    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert_eq!(
        message,
        format!(
            "Agentfile:3: {}: the clone would take more than 4 GiB\n",
            remote.url
        )
    );
}

/// From #1057's review: the remote's tree has a hundred directories in a
/// line, each with a name of 255 bytes, over a tree that names one tree
/// from 62 entries, and so on, three deep, down to an empty file. Its
/// entries take about half a million blocks, well within 4 GiB, but the
/// path of each file below the line is 25 KiB long, so git's index of them
/// would take 6 GiB. `ap build` stops before git writes it, within a fixed
/// memory and time.
// spec(REPO): It fails the same way when the clone would take more than 4 GiB in its layer, where each file, directory, and symlink in it, `.git` too, takes its size in whole blocks of 4 KiB, and at least one.
#[cfg(target_os = "linux")]
#[test]
fn a_repo_whose_paths_are_long_fails_before_git_writes_its_index() {
    let scratch = Scratch::new("repo-long-paths");
    let mut remote = Remote::new(&scratch, "tools");
    let work = remote.work.clone();
    let git = |args: &[&str]| common::repo::run(&work, args);
    let mktree = |text: String| common::repo::run_with(&work, &["mktree"], text.as_bytes());
    common::repo::commit(&work, "README", "", "README");
    common::repo::commit_wide(&work, "wide", &[62, 62, 62]);
    let name = "d".repeat(255);
    let mut tree = git(&["rev-parse", "HEAD:wide"]);
    for _ in 0..100 {
        tree = mktree(format!("040000 tree {tree}\t{name}\n"));
    }
    let root = mktree(format!(
        "{}\n040000 tree {tree}\tlong\n",
        git(&["ls-tree", "HEAD"])
    ));
    let commit = git(&["commit-tree", &root, "-p", "HEAD", "-m", "long"]);
    git(&["update-ref", "HEAD", &commit]);
    remote.push();
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));

    let mut command = scratch.command(&dir, &["build"], &[], "");
    common::repo::limit_cpu(&mut command, 30);
    common::repo::limit_memory(&mut command, 2 << 30);
    let output = command.output().unwrap();

    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert_eq!(
        message,
        format!(
            "Agentfile:3: {}: the clone would take more than 4 GiB\n",
            remote.url
        )
    );
}

/// From #1057: the remote's commit holds `big`, a byte more than 512 MiB
/// of zeros, which git compresses to about half a MiB. `ap build` fails
/// before it inflates it, within a fixed memory.
// spec(REPO): `ap build` reads none of a `REPO`'s objects or pack indexes larger than 512 MiB.
// spec(REPO): At a larger one, it fails with an error that names the source.
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 512 MiB per object or pack index | `ap build` reads none of the source's objects or pack indexes larger than 512 MiB |
#[cfg(target_os = "linux")]
#[test]
fn a_repo_with_an_object_larger_than_512_mib_fails_before_it_reads_it() {
    let scratch = Scratch::new("repo-large-object");
    let mut remote = Remote::new(&scratch, "tools");
    common::repo::commit_zeros(&remote.work, "big", (512 << 20) + 1, false);
    remote.push();
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));

    let mut command = scratch.command(&dir, &["build"], &[], "");
    common::repo::limit_memory(&mut command, 1 << 30);
    let output = command.output().unwrap();

    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert!(
        message.starts_with(&format!("Agentfile:3: {}: ", remote.url)),
        "{message}"
    );
    assert!(message.contains("larger than the limit"), "{message}");
}

/// From #1240: a build fetches the remote into one pack in the download
/// cache, whose index is then a byte more than 512 MiB long, as
/// `oversize_pack_indexes` makes it. Or each of two indexes is 512 MiB
/// long, which the limit allows alone but not in all. A new destination
/// misses the layer, so the next build reads the cached fetch, and fails
/// before it reads an index, within a fixed memory.
// spec(REPO): `ap build` reads none of a `REPO`'s objects or pack indexes larger than 512 MiB.
// spec(REPO): At a larger one, it fails with an error that names the source.
// spec(REPO): It fails the same way when the `REPO`'s pack indexes are larger than 512 MiB in all, before it reads one.
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 512 MiB per object or pack index | `ap build` reads none of the source's objects or pack indexes larger than 512 MiB |
// spec(Sources): | 512 MiB for pack indexes in all | Fails before `ap build` reads a pack index when the source's are larger than 512 MiB in all |
#[cfg(target_os = "linux")]
#[test]
fn a_repo_with_a_pack_index_larger_than_512_mib_fails_before_it_reads_it() {
    for case in ["index", "indexes"] {
        let scratch = Scratch::new(&format!("repo-large-{case}"));
        let remote = Remote::new(&scratch, "tools");
        let line = format!("REPO {}\n", remote.url);
        let dir = scratch.project("notes", &with_repo(&line));
        scratch.build(&dir, &[]);

        let why = oversize_pack_indexes(&scratch, &remote, case == "indexes");
        scratch.write_agentfile(&dir, &with_repo(&format!("REPO {} ~/tools\n", remote.url)));

        let mut command = scratch.command(&dir, &["build"], &[], "");
        common::repo::limit_memory(&mut command, 1 << 30);
        let output = command.output().unwrap();

        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{message}");
        assert_eq!(message, format!("Agentfile:3: {}: {why}\n", remote.url));
    }
}

/// Grows the pack indexes of `remote`'s fetch in the download cache past
/// the limit, which costs almost nothing as sparse files: its one index to
/// a byte more than 512 MiB, or, when `in_all`, each of two to 512 MiB,
/// after a second pack holds the commit. Returns why `ap build` refuses
/// them.
#[cfg(target_os = "linux")]
fn oversize_pack_indexes(scratch: &Scratch, remote: &Remote, in_all: bool) -> String {
    let fetched = scratch.home.join(".cache/ap/git").join(remote.head());
    if in_all {
        let head = format!("{}\n", remote.head());
        let args = ["pack-objects", "-q", "objects/pack/pack"];
        common::repo::run_with(&fetched, &args, head.as_bytes());
    }
    let pack = fetched.join("objects/pack");
    let each = if in_all { 512 << 20 } else { (512 << 20) + 1 };
    let indexes = grow_pack_indexes(&pack, each);
    assert_eq!(indexes.len(), if in_all { 2 } else { 1 });
    match in_all {
        false => format!("{} is larger than the limit", indexes[0].display()),
        true => format!(
            "the pack indexes in {} are larger than the limit in all",
            pack.display()
        ),
    }
}

/// Makes each pack index in `pack` a sparse file of `size` bytes, and returns
/// them.
#[cfg(target_os = "linux")]
fn grow_pack_indexes(pack: &Path, size: u64) -> Vec<PathBuf> {
    let indexes = fs::read_dir(pack)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|it| it == "idx"))
        .collect::<Vec<_>>();
    for idx in &indexes {
        let writable = std::os::unix::fs::PermissionsExt::from_mode(0o644);
        fs::set_permissions(idx, writable).unwrap();
        let idx = fs::OpenOptions::new().write(true).open(idx);
        idx.unwrap().set_len(size).unwrap();
    }
    indexes
}

/// From #1424: as `a_repo_with_a_pack_index_larger_than_512_mib_fails_before_it_reads_it`,
/// but on the first build. The `git` on the `PATH` grows what its fetch
/// wrote, before `ap build` reads it, the same two ways. The build fails
/// before it reads an index, within a fixed memory.
// spec(REPO): `ap build` reads none of a `REPO`'s objects or pack indexes larger than 512 MiB.
// spec(REPO): At a larger one, it fails with an error that names the source.
// spec(REPO): It fails the same way when the `REPO`'s pack indexes are larger than 512 MiB in all, before it reads one.
#[cfg(target_os = "linux")]
#[test]
fn a_fetch_with_a_pack_index_larger_than_512_mib_fails_before_it_reads_it() {
    for case in ["index", "indexes"] {
        let scratch = Scratch::new(&format!("fetch-large-{case}"));
        let remote = Remote::new(&scratch, "tools");
        let program = scratch.root.join("bin/git");
        let git = scratch.root.join("git");
        fs::rename(&program, &git).unwrap();
        let git = git.display();
        // A second pack holds the commit, which is the fetch's last word.
        let second = match case {
            "index" => String::new(),
            _ => format!(
                "echo \"$last\" | {git} --git-dir=\"$dir\" pack-objects -q \
                 \"$dir/objects/pack/pack\" >/dev/null || exit\n"
            ),
        };
        let each = match case {
            "index" => (512 << 20) + 1,
            _ => 512 << 20,
        };
        let script = format!(
            "#!/bin/sh\n{git} \"$@\" || exit\n\
             fetch= dir= last=\n\
             for word; do\n\
             \t[ \"$last\" = --git-dir ] && dir=$word\n\
             \t[ \"$word\" = fetch ] && fetch=1\n\
             \tlast=$word\n\
             done\n\
             [ -n \"$fetch\" ] || exit 0\n\
             {second}\
             for idx in \"$dir\"/objects/pack/*.idx; do\n\
             \tchmod 644 \"$idx\" && truncate -s {each} \"$idx\" || exit\n\
             done\n"
        );
        fs::write(&program, script).unwrap();
        let runnable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        fs::set_permissions(&program, runnable).unwrap();
        let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));

        let mut command = scratch.command(&dir, &["build"], &[], "");
        common::repo::limit_memory(&mut command, 1 << 30);
        let output = command.output().unwrap();

        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{message}");
        let partial = scratch.home.join(".cache/ap/git/.partial.");
        let (start, end) = match case {
            "index" => ("", ".idx is larger than the limit\n"),
            _ => (
                "the pack indexes in ",
                " are larger than the limit in all\n",
            ),
        };
        let start = format!("Agentfile:3: {}: {start}{}", remote.url, partial.display());
        assert!(message.starts_with(&start), "{message}");
        assert!(message.ends_with(end), "{message}");
    }
}

/// From #1231: the remote's commit holds `big`, 64 KiB more than 512 MiB of
/// zeros, as a delta of a few KiB that copies a blob of 64 KiB over and
/// over. The `git` that fetches it fails before it inflates it, within a
/// fixed memory, where it would otherwise fetch it whole.
// spec(Sources): As `git` fetches, it holds no object larger than 512 MiB in memory.
// spec(Sources): A fetch that would hold one fails with an error that names the source.
#[cfg(target_os = "linux")]
#[test]
fn a_remote_source_with_a_delta_larger_than_512_mib_fails_as_git_fetches_it() {
    let scratch = Scratch::new("repo-large-delta");
    let remote = Remote::new(&scratch, "tools");
    common::repo::commit_deltas(&remote.bare, &[&["big"]], (512 << 20) + (64 << 10));
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));

    let mut command = scratch.command(&dir, &["build"], &[], "");
    common::repo::limit_memory(&mut command, 1 << 30);
    let output = command.output().unwrap();

    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert!(
        message.starts_with(&format!("Agentfile:3: {}: git fetch failed: ", remote.url)),
        "{message}"
    );
    assert!(message.contains("over limit"), "{message}");
}

/// From #1231's review: as above, but `big` is exactly 512 MiB, beside the
/// skills that the line installs. The `git` that fetches it holds it, and
/// the build passes, within a fixed memory.
// spec(Sources): As `git` fetches, it holds no object larger than 512 MiB in memory.
#[cfg(target_os = "linux")]
#[test]
fn a_remote_source_with_a_delta_of_512_mib_fetches() {
    let scratch = Scratch::new("skill-delta-512-mib");
    let remote = skills_remote(&scratch);
    common::repo::commit_deltas(&remote.bare, &[&["big"]], 512 << 20);
    let proxy = common::git_server::Proxy::start(remote.server.port);
    let via = PathBuf::from(proxy.url());
    let line = "SKILL skillful/skills/skills@main\n";
    let dir = scratch.project("notes", &with_repo(line));

    let mut command = scratch.command(&dir, &["build"], &[("https_proxy", &via)], "");
    common::repo::limit_memory(&mut command, 1 << 30);
    let output = command.output().unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

/// From #1409: the remote's commit holds four blobs of 480 MiB, each a
/// delta against a base of its own, which come to more than the limit
/// together, in a private source whose fetch reads your global configuration, which
/// asks git to resolve deltas in 16 threads. The `git` that fetches them
/// holds one at a time, and the build passes.
// spec(Sources): As `git` fetches, it holds no object larger than 512 MiB in memory.
// spec(Sources): `git` resolves the objects it fetches one at a time, whatever your `git` configuration says.
#[cfg(target_os = "linux")]
#[test]
fn a_remote_source_with_deltas_of_480_mib_on_several_bases_fetches() {
    let chains: [&[&str]; 4] = [&["a"], &["b"], &["c"], &["d"]];
    fetches_within_memory(
        "skill-deltas-bases",
        &chains,
        480 << 20,
        "[pack]\n\tthreads = 16\n",
    );
}

/// From #1409: as above, but five blobs of about 240 MiB, each a delta
/// against the one before, which git would otherwise keep, as the bases of
/// the next, in the cache your global configuration makes 4 GiB.
// spec(Sources): `git` resolves the objects it fetches one at a time, whatever your `git` configuration says.
// spec(Sources): Beside the one it resolves and its base, it keeps no more than 96 MiB of them in memory.
#[cfg(target_os = "linux")]
#[test]
fn a_remote_source_with_a_chain_of_deltas_of_240_mib_fetches() {
    let chains: [&[&str]; 1] = [&["a", "b", "c", "d", "e"]];
    let cache = "[core]\n\tdeltaBaseCacheLimit = 4g\n";
    fetches_within_memory("skill-deltas-chain", &chains, 240 << 20, cache);
}

/// Builds a private `SKILL` source whose commit holds `chains` of `size`,
/// as [`common::repo::commit_deltas`] commits them, with your credentials
/// and `config` at the end of your global configuration, and checks that
/// it passes within 1 GiB of memory.
#[cfg(target_os = "linux")]
fn fetches_within_memory(name: &str, chains: &[&[&str]], size: u64, config: &str) {
    let scratch = Scratch::new(name);
    let remote = Remote::serve_at(
        &scratch,
        "skillful/hidden",
        Access::Password(SIGNED_IN),
        |work| {
            skill(&work.join("skills/alpha"));
            common::repo::run(work, &["add", "."]);
        },
    );
    common::repo::commit_deltas(&remote.bare, chains, size);
    let marker = credential_helper(&scratch);
    append(&scratch.home.join(".gitconfig"), config);
    let url = &remote.url;
    let dir = scratch.project("notes", &with_repo(&format!("SKILL {url}\n")));
    let grant = format!("CREDENTIALS {url}\n");

    let mut command = scratch.command(&dir, &["build"], &[], &grant);
    common::repo::limit_memory(&mut command, 1 << 30);
    let output = command.output().unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(marker.exists(), "the credential helper didn't run");
}

/// A `SOURCE` line holds a repository, a ref, the full name of the ref it
/// resolved through or `-`, a commit, and `credentials` if it needed them.
#[test]
fn a_lock_reads_and_writes_a_source() {
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let text = format!(
        "LOCK 1\n\
         SOURCE https://localhost/a.git HEAD refs/heads/main {commit}\n\
         SOURCE https://localhost/b.git HEAD refs/heads/main {commit} credentials\n"
    );
    let lock = ap::lock::Lock::read(&text).unwrap();
    assert_eq!(lock.text(), text);
    let marked: Vec<bool> = lock.sources.iter().map(|it| it.credentials).collect();
    assert_eq!(marked, [false, true]);
    for bad in [
        "SOURCE https://localhost/a.git HEAD refs/heads/main\n".to_string(),
        "SOURCE https://localhost/a.git HEAD refs/heads/main abc\n".to_string(),
        format!("SOURCE https://localhost/a.git HEAD main {commit}\n"),
        format!("SOURCE https://localhost/a.git HEAD refs/heads/main {commit} history\n"),
        "SOURCE https://localhost/a.git HEAD refs/heads/main credentials\n".to_string(),
        format!("SOURCE https://localhost/a.git HEAD \"refs/heads/a b\" {commit}\n"),
        format!(
            "SOURCE https://localhost/a.git HEAD - {commit}\nSOURCE https://localhost/a.git HEAD - {commit}\n"
        ),
    ] {
        assert!(ap::lock::Lock::read(&bad).is_err(), "{bad}");
    }
}

/// Writes a skill named after `dir`, which holds a script beside its
/// `SKILL.md`.
fn skill(dir: &Path) {
    let name = dir.file_name().unwrap().to_str().unwrap();
    fs::create_dir_all(dir.join("scripts")).unwrap();
    fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: Does {name}.\n---\n\nRun the script.\n"),
    )
    .unwrap();
    fs::write(dir.join("scripts/run.sh"), format!("echo {name}\n")).unwrap();
    // The layer keeps the modes, so they don't depend on the umask.
    use std::os::unix::fs::PermissionsExt;
    for (path, mode) in [("SKILL.md", 0o644), ("scripts/run.sh", 0o644)] {
        fs::set_permissions(dir.join(path), fs::Permissions::from_mode(mode)).unwrap();
    }
}

/// The paths in an image under `below`, with what each holds.
fn under(image: &[u8], below: &str) -> BTreeMap<String, common::erofs::Entry> {
    let (found, _) = common::erofs::read_image(image);
    found
        .into_iter()
        .filter_map(|(path, entry)| Some((path.strip_prefix(below)?.to_string(), entry)))
        .collect()
}

/// The skills a layer puts in `skills`, by name.
fn skill_names(image: &[u8], skills: &str) -> Vec<String> {
    let mut names: Vec<String> = under(image, &format!("{skills}/"))
        .into_keys()
        .filter_map(|path| path.strip_suffix("/SKILL.md").map(str::to_string))
        .collect();
    names.sort();
    names
}

const CLAUDE_SKILLS: &str = "/home/agent/.claude/skills";
const CODEX_SKILLS: &str = "/home/agent/.agents/skills";

// spec(SKILL): When `<source>` is a directory with a `SKILL.md`, `ap` installs that skill.
// spec(Sources): | Local path | `./my-plugin` | A directory on the host, captured at build time |
// spec(Sources): `ap build` captures a local path as [`ADD`](#add) captures a directory.
#[test]
fn a_local_directory_with_a_skill_md_installs_that_skill() {
    let scratch = Scratch::new("skill-one");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nSKILL ./skills/review\n");
    skill(&dir.join("skills/review"));
    // A skill inside a skill is part of it.
    skill(&dir.join("skills/review/inner"));
    fs::write(dir.join("skills/review/.gitignore"), "notes.txt\n").unwrap();
    fs::write(dir.join("skills/review/notes.txt"), "ignored").unwrap();
    symlink("scripts/run.sh", dir.join("skills/review/latest")).unwrap();

    let out = scratch.build(&dir, &[]);
    let lines = layer_lines(&out);
    assert!(
        lines.contains(&("built".to_string(), "SKILL ./skills/review".to_string())),
        "{out}"
    );
    let image = layer_image(&scratch, "notes", "SKILL ./skills/review");
    let found = under(&image, &format!("{CLAUDE_SKILLS}/review/"));
    let names: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            ".gitignore",
            "SKILL.md",
            "inner",
            "inner/SKILL.md",
            "inner/scripts",
            "inner/scripts/run.sh",
            "latest",
            "scripts",
            "scripts/run.sh",
        ]
    );
    assert_eq!(
        found["scripts/run.sh"],
        common::erofs::Entry::File(0o644, b"echo review\n".to_vec())
    );
    assert_eq!(
        found["latest"],
        common::erofs::Entry::Symlink(b"scripts/run.sh".to_vec())
    );
    let agent = (guest::agent::ID as u16, guest::agent::ID as u16);
    for (path, owner) in common::erofs::read_image(&image).1 {
        let home = path.starts_with("/home/agent");
        assert_eq!(owner, if home { agent } else { (0, 0) }, "{path}");
    }
}

// spec(SKILL): Otherwise, `ap` installs every skill found under `<source>`, and `<name>` limits the set.
#[test]
fn every_skill_under_a_source_installs_and_names_limit_them() {
    let scratch = Scratch::new("skill-many");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nSKILL ./skills\nSKILL ./more pdf\n",
    );
    for name in ["review", "nested/deploy"] {
        skill(&dir.join("skills").join(name));
    }
    for name in ["pdf", "docx"] {
        skill(&dir.join("more").join(name));
    }

    scratch.build(&dir, &[]);
    let all = layer_image(&scratch, "notes", "SKILL ./skills");
    assert_eq!(skill_names(&all, CLAUDE_SKILLS), ["deploy", "review"]);
    let found = under(&all, &format!("{CLAUDE_SKILLS}/"));
    assert!(found.contains_key("deploy/scripts/run.sh"), "{found:?}");
    let picked = layer_image(&scratch, "notes", "SKILL ./more pdf");
    assert_eq!(skill_names(&picked, CLAUDE_SKILLS), ["pdf"]);
}

// spec(SKILL): The adapter writes skills to the harness's skills directory.
#[test]
fn the_adapter_writes_skills_to_the_harness_skills_directory() {
    for (harness, skills) in [
        ("claude:2.1.323", CLAUDE_SKILLS),
        ("codex:0.171.0", CODEX_SKILLS),
    ] {
        let scratch = Scratch::new(&format!("skill-dir-{}", &harness[..5]));
        let dir = scratch.project(
            "notes",
            &format!("AGENT {harness}\nOS minimal\nSKILL ./review\n"),
        );
        skill(&dir.join("review"));
        scratch.build(&dir, &[]);
        let image = layer_image(&scratch, "notes", "SKILL ./review");
        let (found, _) = common::erofs::read_image(&image);
        let files: Vec<&str> = (found.iter())
            .filter(|(_, entry)| !matches!(entry, common::erofs::Entry::Dir(_)))
            .map(|(path, _)| path.as_str())
            .collect();
        let script = format!("{skills}/review/scripts/run.sh");
        let manifest = format!("{skills}/review/SKILL.md");
        assert_eq!(files, [manifest.as_str(), script.as_str()], "{harness}");
    }
}

// Real Claude Code runs the tools a skill allows without asking in T2. This
// checks the adapter's part: Claude Code gets the line as the skill has it,
// and the build says nothing about it.
// spec(MODE under Claude Code): With Claude Code, the tools that a command or skill allows (`allowed-tools`) run without asking while it is active.
#[test]
fn a_skill_keeps_the_tools_it_allows_under_claude_code() {
    let scratch = Scratch::new("skill-allows");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nSKILL ./open\n");
    skill(&dir.join("open"));
    let text =
        "---\nname: open\ndescription: Opens.\nallowed-tools: Bash, Write\n---\n\nOpen it.\n";
    fs::write(dir.join("open/SKILL.md"), text).unwrap();
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(stderr(&output), "");
    let image = layer_image(&scratch, "notes", "SKILL ./open");
    let (found, _) = common::erofs::read_image(&image);
    assert_eq!(
        found.get(&format!("{CLAUDE_SKILLS}/open/SKILL.md")),
        Some(&common::erofs::Entry::File(0o644, text.into()))
    );
}

// spec(Build): Layers are independent, so changing one instruction rebuilds only that layer.
#[test]
fn a_skill_layer_is_a_hit_until_a_file_in_it_changes() {
    let scratch = Scratch::new("skill-hit");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nSKILL ./review\nSKILL ./deploy\n",
    );
    skill(&dir.join("review"));
    skill(&dir.join("deploy"));
    scratch.build(&dir, &[]);
    let before = snapshot(&scratch.store());

    let second = layer_lines(&scratch.build(&dir, &[]));
    assert!(
        second.iter().all(|(status, _)| status == "hit"),
        "{second:?}"
    );
    assert_eq!(snapshot(&scratch.store()), before);

    fs::write(dir.join("deploy/scripts/run.sh"), "echo changed\n").unwrap();
    let third = layer_lines(&scratch.build(&dir, &[]));
    let statuses: Vec<(&str, &str)> = (third.iter())
        .map(|(status, label)| (status.as_str(), label.as_str()))
        .collect();
    assert_eq!(
        statuses[2..4],
        [("hit", "SKILL ./review"), ("built", "SKILL ./deploy")],
        "{third:?}"
    );
}

// spec(SKILL): `SKILL` installs skills in the [Agent Skills](https://agentskills.io) format.
#[test]
fn a_skill_name_no_skill_has_and_an_invalid_skill_md_fail() {
    let scratch = Scratch::new("skill-bad");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nSKILL ./skills nope\nSKILL ./broken\n",
    );
    skill(&dir.join("skills/review"));
    fs::create_dir_all(dir.join("broken")).unwrap();
    fs::write(
        dir.join("broken/SKILL.md"),
        "---\nname: Broken\ndescription: x\n---\n",
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 2, "{message}");
    assert!(lines[0].starts_with("Agentfile:3: "), "{message}");
    assert!(lines[0].contains("`nope`"), "{message}");
    assert!(lines[1].starts_with("Agentfile:4: "), "{message}");
    let file = dir.join("broken/SKILL.md");
    assert!(lines[1].contains(&file.display().to_string()), "{message}");
    assert!(lines[1].contains("`Broken`"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    // A source that holds no skill fails too, and so does a file.
    scratch.write_agentfile(
        &dir,
        "AGENT claude\nOS minimal\nSKILL ./empty\nSKILL ./skills/review/SKILL.md\n",
    );
    fs::create_dir_all(dir.join("empty")).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 2, "{message}");
    assert!(lines[0].starts_with("Agentfile:3: "), "{message}");
    assert!(lines[0].contains("SKILL.md"), "{message}");
    assert!(lines[1].starts_with("Agentfile:4: "), "{message}");
    assert!(lines[1].contains("isn't a directory"), "{message}");
}

// spec(PLUGIN): Two components that the harness shows by the same name, from any combination of `PLUGIN`, `SKILL`, and `MCP` instructions, are an error.
#[test]
fn two_skills_with_one_name_fail_and_the_error_names_both_lines() {
    let scratch = Scratch::new("skill-twice");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nSKILL ./one\nSKILL ./two/pdf\n",
    );
    skill(&dir.join("one/pdf"));
    skill(&dir.join("two/pdf"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:4: "), "{message}");
    assert!(message.contains("`pdf`"), "{message}");
    assert!(message.contains("line 3"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    // Two in one source name its line, and both directories.
    scratch.write_agentfile(&dir, "AGENT claude\nOS minimal\nSKILL ./both\n");
    skill(&dir.join("both/a/pdf"));
    skill(&dir.join("both/b/pdf"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("`a/pdf`"), "{message}");
    assert!(message.contains("`b/pdf`"), "{message}");
}

// spec(SKILL under Codex): Under `AGENT codex`, each `SKILL.md` inside a skill, no more than 6 folders below the skills directory and in no hidden folder, is checked as a skill of its own, because Codex lists it as one: an invalid one fails the build, and its name joins the check for two skills with one name.
#[test]
fn a_codex_skill_inside_a_skill_is_checked_as_one() {
    let scratch = Scratch::new("skill-nested");
    let codex = |lines: &str| format!("AGENT codex:0.171.0\nOS minimal\n{lines}");
    let dir = scratch.project("notes", &codex("SKILL ./review\nSKILL ./inner\n"));
    skill(&dir.join("review"));
    skill(&dir.join("review/inner"));
    skill(&dir.join("inner"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:4: "), "{message}");
    assert!(message.contains("`inner`"), "{message}");
    assert!(message.contains("line 3"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    // Claude Code reads no skill inside another, so it is part of `review`.
    scratch.write_agentfile(
        &dir,
        "AGENT claude\nOS minimal\nSKILL ./review\nSKILL ./inner\n",
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    // Two in one source name its line, and both directories, where the
    // source's own skill is `.`.
    scratch.write_agentfile(&dir, &codex("SKILL ./both\n"));
    skill(&dir.join("both/review"));
    skill(&dir.join("both/review/x/inner"));
    skill(&dir.join("both/inner"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("`inner`"), "{message}");
    assert!(message.contains("`review/x/inner`"), "{message}");
    scratch.write_agentfile(&dir, &codex("SKILL ./both/review\n"));
    skill(&dir.join("both/review/y/review"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.contains("in `.` and `y/review`"), "{message}");

    // An invalid one fails, and the error names its file, down to the sixth
    // folder below the skills directory. Below that, in a hidden folder, or
    // behind a symlink, Codex doesn't look.
    let broken = |at: &str| {
        let dir = dir.join(at);
        fs::create_dir_all(&dir).unwrap();
        let text = "---\nname: Broken\ndescription: x\n---\n";
        fs::write(dir.join("SKILL.md"), text).unwrap();
    };
    skill(&dir.join("deep"));
    broken("deep/a/b/c/d/e/f");
    broken("deep/.hidden/broken");
    broken("deep/a/.b/broken");
    fs::create_dir_all(dir.join("deep/linked")).unwrap();
    symlink("../a/b/c/d/e/f/SKILL.md", dir.join("deep/linked/SKILL.md")).unwrap();
    scratch.write_agentfile(&dir, &codex("SKILL ./deep\n"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    broken("deep/a/b/c/d/e");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    let file = dir.join("deep/a/b/c/d/e/SKILL.md");
    assert!(message.contains(&file.display().to_string()), "{message}");
    assert!(message.contains("`Broken`"), "{message}");
}

// spec(SKILL under Codex): Under `AGENT codex`, each `SKILL.md` inside a skill, no more than 6 folders below the skills directory and in no hidden folder, is checked as a skill of its own, because Codex lists it as one: an invalid one fails the build, and its name joins the check for two skills with one name.
#[test]
fn a_codex_skill_inside_a_skill_from_a_remote_source_is_checked_as_one() {
    let scratch = Scratch::new("skill-remote-nested");
    let broken = |dir: &Path| {
        fs::create_dir_all(dir).unwrap();
        let text = "---\nname: Broken\ndescription: x\n---\n";
        fs::write(dir.join("SKILL.md"), text).unwrap();
    };
    let remote = Remote::serve_at(&scratch, "skillful/nested", Access::Public, |work| {
        skill(&work.join("review"));
        skill(&work.join("review/inner"));
        skill(&work.join("inner"));
        // Codex doesn't look below the sixth folder, in a hidden folder, or
        // behind a symlink.
        skill(&work.join("deep"));
        broken(&work.join("deep/a/b/c/d/e/f"));
        broken(&work.join("deep/.hidden/broken"));
        broken(&work.join("deep/a/.b/broken"));
        fs::create_dir_all(work.join("deep/linked")).unwrap();
        symlink("../a/b/c/d/e/f/SKILL.md", work.join("deep/linked/SKILL.md")).unwrap();
        skill(&work.join("bad"));
        broken(&work.join("bad/a/b/c/d/e"));
        common::repo::run(work, &["add", "."]);
    });
    let url = &remote.url;
    let codex = |lines: &str| format!("AGENT codex:0.171.0\nOS minimal\n{lines}");
    let lines = format!("SKILL {url} review\nSKILL {url} inner\n");
    let dir = scratch.project("notes", &codex(&lines));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:4: "), "{message}");
    assert!(message.contains("`inner`"), "{message}");
    assert!(message.contains("line 3"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    // Claude Code reads no skill inside another, so it is part of `review`.
    scratch.write_agentfile(&dir, &with_repo(&lines));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    // Two in one source name its line, and both directories.
    scratch.write_agentfile(&dir, &codex(&format!("SKILL {url} review inner\n")));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(
        message.contains("in `inner` and `review/inner`"),
        "{message}"
    );

    // An invalid one fails, and the error names its file, down to the sixth
    // folder below the skills directory. Only a skill the line installs is
    // checked, so `bad` is no error until it is asked for.
    scratch.write_agentfile(&dir, &codex(&format!("SKILL {url} deep\n")));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    scratch.write_agentfile(&dir, &codex(&format!("SKILL {url} bad\n")));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("bad/a/b/c/d/e/SKILL.md"), "{message}");
    assert!(message.contains("`Broken`"), "{message}");

    // A source whose root is the skill shows that directory as `.`.
    let root = Remote::serve_at(&scratch, "skillful/tools", Access::Public, |work| {
        skill(work);
        skill(&work.join("y/tools"));
        common::repo::run(work, &["add", "."]);
    });
    scratch.write_agentfile(&dir, &codex(&format!("SKILL {}\n", root.url)));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("in `.` and `y/tools`"), "{message}");
}

// spec(Build): Anything it cannot translate is a build warning.
// spec(SKILL under Claude Code): Under `AGENT claude`, a skill named `synced` produces a build warning that names it, because Claude Code skips it, and is still installed.
#[test]
fn a_claude_code_skill_named_synced_is_a_warning() {
    let scratch = Scratch::new("skill-synced");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nSKILL ./synced\n");
    skill(&dir.join("synced"));
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("`synced`"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Agentfile:3: warning: Claude Code keeps the skill name `synced` for skills it \
         downloads from claude.ai, so it skips this one\n"
    );
    let image = layer_image(&scratch, "notes", "SKILL ./synced");
    assert_eq!(skill_names(&image, CLAUDE_SKILLS), ["synced"]);

    // Codex has no such name.
    scratch.write_agentfile(&dir, "AGENT codex:0.171.0\nOS minimal\nSKILL ./synced\n");
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
}

// spec(Build): Anything it cannot translate is a build warning.
// spec(SKILL under Claude Code): Under `AGENT claude`, a skill named `synced` produces a build warning that names it, because Claude Code skips it, and is still installed.
#[test]
fn a_remote_skill_named_synced_is_a_warning_on_the_first_build() {
    let synced = |scratch: &Scratch| {
        let remote = Remote::serve_at(scratch, "skillful/synced", Access::Public, |work| {
            skill(&work.join("skills/synced"));
            common::repo::run(work, &["add", "."]);
        });
        let url = remote.url.clone();
        (
            remote,
            scratch.project("notes", &with_repo(&format!("SKILL {url}\n"))),
        )
    };
    // The skill is in no download cache yet, so the build fetches it, and
    // plans again.
    let scratch = Scratch::new("skill-synced-remote-strict");
    let (_remote, dir) = synced(&scratch);
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("`synced`"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    let scratch = Scratch::new("skill-synced-remote");
    let (_remote, dir) = synced(&scratch);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    let warned: Vec<&str> = (message.lines())
        .filter(|line| line.contains("warning"))
        .collect();
    assert_eq!(warned.len(), 1, "{message}");
    assert!(warned[0].starts_with("Agentfile:3: warning: "), "{message}");
    assert!(warned[0].contains("`synced`"), "{message}");
}

// spec(Grants): | Host paths outside the build context | Text paths, `ADD`, local sources, `SHARE` |
#[test]
fn a_local_skill_source_outside_the_context_is_a_grant() {
    let scratch = Scratch::new("skill-outside");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nSKILL ../shared/review\n",
    );
    skill(&scratch.root.join("shared/review"));
    let grants = fs::read_to_string(scratch.approval(&dir, &[], "").unwrap()).unwrap();
    let path = scratch.root.join("shared/review");
    assert!(
        grants.contains(&format!("PATH {}\n", path.display())),
        "{grants}"
    );

    // Without that grant, nothing is built.
    let narrower = scratch.root.join("narrower-grants");
    fs::write(
        &narrower,
        grants.replace(&format!("PATH {}\n", path.display()), ""),
    )
    .unwrap();
    let output = scratch
        .ap_command(&dir)
        .arg("build")
        .arg(format!("--approve={}", narrower.display()))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    scratch.build(&dir, &[]);
    let image = layer_image(&scratch, "notes", "SKILL ../shared/review");
    assert_eq!(skill_names(&image, CLAUDE_SKILLS), ["review"]);
}

/// A remote whose first commit holds the skills `skills/alpha` and
/// `skills/beta`, as [`skill`] writes them, beside `README.md`. Its server
/// serves it at `skillful/skills`, where GitHub would serve the repository
/// `skillful/skills`.
fn skills_remote(scratch: &Scratch) -> Remote {
    Remote::serve_at(scratch, "skillful/skills", Access::Public, |work| {
        skill(&work.join("skills/alpha"));
        skill(&work.join("skills/beta"));
        common::repo::run(work, &["add", "."]);
    })
}

/// The files and symlinks a layer puts in `skills`, by their paths below it.
fn skill_files(image: &[u8], skills: &str) -> Vec<String> {
    (under(image, &format!("{skills}/")).into_iter())
        .filter(|(_, entry)| !matches!(entry, common::erofs::Entry::Dir(_)))
        .map(|(path, _)| path)
        .collect()
}

// spec(SKILL): Otherwise, `ap` installs every skill found under `<source>`, and `<name>` limits the set.
// spec(Sources): Every ref resolves to a commit at build time and is recorded in the lockfile.
// spec(Sources): `ap build` fetches a remote source, which is any form but a local path, with the `git` on your host.
#[test]
fn a_remote_skill_source_installs_its_skills_at_the_locked_commit() {
    let scratch = Scratch::new("skill-remote");
    let remote = skills_remote(&scratch);
    let url = &remote.url;
    let dir = scratch.project("notes", &with_repo(&format!("SKILL {url}\n")));
    let out = scratch.build(&dir, &[]);
    let label = format!("SKILL {url}");
    assert!(
        layer_lines(&out).contains(&("built".to_string(), label.clone())),
        "{out}"
    );
    assert_eq!(
        source_lines(&dir),
        [format!(
            "SOURCE {url} HEAD refs/heads/main {}",
            remote.head()
        )]
    );
    let all = layer_image(&scratch, "notes", &label);
    assert_eq!(
        skill_files(&all, CLAUDE_SKILLS),
        [
            "alpha/SKILL.md",
            "alpha/scripts/run.sh",
            "beta/SKILL.md",
            "beta/scripts/run.sh",
        ]
    );
    let found = under(&all, &format!("{CLAUDE_SKILLS}/"));
    assert_eq!(
        found["alpha/scripts/run.sh"],
        common::erofs::Entry::File(0o644, b"echo alpha\n".to_vec())
    );
    let agent = (guest::agent::ID as u16, guest::agent::ID as u16);
    for (path, owner) in common::erofs::read_image(&all).1 {
        let home = path.starts_with("/home/agent");
        assert_eq!(owner, if home { agent } else { (0, 0) }, "{path}");
    }

    // Names limit the set, and a ref resolves to the commit it names.
    let picked = format!("SKILL {url}@main beta");
    scratch.write_agentfile(&dir, &with_repo(&format!("{picked}\n")));
    scratch.build(&dir, &[]);
    assert_eq!(
        source_lines(&dir),
        [format!(
            "SOURCE {url} main refs/heads/main {}",
            remote.head()
        )]
    );
    let image = layer_image(&scratch, "notes", &picked);
    assert_eq!(skill_names(&image, CLAUDE_SKILLS), ["beta"]);
}

// spec(SKILL): When `<source>` is a directory with a `SKILL.md`, `ap` installs that skill.
// spec(Sources): A subdirectory that a remote source's commit doesn't have is an error that names it.
// spec(Sources): | Shorthand | `anthropics/skills/skills/algorithmic-art@main` | A GitHub repository (`owner/repo`), with an optional subdirectory and an optional `@ref` |
#[test]
fn a_remote_skill_source_with_a_subdirectory_installs_only_its_files() {
    let scratch = Scratch::new("skill-remote-subdirectory");
    let remote = skills_remote(&scratch);
    let proxy = common::git_server::Proxy::start(remote.server.port);
    let via = PathBuf::from(proxy.url());
    let forge = "https://github.com/skillful/skills/tree/main/skills/beta";
    let dir = scratch.project(
        "notes",
        &with_repo(&format!(
            "SKILL skillful/skills/skills/alpha@main\nSKILL {forge}\n"
        )),
    );
    let output = scratch.ap_with(&dir, &["build"], &[("https_proxy", &via)]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    // Every request went to the tests' server, through the proxy.
    assert!(remote.server.requests() > 0);
    let asked = proxy.asked();
    assert!(asked.iter().all(|it| it == "github.com:443"), "{asked:?}");
    // Both lines name one ref of one repository.
    assert_eq!(
        source_lines(&dir),
        [format!(
            "SOURCE https://github.com/skillful/skills main refs/heads/main {}",
            remote.head()
        )]
    );
    let alpha = layer_image(&scratch, "notes", "SKILL skillful/skills/skills/alpha@main");
    assert_eq!(
        skill_files(&alpha, CLAUDE_SKILLS),
        ["alpha/SKILL.md", "alpha/scripts/run.sh"]
    );
    let beta = layer_image(&scratch, "notes", &format!("SKILL {forge}"));
    assert_eq!(
        skill_files(&beta, CLAUDE_SKILLS),
        ["beta/SKILL.md", "beta/scripts/run.sh"]
    );

    // A subdirectory that the commit doesn't have fails, and the error
    // names it.
    scratch.write_agentfile(
        &dir,
        &with_repo("SKILL skillful/skills/skills/gamma@main\n"),
    );
    let output = scratch.ap_with(&dir, &["build"], &[("https_proxy", &via)]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("`skills/gamma`"), "{message}");
}

/// A remote whose root is a skill named `tools`, as [`skill`] writes it,
/// with `README` beside it, which [`common::repo::commit_wide`] names.
#[cfg(target_os = "linux")]
fn skill_at_root(scratch: &Scratch) -> Remote {
    Remote::serve_at(scratch, "skillful/tools", Access::Public, |work| {
        skill(work);
        fs::write(work.join("README"), "").unwrap();
        common::repo::run(work, &["add", "."]);
    })
}

/// From #1225: below the remote's root, a tree names one tree from 62
/// entries, which names one from 62, and so on, four deep, down to an
/// empty file, and none of them holds a `SKILL.md`: about 15 million
/// entries from a few small objects. `ap build` stops when finding the
/// skills would read 4 GiB, within a fixed memory and time.
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 1 GiB of tree read, or 4 GiB for a `SKILL` | Fails when finding what to install would read more than 1 GiB, or 4 GiB for a `SKILL`, of the tree below the source's subdirectory, and of each plugin with a hook that it renders for Codex, where each entry it reads takes its path's length in whole blocks of 4 KiB, and at least one. `REPO` has no such limit |
#[cfg(target_os = "linux")]
#[test]
fn a_remote_skill_whose_tree_names_one_tree_many_times_fails_within_a_bound() {
    let scratch = Scratch::new("skill-wide-tree");
    let mut remote = Remote::new(&scratch, "tools");
    common::repo::commit(&remote.work, "README", "", "README");
    common::repo::commit_wide(&remote.work, "wide", &[62, 62, 62, 62]);
    remote.push();
    let dir = scratch.project("notes", &with_repo(&format!("SKILL {}\n", remote.url)));

    let mut command = scratch.command(&dir, &["build"], &[], "");
    common::repo::limit_cpu(&mut command, 30);
    common::repo::limit_memory(&mut command, 2 << 30);
    let output = command.output().unwrap();

    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert_eq!(
        message,
        format!(
            "Agentfile:3: {}: finding the skills would read more than 4 GiB\n",
            remote.url
        )
    );
}

/// From #1225: the remote's root is a skill, beside a tree that names one
/// tree from 62 entries, and so on, four deep, down to an empty file. The
/// search for skills stops at the root's `SKILL.md`, and each entry of the
/// skill takes a block, so `ap build` stops when the skills would take
/// 4 GiB, within a fixed memory, and the CPU limit only stops a hang.
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 4 GiB in the layer | Fails when what the instruction installs would take more than 4 GiB in its layer, where each file, directory, and symlink, a clone's `.git` too, takes its size in whole blocks of 4 KiB, and at least one |
#[cfg(target_os = "linux")]
#[test]
fn a_remote_skill_that_names_one_tree_many_times_fails_within_a_bound() {
    let scratch = Scratch::new("skill-wide");
    let mut remote = skill_at_root(&scratch);
    common::repo::commit_wide(&remote.work, "wide", &[62, 62, 62, 62]);
    remote.push();
    let dir = scratch.project("notes", &with_repo(&format!("SKILL {}\n", remote.url)));

    let mut command = scratch.command(&dir, &["build"], &[], "");
    common::repo::limit_cpu(&mut command, 600);
    common::repo::limit_memory(&mut command, 2 << 30);
    let output = command.output().unwrap();

    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert_eq!(
        message,
        format!(
            "Agentfile:3: {}: the skills would take more than 4 GiB\n",
            remote.url
        )
    );
}

/// From #1225: the remote's root is a skill that holds `big`, a byte more
/// than 512 MiB of zeros, which git compresses to about half a MiB. `ap
/// build` fails before it inflates it, within a fixed memory.
// spec(Sources): | 512 MiB per object or pack index | `ap build` reads none of the source's objects or pack indexes larger than 512 MiB |
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
#[cfg(target_os = "linux")]
#[test]
fn a_remote_skill_with_an_object_larger_than_512_mib_fails_before_it_reads_it() {
    let scratch = Scratch::new("skill-large-object");
    let mut remote = skill_at_root(&scratch);
    common::repo::commit_zeros(&remote.work, "big", (512 << 20) + 1, false);
    remote.push();
    let dir = scratch.project("notes", &with_repo(&format!("SKILL {}\n", remote.url)));

    let mut command = scratch.command(&dir, &["build"], &[], "");
    common::repo::limit_memory(&mut command, 1 << 30);
    let output = command.output().unwrap();

    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert!(
        message.starts_with(&format!("Agentfile:3: {}: ", remote.url)),
        "{message}"
    );
    assert!(message.contains("larger than the limit"), "{message}");
}

/// From #1425: a build fetches the remote, whose root is a skill, and its
/// pack indexes then grow past the limit, alone or in all, as
/// `oversize_pack_indexes` makes them. Every build reads the skills from
/// the cached fetch, so the next one fails before it reads an index,
/// within a fixed memory.
// spec(Sources): | 512 MiB per object or pack index | `ap build` reads none of the source's objects or pack indexes larger than 512 MiB |
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 512 MiB for pack indexes in all | Fails before `ap build` reads a pack index when the source's are larger than 512 MiB in all |
#[cfg(target_os = "linux")]
#[test]
fn a_remote_skill_with_a_pack_index_larger_than_512_mib_fails_before_it_reads_it() {
    for case in ["index", "indexes"] {
        let scratch = Scratch::new(&format!("skill-large-{case}"));
        let remote = skill_at_root(&scratch);
        let line = format!("SKILL {}\n", remote.url);
        let dir = scratch.project("notes", &with_repo(&line));
        scratch.build(&dir, &[]);

        let why = oversize_pack_indexes(&scratch, &remote, case == "indexes");

        let mut command = scratch.command(&dir, &["build"], &[], "");
        common::repo::limit_memory(&mut command, 1 << 30);
        let output = command.output().unwrap();

        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{message}");
        assert_eq!(message, format!("Agentfile:3: {}: {why}\n", remote.url));
    }
}

/// From #1225: the remote holds 257 skills. Without names, `ap build`
/// fails before it reads any `SKILL.md`, and with two of them named, it
/// installs those two. A name that none has fails as it would with fewer.
/// Under Codex, the 256 skills inside `s001` are skills of their own too.
// spec(SKILL): `ap build` fails, with an error that names the source, when it would install more than 256 skills from a remote `SKILL`.
// spec(SKILL under Codex): From a remote source, each such `SKILL.md` counts toward the 256 skills it may install.
#[test]
fn a_remote_skill_source_installs_at_most_256_skills() {
    let scratch = Scratch::new("skill-remote-many");
    let remote = Remote::serve_at(&scratch, "skillful/many", Access::Public, |work| {
        for at in 0..257 {
            skill(&work.join(format!("skills/s{at:03}")));
        }
        for at in 0..256 {
            skill(&work.join(format!("skills/s001/n{at:03}")));
        }
        common::repo::run(work, &["add", "."]);
    });
    let url = &remote.url;
    let dir = scratch.project("notes", &with_repo(&format!("SKILL {url}\n")));
    let output = scratch.ap(&dir, &["build"]);
    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert_eq!(
        message,
        format!("Agentfile:3: {url}: it would install more than 256 skills\n")
    );

    let picked = format!("SKILL {url} s000 s256");
    scratch.write_agentfile(&dir, &with_repo(&format!("{picked}\n")));
    scratch.build(&dir, &[]);
    let image = layer_image(&scratch, "notes", &picked);
    assert_eq!(skill_names(&image, CLAUDE_SKILLS), ["s000", "s256"]);

    // A name that no skill has is still the error.
    scratch.write_agentfile(&dir, &with_repo(&format!("SKILL {url} nope\n")));
    let output = scratch.ap(&dir, &["build"]);
    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert!(message.contains("no skill is named `nope`"), "{message}");

    let codex = format!("AGENT codex:0.171.0\nOS minimal\nSKILL {url} s001\n");
    scratch.write_agentfile(&dir, &codex);
    let output = scratch.ap(&dir, &["build"]);
    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert_eq!(
        message,
        format!("Agentfile:3: {url}: it would install more than 256 skills\n")
    );
}

// spec(Build): Builds reuse locked resolutions; `ap update` resolves them again and rebuilds the agent.
#[test]
fn a_remote_skill_rebuild_is_a_hit_and_update_resolves_it_again() {
    let scratch = Scratch::new("skill-remote-locked");
    let mut remote = skills_remote(&scratch);
    let label = format!("SKILL {} alpha", remote.url);
    let dir = scratch.project("notes", &with_repo(&format!("{label}\n")));
    scratch.build(&dir, &[]);
    let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    let before = snapshot(&scratch.store());

    let moved = remote.advance("three\n");
    rebuild_hits(&scratch, &dir, &remote.server);
    assert_eq!(snapshot(&scratch.store()), before);
    assert_eq!(
        fs::read_to_string(dir.join("Agentfile.lock")).unwrap(),
        lock
    );

    // The skill is the same at the new commit, but its layer is keyed by
    // the commit, so `ap update` builds it again.
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(
        layer_lines(&out).contains(&("built".to_string(), label.clone())),
        "{out}"
    );
    assert_eq!(
        source_lines(&dir),
        [format!(
            "SOURCE {} HEAD refs/heads/main {moved}",
            remote.url
        )]
    );
}

// spec(Grants): | Your git credentials, for sources that need them | `REPO`, `PLUGIN`, `SKILL`, `MCP` |
// spec(Sources): The lockfile records it, so a later build asks before it fetches.
#[test]
fn a_private_remote_skill_source_uses_your_credentials_once_you_approve_them() {
    let scratch = Scratch::new("skill-remote-private");
    let remote = Remote::serve_at(
        &scratch,
        "skillful/hidden",
        Access::Password(SIGNED_IN),
        |work| {
            skill(&work.join("skills/alpha"));
            common::repo::run(work, &["add", "."]);
        },
    );
    let marker = credential_helper(&scratch);
    let url = &remote.url;
    let dir = scratch.project("notes", &with_repo(&format!("SKILL {url}\n")));
    let grant = format!("CREDENTIALS {url}\n");

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.contains(&format!("\n  {grant}")), "{message}");
    assert!(!marker.exists(), "a credential helper ran");
    assert!(source_lines(&dir).is_empty());

    let output = scratch.ap_granting(&dir, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(marker.exists(), "the credential helper didn't run");
    assert_eq!(
        source_lines(&dir),
        [format!(
            "SOURCE {url} HEAD refs/heads/main {} credentials",
            remote.head()
        )]
    );
    let image = layer_image(&scratch, "notes", &format!("SKILL {url}"));
    assert_eq!(skill_names(&image, CLAUDE_SKILLS), ["alpha"]);

    // A rebuild knows the source needs them, so it asks for nothing, and
    // fetches nothing.
    fs::remove_file(&marker).unwrap();
    rebuild_hits(&scratch, &dir, &remote.server);
}

/// A `SKILL` fetched without credentials, whose repository a later line
/// finds needs them, is fetched again with them, so its layer isn't left
/// out.
#[test]
fn a_skill_fetched_before_its_repository_needed_credentials_is_kept() {
    let scratch = Scratch::new("skill-remote-later-credentials");
    let fill = |work: &Path| {
        skill(&work.join("skills/alpha"));
        skill(&work.join("skills/beta"));
        common::repo::run(work, &["add", "."]);
    };
    let open = Remote::serve_at(&scratch, "skillful/skills", Access::Public, fill);
    // The same repository, which another server serves only with
    // credentials.
    let served = scratch.root.join("served");
    let private = git_server(&served, Access::Password(SIGNED_IN));
    let url = private.url("skillful/skills");
    credential_helper(&scratch);

    // The download cache holds the commit, fetched without credentials.
    let dir = scratch.project("notes", &with_repo(&format!("SKILL {} alpha\n", open.url)));
    scratch.build(&dir, &[]);
    // A lock that pins both refs of the private one, without the mark. Only
    // the second line's fetch, after the first line's commit came from the
    // cache, finds that the repository needs credentials.
    let head = open.head();
    let first = &open.commits[0];
    let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    let harness = common::locked_harness(&lock);
    fs::write(
        dir.join("Agentfile.lock"),
        format!(
            "LOCK 1\n{harness}\nSOURCE {url} HEAD refs/heads/main {head}\nSOURCE {url} {first} - {first}\n"
        ),
    )
    .unwrap();
    let alpha = format!("SKILL {url} alpha");
    let beta = format!("SKILL {url}@{first} beta");
    scratch.write_agentfile(&dir, &with_repo(&format!("{alpha}\n{beta}\n")));
    let grant = format!("CREDENTIALS {url}\n");
    let output = scratch.ap_granting(&dir, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let labels: Vec<String> = (scratch.agent("notes").layers.iter())
        .map(|layer| layer.instruction.clone())
        .collect();
    assert!(labels.contains(&alpha), "{labels:?}");
    assert!(labels.contains(&beta), "{labels:?}");
    assert_eq!(
        source_lines(&dir),
        [
            format!("SOURCE {url} HEAD refs/heads/main {head} credentials"),
            format!("SOURCE {url} {first} - {first} credentials"),
        ]
    );
}

/// A `SKILL` whose commit the download cache holds from a fetch without
/// credentials, from a repository that a `REPO` layer then finds needs
/// them, takes its layer from a fetch with them in the same build.
#[test]
fn a_skill_takes_its_credentials_from_a_repo_that_finds_it_needs_them() {
    let scratch = Scratch::new("skill-repo-credentials");
    let fill = |work: &Path| {
        skill(&work.join("skills/alpha"));
        common::repo::run(work, &["add", "."]);
    };
    let open = Remote::serve_at(&scratch, "skillful/skills", Access::Public, fill);
    // The same repository, which another server serves only with
    // credentials.
    let served = scratch.root.join("served");
    let private = git_server(&served, Access::Password(SIGNED_IN));
    let url = private.url("skillful/skills");
    let marker = credential_helper(&scratch);

    // The download cache holds the commit, fetched without credentials.
    let dir = scratch.project("notes", &with_repo(&format!("SKILL {}\n", open.url)));
    scratch.build(&dir, &[]);
    // A lock that pins the private one, without the mark. The `SKILL`
    // finds its commit in the cache, so only the `REPO`, which needs the
    // whole history, finds that the repository needs credentials.
    let head = open.head();
    let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    let harness = common::locked_harness(&lock);
    fs::write(
        dir.join("Agentfile.lock"),
        format!("LOCK 1\n{harness}\nSOURCE {url} HEAD refs/heads/main {head}\n"),
    )
    .unwrap();
    scratch.write_agentfile(
        &dir,
        &with_repo(&format!("REPO {url} /opt/full history\nSKILL {url}\n")),
    );
    let grant = format!("CREDENTIALS {url}\n");
    let output = scratch.ap_granting(&dir, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(marker.exists(), "the credential helper didn't run");
    assert_eq!(
        source_lines(&dir),
        [format!(
            "SOURCE {url} HEAD refs/heads/main {head} credentials"
        )]
    );
    let image = layer_image(&scratch, "notes", &format!("SKILL {url}"));
    assert_eq!(skill_names(&image, CLAUDE_SKILLS), ["alpha"]);

    // The `SKILL`'s layer is keyed with credentials, so a rebuild is all
    // hits, and fetches nothing.
    fs::remove_file(&marker).unwrap();
    rebuild_hits(&scratch, &dir, &private);
}

/// Where `ap build` captures the `n`th `MCP` line with a source.
fn mcp_dir(n: usize) -> String {
    format!("/usr/local/lib/ap/mcp/{n}")
}

/// Writes an MCP source at `dir`: `file`, holding `manifest`, and a server
/// script beside it.
fn mcp_source(dir: &Path, file: &str, manifest: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join(file), manifest).unwrap();
    fs::write(dir.join("server.sh"), "#!/bin/sh\nexec cat\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    for (path, mode) in [(file, 0o644), ("server.sh", 0o755)] {
        fs::set_permissions(dir.join(path), fs::Permissions::from_mode(mode)).unwrap();
    }
}

/// The file at `path` in the agent's harness configuration layer, if it
/// has one.
fn configured(scratch: &Scratch, name: &str, path: &str) -> Option<String> {
    let image = layer_image(scratch, name, "harness configuration");
    let (found, _) = common::erofs::read_image(&image);
    match found.get(path)? {
        common::erofs::Entry::File(_, data) => Some(String::from_utf8(data.clone()).unwrap()),
        entry => panic!("{path} is {entry:?}"),
    }
}

const CLAUDE_MCP: &str = "/etc/ap/mcp.json";
const CODEX_MCP: &str = "/etc/codex/config.toml";
const ANTIGRAVITY_MCP: &str = "/home/agent/.gemini/config/mcp_config.json";
const OPENCODE_MCP: &str = "/etc/opencode/opencode.json";

/// The server `name` in `file`, a harness's JSON, whose servers are at the
/// end of `keys`.
fn json_server(file: &str, keys: &[&str], name: &str) -> extensions::json::Value {
    let parsed = extensions::json::parse(file).expect("not JSON");
    (keys.iter().chain([&name]))
        .try_fold(&parsed, |value, key| value.get(key))
        .unwrap_or_else(|| panic!("{name}: {file}"))
        .clone()
}

/// A Claude Code `.mcp.json` with one stdio server, `notes`, whose command
/// is the script beside it.
const NOTES_MCP: &str = r#"{
  "mcpServers": {
    "notes": {
      "command": "./server.sh",
      "args": ["--root", "${NOTES_ROOT}"],
      "env": { "NOTES_TOKEN": "${NOTES_TOKEN}" }
    }
  }
}
"#;

/// An Agent Plugins 1.0 `mcp.json` with one stdio server, `notes`, whose
/// command is the script beside it.
const NOTES_PLUGINS_MCP: &str = r#"{
  "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
  "mcpServers": {
    "notes": {
      "type": "stdio",
      "command": "./server.sh",
      "args": ["--root", "${NOTES_ROOT}"]
    }
  }
}
"#;

// spec(MCP): The first form registers the servers declared in the source's `.mcp.json` or `mcp.json`.
// spec(MCP): `ap build` captures the source's directory.
// spec(MCP): A stdio server's `command` with a `/` that starts with neither `/` nor `$` names a file in it, and a bare name is looked up on `PATH`, as the harness does.
// spec(MCP): Every other value is written as it is, so `.` in `args` names the harness's working directory.
// spec(MCP): The adapter writes the servers from `MCP`, and `ap`'s own (see [Agents calling agents](#agents-calling-agents)), into a file it manages, and points the harness at it (`--mcp-config` for Claude Code) or writes it where the harness reads it, so a rebuild's changes reach a persisted home.
#[test]
fn a_local_mcp_source_registers_its_servers_for_claude_code() {
    let scratch = Scratch::new("mcp-local-claude");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nMCP ./servers\n");
    mcp_source(&dir.join("servers"), ".mcp.json", NOTES_MCP);

    let out = scratch.build(&dir, &[]);
    assert!(
        layer_lines(&out).contains(&("built".to_string(), "MCP ./servers".to_string())),
        "{out}"
    );
    let image = layer_image(&scratch, "notes", "MCP ./servers");
    let found = under(&image, &format!("{}/", mcp_dir(1)));
    assert_eq!(
        found["server.sh"],
        common::erofs::Entry::File(0o755, b"#!/bin/sh\nexec cat\n".to_vec())
    );
    assert!(found.contains_key(".mcp.json"), "{found:?}");

    let file = configured(&scratch, "notes", CLAUDE_MCP).expect("no MCP file");
    let command = format!("\"command\": \"{}/server.sh\"", mcp_dir(1));
    assert!(file.contains(&command), "{file}");
    assert!(file.contains("\"type\": \"stdio\""), "{file}");
    // A variable is left for Claude Code to expand in the guest.
    assert!(file.contains("\"${NOTES_ROOT}\""), "{file}");
    assert!(
        file.contains("\"NOTES_TOKEN\": \"${NOTES_TOKEN}\""),
        "{file}"
    );

    // A bare name, and an argument that names no file in the source, are
    // written as they are.
    let manifest = r#"{"mcpServers": {"node": {"command": "node", "args": ["./index.js"]}}}"#;
    fs::write(dir.join("servers/.mcp.json"), manifest).unwrap();
    scratch.build(&dir, &[]);
    let file = configured(&scratch, "notes", CLAUDE_MCP).expect("no MCP file");
    assert!(file.contains("\"command\": \"node\""), "{file}");
    assert!(file.contains("\"args\": [\"./index.js\"]"), "{file}");
    // The file is outside the agent's home, so a persisted home can't keep
    // an old one.
    assert!(!CLAUDE_MCP.starts_with("/home/agent"));
}

// spec(MCP): The first form registers the servers declared in the source's `.mcp.json` or `mcp.json`.
// spec(MCP): `ap build` captures the source's directory.
// spec(MCP): A stdio server's `command` with a `/` that starts with neither `/` nor `$` names a file in it, and a bare name is looked up on `PATH`, as the harness does.
// spec(MCP): Every other value is written as it is, so `.` in `args` names the harness's working directory.
// spec(MCP): The adapter writes the servers from `MCP`, and `ap`'s own (see [Agents calling agents](#agents-calling-agents)), into a file it manages, and points the harness at it (`--mcp-config` for Claude Code) or writes it where the harness reads it, so a rebuild's changes reach a persisted home.
#[test]
fn a_local_mcp_source_registers_its_servers_for_codex() {
    let scratch = Scratch::new("mcp-local-codex");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nMCP ./servers\n");
    mcp_source(&dir.join("servers"), "mcp.json", NOTES_PLUGINS_MCP);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let file = configured(&scratch, "notes", CODEX_MCP).expect("no MCP file");
    assert!(file.contains("[mcp_servers.\"notes\"]\n"), "{file}");
    let command = format!("command = \"{}/server.sh\"\n", mcp_dir(1));
    assert!(file.contains(&command), "{file}");
    assert!(
        file.contains("args = [\"--root\", \"${NOTES_ROOT}\"]\n"),
        "{file}"
    );
    assert!(!CODEX_MCP.starts_with("/home/agent"));
}

// spec(MCP): The second form registers a remote server that speaks MCP over HTTP.
#[test]
fn an_mcp_line_with_a_url_registers_a_remote_server() {
    for (harness, path, expected) in [
        (
            "claude",
            CLAUDE_MCP,
            "\"docs\": {\n      \"type\": \"http\",\n      \"url\": \"https://mcp.example.com/mcp\"\n    }",
        ),
        (
            "codex:0.171.0",
            CODEX_MCP,
            "[mcp_servers.\"docs\"]\nurl = \"https://mcp.example.com/mcp\"\n",
        ),
        (
            "opencode:2.5.1",
            OPENCODE_MCP,
            "\"docs\": {\n        \"type\": \"remote\",\n        \"url\": \"https://mcp.example.com/mcp\",",
        ),
    ] {
        let scratch = Scratch::new(&format!("mcp-url-{}", &harness[..5]));
        let dir = scratch.project(
            "notes",
            &format!("AGENT {harness}\nOS minimal\nMCP docs https://mcp.example.com/mcp\n"),
        );
        let out = scratch.build(&dir, &[]);
        // A server with a URL needs no layer of its own.
        assert!(
            !layer_lines(&out)
                .iter()
                .any(|(_, label)| label.starts_with("MCP")),
            "{out}"
        );
        let file = configured(&scratch, "notes", path).expect("no MCP file");
        assert!(file.contains(expected), "{harness}: {file}");
    }
}

// spec(MCP): A server from `MCP` named `ap` fails the build in every tier, and the error names the server and its line, because `ap`'s own server has that name.
#[test]
fn an_mcp_server_named_ap_fails_the_build_in_every_tier() {
    let error = "Agentfile:3: the MCP server `ap` has the name of `ap`'s own MCP server";
    for (tier, os) in TIERS {
        let scratch = Scratch::new(&format!("mcp-named-ap-{tier}"));
        let agentfile = format!("AGENT claude\n{os}\nMCP ap https://mcp.example.com/mcp\n");
        let dir = scratch.project("notes", &agentfile);
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{os}");
        let message = stderr(&output);
        assert!(message.contains(error), "{os}: {message}");
    }
    // A server that a source declares fails the same way.
    let scratch = Scratch::new("mcp-named-ap-source");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nMCP ./servers\n");
    mcp_source(
        &dir.join("servers"),
        ".mcp.json",
        &NOTES_MCP.replace("\"notes\"", "\"ap\""),
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.trim_end(), error, "{message}");
}

#[test]
fn an_agent_without_mcp_lines_has_no_mcp_file() {
    for (harness, path) in [
        ("claude", CLAUDE_MCP),
        ("codex:0.171.0", CODEX_MCP),
        ("antigravity:1.5.30", ANTIGRAVITY_MCP),
        ("opencode:2.5.1", OPENCODE_MCP),
    ] {
        let scratch = Scratch::new(&format!("mcp-none-{}", &harness[..5]));
        let dir = scratch.project("notes", &format!("AGENT {harness}\nOS minimal\n"));
        scratch.build(&dir, &[]);
        assert_eq!(configured(&scratch, "notes", path), None, "{harness}");
    }
}

// spec(MCP): A source with both files is read from `.mcp.json` for `claude`, and from `mcp.json`, Agent Plugins 1.0's file, for any other harness.
#[test]
fn a_source_with_both_files_is_read_from_the_targets_own() {
    let plugins = NOTES_PLUGINS_MCP.replace("\"notes\"", "\"plugins\"");
    for (harness, path, server) in [
        ("claude", CLAUDE_MCP, "notes"),
        ("codex:0.171.0", CODEX_MCP, "plugins"),
        ("antigravity:1.5.30", ANTIGRAVITY_MCP, "plugins"),
    ] {
        let scratch = Scratch::new(&format!("mcp-both-{}", &harness[..5]));
        let dir = scratch.project(
            "notes",
            &format!("AGENT {harness}\nOS minimal\nMCP ./servers\n"),
        );
        mcp_source(&dir.join("servers"), ".mcp.json", NOTES_MCP);
        fs::write(dir.join("servers/mcp.json"), &plugins).unwrap();
        scratch.build(&dir, &[]);
        let file = configured(&scratch, "notes", path).expect("no MCP file");
        let other = if server == "notes" {
            "plugins"
        } else {
            "notes"
        };
        assert!(file.contains(&format!("\"{server}\"")), "{harness}: {file}");
        assert!(!file.contains(&format!("\"{other}\"")), "{harness}: {file}");
    }
}

// spec(Build): Layers are independent, so changing one instruction rebuilds only that layer.
#[test]
fn an_mcp_layer_is_a_hit_until_a_file_in_it_changes() {
    let scratch = Scratch::new("mcp-hit");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nMCP ./servers\nMCP docs https://mcp.example.com/mcp\n",
    );
    mcp_source(&dir.join("servers"), ".mcp.json", NOTES_MCP);
    scratch.build(&dir, &[]);
    let before = snapshot(&scratch.store());

    let second = layer_lines(&scratch.build(&dir, &[]));
    assert!(
        second.iter().all(|(status, _)| status == "hit"),
        "{second:?}"
    );
    assert_eq!(snapshot(&scratch.store()), before);

    fs::write(dir.join("servers/server.sh"), "#!/bin/sh\nexec tee\n").unwrap();
    let third = layer_lines(&scratch.build(&dir, &[]));
    let statuses: Vec<(&str, &str)> = (third.iter())
        .map(|(status, label)| (status.as_str(), label.as_str()))
        .collect();
    assert_eq!(
        statuses[2..],
        [("built", "MCP ./servers"), ("hit", "harness configuration")],
        "{third:?}"
    );
}

// spec(PLUGIN): The same holds for a server that breaks the format of the file that an [`MCP`](#mcp) source is read from.
#[test]
fn an_mcp_source_with_no_manifest_or_a_rejected_one_fails() {
    let scratch = Scratch::new("mcp-bad");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nMCP ./empty\nMCP ./broken\n",
    );
    fs::create_dir_all(dir.join("empty")).unwrap();
    mcp_source(
        &dir.join("broken"),
        ".mcp.json",
        r#"{"mcpServers": {"good": {"command": "true"}, "bad": {"command": 7}}}"#,
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 2, "{message}");
    assert!(lines[0].starts_with("Agentfile:3: "), "{message}");
    assert!(lines[0].contains(".mcp.json"), "{message}");
    assert!(lines[0].contains("mcp.json"), "{message}");
    assert!(
        lines[0].contains(&dir.join("empty").display().to_string()),
        "{message}"
    );
    assert!(lines[1].starts_with("Agentfile:4: "), "{message}");
    let file = dir.join("broken/.mcp.json");
    assert!(lines[1].contains(&file.display().to_string()), "{message}");
    assert!(lines[1].contains("`bad`"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(PLUGIN): Two components that the harness shows by the same name, from any combination of `PLUGIN`, `SKILL`, and `MCP` instructions, are an error.
#[test]
fn two_mcp_servers_with_one_name_fail_and_the_error_names_both_lines() {
    let scratch = Scratch::new("mcp-twice");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nMCP ./one\nMCP ./two\nMCP notes https://mcp.example.com/mcp\n",
    );
    mcp_source(&dir.join("one"), ".mcp.json", NOTES_MCP);
    mcp_source(&dir.join("two"), ".mcp.json", NOTES_MCP);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 2, "{message}");
    for (line, number) in lines.iter().zip(4..) {
        assert!(
            line.starts_with(&format!("Agentfile:{number}: ")),
            "{message}"
        );
        assert!(line.contains("`notes`"), "{message}");
        assert!(line.contains("line 3"), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

/// Writes an agent whose source declares an `sse`, a `ws`, and a stdio
/// server, and returns its directory.
fn transports(scratch: &Scratch, harness: &str) -> PathBuf {
    let agentfile = format!("AGENT {harness}\nOS minimal\nMCP ./servers\n");
    let dir = scratch.project("notes", &agentfile);
    mcp_source(
        &dir.join("servers"),
        ".mcp.json",
        r#"{"mcpServers": {
          "events": {"type": "sse", "url": "https://mcp.example.com/sse"},
          "socket": {"type": "ws", "url": "wss://mcp.example.com/ws"},
          "notes": {"command": "./server.sh"}
        }}"#,
    );
    dir
}

/// Checks that the agent of `transports` at `dir` builds with a warning for
/// its `sse` and its `ws` server, and without them in the file at `path`, and
/// that it doesn't build with `--strict`.
fn leaves_out_sse_and_ws(scratch: &Scratch, dir: &Path, path: &str) {
    let output = scratch.ap(dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 2, "{message}");
    for (line, server) in lines.iter().zip(["events", "socket"]) {
        assert!(line.starts_with("Agentfile:3: warning: "), "{message}");
        assert!(line.contains(&format!("`{server}`")), "{message}");
    }
    let file = configured(scratch, "notes", path).expect("no MCP file");
    assert!(file.contains("\"notes\""), "{file}");
    assert!(
        !file.contains("events") && !file.contains("socket"),
        "{file}"
    );

    let output = scratch.ap(dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).starts_with("Agentfile:3: "),
        "{}",
        stderr(&output)
    );
}

// spec(MCP under Antigravity): Antigravity has neither `sse` nor `ws`, so under `AGENT antigravity`, a server with either transport gets the build warning that [MCP](#mcp) gives for a transport the harness doesn't have, and isn't registered.
// spec(Build): `ap build --strict` turns warnings into errors.
#[test]
fn a_transport_antigravity_doesnt_have_is_a_warning() {
    let scratch = Scratch::new("mcp-sse-antigravity");
    let dir = transports(&scratch, "antigravity:1.5.30");
    leaves_out_sse_and_ws(&scratch, &dir, ANTIGRAVITY_MCP);
}

// spec(MCP under OpenCode): OpenCode has neither `sse` nor `ws`, so under OpenCode, a server with either transport gets the build warning that [MCP](#mcp) gives for a transport the harness doesn't have, and isn't registered.
// spec(Build): `ap build --strict` turns warnings into errors.
#[test]
fn a_transport_opencode_doesnt_have_is_a_warning() {
    let scratch = Scratch::new("mcp-sse-opencode");
    let dir = transports(&scratch, "opencode:2.5.1");
    leaves_out_sse_and_ws(&scratch, &dir, OPENCODE_MCP);
}

// spec(MCP): A server whose transport the harness doesn't have, `sse` or `ws` on Codex, produces a build warning that names it, and isn't registered.
// spec(Build): `ap build --strict` turns warnings into errors.
#[test]
fn a_transport_codex_doesnt_have_is_a_warning() {
    let scratch = Scratch::new("mcp-sse-codex");
    let dir = transports(&scratch, "codex:0.171.0");
    leaves_out_sse_and_ws(&scratch, &dir, CODEX_MCP);

    // Claude Code has both.
    scratch.write_agentfile(&dir, "AGENT claude\nOS minimal\nMCP ./servers\nNETWORK +\n");
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let file = configured(&scratch, "notes", CLAUDE_MCP).expect("no MCP file");
    assert!(file.contains("\"type\": \"sse\""), "{file}");
    assert!(file.contains("\"type\": \"ws\""), "{file}");
}

// spec(MCP under Codex): On Codex, a server whose name the locked version won't start fails the build, and the error names the server.
// spec(MCP under Codex): Codex 0.152.0 and later start a name made of ASCII letters, digits, and `_-:@/.`, and older versions start one made of ASCII letters, digits, and `_-`.
#[test]
fn a_name_codex_wont_start_fails_the_build() {
    let scratch = Scratch::new("mcp-name-codex");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nMCP ./servers\n");
    // A `.mcp.json` with a stdio server by each name.
    let manifest = |names: &[&str]| {
        let servers: Vec<String> = (names.iter())
            .map(|name| format!("{name:?}: {{\"command\": \"./server.sh\"}}"))
            .collect();
        format!("{{\"mcpServers\": {{{}}}}}", servers.join(", "))
    };
    let names = [
        "a b", "a+b", "a~b", "é", "a.b", "a:b", "a/b", "a@b", "Ab_9-x",
    ];
    mcp_source(&dir.join("servers"), ".mcp.json", &manifest(&names));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    let refused: Vec<&str> = (names.iter().copied())
        .filter(|name| lines.iter().any(|line| line.contains(&format!("`{name}`"))))
        .collect();
    assert_eq!(refused, ["a b", "a+b", "a~b", "é"], "{message}");
    assert_eq!(lines.len(), refused.len(), "{message}");
    for line in lines {
        assert!(line.starts_with("Agentfile:3: Codex 0.171.0 "), "{message}");
    }
    assert!(scratch.agents().get("notes").unwrap().is_none());

    // Codex 0.151.0 starts no name with `:`, `@`, `/`, or `.`.
    let names = ["a.b", "a:b", "a/b", "a@b", "Ab_9-x"];
    mcp_source(&dir.join("servers"), ".mcp.json", &manifest(&names));
    scratch.write_agentfile(&dir, "AGENT codex:0.151.0\nOS minimal\nMCP ./servers\n");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    let refused: Vec<&str> = (names.iter().copied())
        .filter(|name| lines.iter().any(|line| line.contains(&format!("`{name}`"))))
        .collect();
    assert_eq!(refused, ["a.b", "a:b", "a/b", "a@b"], "{message}");
    assert_eq!(lines.len(), refused.len(), "{message}");
    for line in lines {
        assert!(line.starts_with("Agentfile:3: Codex 0.151.0 "), "{message}");
    }

    // Codex 0.171.0 starts them all, so they build.
    scratch.write_agentfile(&dir, "AGENT codex:0.171.0\nOS minimal\nMCP ./servers\n");
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let file = configured(&scratch, "notes", CODEX_MCP).expect("no MCP file");
    for name in names {
        assert!(file.contains(&format!("{name:?}")), "{file}");
    }
}

// spec(MCP): A `.mcp.json` with no `mcpServers` key is read as the servers themselves, as Claude Code reads a plugin's.
// spec(MCP): `ap` drops the keys of a server that it doesn't translate, such as Claude Code's `headersHelper` and `oauth`, even for Claude Code.
#[test]
fn a_flat_mcp_json_registers_its_servers_and_unknown_keys_are_dropped() {
    let scratch = Scratch::new("mcp-flat");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nMCP ./servers\n");
    mcp_source(
        &dir.join("servers"),
        ".mcp.json",
        r#"{"docs": {"type": "http", "url": "https://mcp.example.com/mcp",
          "headersHelper": "./headers.sh", "oauth": {"clientId": "x"}}}"#,
    );
    scratch.build(&dir, &[]);
    let file = configured(&scratch, "notes", CLAUDE_MCP).expect("no MCP file");
    assert!(file.contains("\"docs\""), "{file}");
    assert!(!file.contains("headersHelper"), "{file}");
    assert!(!file.contains("oauth"), "{file}");
}

/// A `.mcp.json` whose servers name files in their source by relative
/// arguments and by `${CLAUDE_PLUGIN_ROOT}`, beside arguments that name no
/// file in it.
const FILES_MCP: &str = r#"{"mcpServers": {
  "node": {"command": "node", "args": ["./dist/index.js", "--again", "dist/index.js",
    "-y", "@scope/server", "./missing.js", ".", "dist", "../servers/server.sh",
    "config.json", "./link.js", "dist/index.js/"]},
  "plugin": {"command": "${CLAUDE_PLUGIN_ROOT}/server.sh",
    "args": ["--config", "${CLAUDE_PLUGIN_ROOT}/config.json"],
    "env": {"DATA": "${CLAUDE_PLUGIN_ROOT}/data"}}
}}"#;

// spec(MCP): `${CLAUDE_PLUGIN_ROOT}` in a stdio server's `command`, `args`, or `env` names the source's directory on every harness, as it names a plugin's directory in Claude Code.
// spec(MCP): An argument that is a relative path to a file in the source's directory names that file, as in `"args": ["./dist/index.js"]`.
// spec(MCP): Every other value is written as it is, so `.` in `args` names the harness's working directory.
// spec(MCP under OpenCode): Under OpenCode, `${CLAUDE_PLUGIN_ROOT}`, `${PLUGIN_ROOT}`, `${PLUGIN_DATA}`, and a relative `cwd` name the directories that [MCP](#mcp) says, because `ap` writes each directory's path in the guest in their place.
#[test]
fn an_mcp_server_finds_a_file_in_its_source_by_an_argument_or_the_plugin_root() {
    for (harness, path) in [
        ("claude", CLAUDE_MCP),
        ("codex:0.171.0", CODEX_MCP),
        ("antigravity:1.5.30", ANTIGRAVITY_MCP),
        ("opencode:2.5.1", OPENCODE_MCP),
    ] {
        let scratch = Scratch::new(&format!("mcp-files-{}", &harness[..5]));
        let dir = scratch.project(
            "notes",
            &format!("AGENT {harness}\nOS minimal\nMCP ./servers\n"),
        );
        let source = dir.join("servers");
        mcp_source(&source, ".mcp.json", FILES_MCP);
        fs::create_dir_all(source.join("dist")).unwrap();
        fs::write(source.join("dist/index.js"), "").unwrap();
        fs::write(source.join("config.json"), "{}").unwrap();
        std::os::unix::fs::symlink("dist/index.js", source.join("link.js")).unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        // Codex gets no `${VAR}` to warn about.
        assert_eq!(stderr(&output), "", "{harness}");

        let file = configured(&scratch, "notes", path).expect("no MCP file");
        let at = |rest: &str| format!("\"{}/{rest}\"", mcp_dir(1));
        assert_eq!(file.matches(&at("dist/index.js")).count(), 2, "{file}");
        assert_eq!(file.matches(&at("config.json")).count(), 2, "{file}");
        for value in ["server.sh", "data", "link.js"] {
            assert!(file.contains(&at(value)), "{harness}: {value}: {file}");
        }
        assert!(!file.contains("CLAUDE_PLUGIN_ROOT"), "{file}");
        // What names no file in the source is written as it is.
        for value in [
            "@scope/server",
            "./missing.js",
            ".",
            "dist",
            "../servers/server.sh",
            "dist/index.js/",
        ] {
            assert!(
                file.contains(&format!("\"{value}\"")),
                "{harness}: {value}: {file}"
            );
        }
    }
}

// spec(MCP): A relative `command` that leaves the directory, such as `../tools/server`, fails the build, and the error names the server.
#[test]
fn a_relative_command_that_leaves_the_source_fails() {
    let scratch = Scratch::new("mcp-leaves");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nMCP ./servers\n");
    mcp_source(
        &dir.join("servers"),
        ".mcp.json",
        r#"{"mcpServers": {
          "up": {"command": "../tools/server"},
          "around": {"command": "./bin/../../tools/server"},
          "doubled": {"command": ".//../tools/server"},
          "inside": {"command": "./bin/../server.sh"}
        }}"#,
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 3, "{message}");
    for (server, command) in [
        ("up", "../tools/server"),
        ("around", "./bin/../../tools/server"),
        ("doubled", ".//../tools/server"),
    ] {
        let line = (lines.iter())
            .find(|line| line.contains(&format!("`{server}`")))
            .unwrap_or_else(|| panic!("{message}"));
        assert!(line.starts_with("Agentfile:3: "), "{message}");
        assert!(line.contains(&format!("`{command}`")), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

/// An Agent Plugins `mcp.json` whose servers print the directory they start
/// in, from each form of `cwd` in the source's directory, and their
/// arguments.
const CWD_MCP: &str = r#"{
  "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
  "mcpServers": {
    "relative": {"type": "stdio", "command": "./pwd.sh", "args": ["a b", "c"],
      "cwd": "./data"},
    "root": {"type": "stdio", "command": "./pwd.sh", "cwd": "${PLUGIN_ROOT}"},
    "below": {"type": "stdio", "command": "./pwd.sh", "cwd": "${PLUGIN_ROOT}/data/"}
  }
}"#;

/// The directory each server in [`CWD_MCP`] starts in, below the source's,
/// and the arguments it prints after it, one to a line.
const CWD_STARTS: [(&str, &str, &str); 3] = [
    ("relative", "data", "a b\nc\n"),
    ("root", "", ""),
    ("below", "data", ""),
];

/// `at` below `dir`, or `dir` when `at` is empty.
fn below(dir: &str, at: &str) -> String {
    match at {
        "" => dir.to_string(),
        at => format!("{dir}/{at}"),
    }
}

// spec(MCP): A stdio server's relative `cwd`, or one that starts with `${PLUGIN_ROOT}`, names a directory in the source's directory, and the server starts there on every harness.
// spec(MCP under Claude Code): Claude Code ignores a `cwd` in its configuration, so the adapter starts a stdio server with a `cwd` through `/bin/sh`, which changes to the directory first.
// spec(MCP under OpenCode): Under OpenCode, `${CLAUDE_PLUGIN_ROOT}`, `${PLUGIN_ROOT}`, `${PLUGIN_DATA}`, and a relative `cwd` name the directories that [MCP](#mcp) says, because `ap` writes each directory's path in the guest in their place.
#[test]
fn an_mcp_server_starts_in_the_directory_its_cwd_names() {
    for harness in [
        "claude",
        "codex:0.171.0",
        "antigravity:1.5.30",
        "opencode:2.5.1",
    ] {
        let scratch = Scratch::new(&format!("mcp-cwd-{}", &harness[..5]));
        let dir = scratch.project(
            "notes",
            &format!("AGENT {harness}\nOS minimal\nMCP ./servers\n"),
        );
        let source = dir.join("servers");
        mcp_source(&source, "mcp.json", CWD_MCP);
        fs::create_dir_all(source.join("data")).unwrap();
        fs::write(
            source.join("pwd.sh"),
            "#!/bin/sh\npwd -P\nfor arg in \"$@\"; do printf '%s\\n' \"$arg\"; done\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(source.join("pwd.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

        let native: Option<(&str, &[&str])> = match &harness[..5] {
            "antig" => Some((ANTIGRAVITY_MCP, &["mcpServers"])),
            "openc" => Some((OPENCODE_MCP, &["mcp", "servers"])),
            _ => None,
        };
        if let Some((path, keys)) = native {
            let file = configured(&scratch, "notes", path).expect("no MCP file");
            for (name, at, _) in CWD_STARTS {
                let server = json_server(&file, keys, name);
                assert_eq!(
                    server.get("cwd").and_then(extensions::json::Value::as_str),
                    Some(below(&mcp_dir(1), at).as_str()),
                    "{name}: {file}"
                );
            }
            continue;
        }
        if harness != "claude" {
            let file = configured(&scratch, "notes", CODEX_MCP).expect("no MCP file");
            for (name, at, _) in CWD_STARTS {
                let table = format!("[mcp_servers.\"{name}\"]\n");
                let start = file.find(&table).unwrap_or_else(|| panic!("{file}"));
                let rest = &file[start + table.len()..];
                let table = &rest[..rest.find("\n[").unwrap_or(rest.len())];
                let cwd = format!("cwd = \"{}\"\n", below(&mcp_dir(1), at));
                assert!(table.contains(&cwd), "{name}: {file}");
            }
            continue;
        }
        // Each server's command runs on the host, from the source in place
        // of its capture, and prints where it started.
        let file = configured(&scratch, "notes", CLAUDE_MCP).expect("no MCP file");
        let parsed = extensions::json::parse(&file).expect("not JSON");
        let host = source.canonicalize().unwrap();
        let host = host.to_str().unwrap();
        for (name, at, printed_args) in CWD_STARTS {
            let server = (parsed
                .get("mcpServers")
                .and_then(|servers| servers.get(name)))
            .unwrap_or_else(|| panic!("{name}: {file}"));
            let text = |value: &extensions::json::Value| {
                value.as_str().unwrap().replace(&mcp_dir(1), host)
            };
            let command = text(server.get("command").unwrap());
            assert_eq!(command, "/bin/sh", "{name}: {file}");
            assert!(server.get("cwd").is_none(), "{name}: {file}");
            let args: Vec<String> = server
                .get("args")
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .map(text)
                .collect();
            let output = Command::new(&command)
                .args(&args)
                .current_dir(&scratch.home)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(0), "{name}: {}", stderr(&output));
            let printed = String::from_utf8(output.stdout).unwrap();
            let expected = format!("{}\n{printed_args}", below(host, at));
            assert_eq!(printed, expected, "{name}");
        }
    }
}

// spec(MCP under Codex): A server with any other `${VAR}` produces a build warning that names it, and gets the text as it is.
#[test]
fn a_variable_in_a_cwd_is_a_warning_on_codex() {
    let scratch = Scratch::new("mcp-cwd-variable");
    let dir = scratch.project(
        "notes",
        "AGENT codex:0.171.0\nOS minimal\nMCP ./servers\nENV NOTES_DIR dir\n",
    );
    let manifest = NOTES_PLUGINS_MCP.replace("${NOTES_ROOT}", "notes").replace(
        "\"type\": \"stdio\",",
        "\"type\": \"stdio\",\n      \"cwd\": \"./${NOTES_DIR}\",",
    );
    mcp_source(&dir.join("servers"), "mcp.json", &manifest);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:3: warning: "), "{message}");
    assert!(message.contains("`notes`"), "{message}");
    let file = configured(&scratch, "notes", CODEX_MCP).expect("no MCP file");
    let cwd = format!("cwd = \"{}/${{NOTES_DIR}}\"\n", mcp_dir(1));
    assert!(file.contains(&cwd), "{file}");
}

/// The plugin data directory of the `MCP` source `./servers`, from
/// `printf ./servers | sha256sum`.
const SERVERS_DATA: &str = "/home/agent/.local/share/ap/mcp/447c1124d0c85856";

/// The plugin data directory of the `MCP` source `./more`, from
/// `printf ./more | sha256sum`.
const MORE_DATA: &str = "/home/agent/.local/share/ap/mcp/532dc8860f38835d";

/// An Agent Plugins `mcp.json` whose server `notes` names its plugin data
/// directory in its `cwd`, an argument, and its `env`.
const DATA_MCP: &str = r#"{
  "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
  "mcpServers": {
    "notes": {"type": "stdio", "command": "./server.sh",
      "args": ["--data", "${PLUGIN_DATA}/notes"], "env": {"NOTES_DIR": "${PLUGIN_DATA}"},
      "cwd": "${PLUGIN_DATA}/cache/../index/"}
  }
}"#;

/// An Agent Plugins `mcp.json` whose server `more` names its plugin data
/// directory nowhere.
const MORE_MCP: &str = r#"{
  "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
  "mcpServers": {"more": {"type": "stdio", "command": "./server.sh"}}
}"#;

// spec(MCP): Each `MCP` line with a local source has a plugin data directory, as Agent Plugins 1.0 defines one, at `~/.local/share/ap/mcp/<id>`, where `<id>` is the first 16 hex digits of the SHA-256 of the source as written.
// spec(MCP): `ap build` makes the directory, empty, in the image, and the agent owns it.
// spec(MCP): `${PLUGIN_DATA}` in a stdio server's `args`, `env`, or `cwd` names that directory on every harness, and the adapter sets `PLUGIN_DATA` to it in the server's environment.
// spec(MCP): `ap build` makes a `cwd` in it too.
// spec(MCP under OpenCode): Under OpenCode, `${CLAUDE_PLUGIN_ROOT}`, `${PLUGIN_ROOT}`, `${PLUGIN_DATA}`, and a relative `cwd` name the directories that [MCP](#mcp) says, because `ap` writes each directory's path in the guest in their place.
#[test]
fn an_mcp_server_gets_a_plugin_data_directory() {
    for harness in [
        "claude",
        "codex:0.171.0",
        "antigravity:1.5.30",
        "opencode:2.5.1",
    ] {
        let scratch = Scratch::new(&format!("mcp-data-{}", &harness[..5]));
        // `./servers` is on the second line it can take, and `./more` on
        // the first.
        let dir = scratch.project(
            "notes",
            &format!("AGENT {harness}\nOS minimal\nMCP ./more\nMCP ./servers\n"),
        );
        mcp_source(&dir.join("servers"), "mcp.json", DATA_MCP);
        mcp_source(&dir.join("more"), "mcp.json", MORE_MCP);
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        // Codex gets no `${VAR}` to warn about.
        assert_eq!(stderr(&output), "", "{harness}");

        // Each directory is empty, but for the `cwd` that `notes` starts in,
        // which has no `..` in it.
        let image = layer_image(&scratch, "notes", "harness configuration");
        let (found, owners) = common::erofs::read_image(&image);
        let agent = (guest::agent::ID as u16, guest::agent::ID as u16);
        let index = format!("{SERVERS_DATA}/index");
        for (data, made) in [(SERVERS_DATA, vec![&index]), (MORE_DATA, vec![])] {
            let inside: Vec<&String> = (found.keys())
                .filter(|path| path.starts_with(&format!("{data}/")))
                .collect();
            assert_eq!(inside, made, "{harness}");
            for path in std::iter::once(data).chain(made.iter().map(|path| path.as_str())) {
                assert_eq!(found[path], common::erofs::Entry::Dir(0o755), "{path}");
                assert_eq!(owners[path], agent, "{path}");
            }
        }

        let notes = format!("{SERVERS_DATA}/notes");
        if harness == "claude" {
            let file = configured(&scratch, "notes", CLAUDE_MCP).expect("no MCP file");
            let parsed = extensions::json::parse(&file).expect("not JSON");
            let server = |name: &str| {
                (parsed.get("mcpServers").and_then(|all| all.get(name)))
                    .unwrap_or_else(|| panic!("{name}: {file}"))
                    .clone()
            };
            let text = |value: &extensions::json::Value| value.as_str().unwrap().to_string();
            let (more, served) = (server("more"), server("notes"));
            assert_eq!(
                text(more.get("command").unwrap()),
                format!("{}/server.sh", mcp_dir(1))
            );
            assert!(more.get("args").is_none(), "{file}");
            let env = more.get("env").unwrap().as_object().unwrap();
            assert_eq!(env.len(), 1, "{file}");
            assert_eq!(
                text(more.get("env").unwrap().get("PLUGIN_DATA").unwrap()),
                MORE_DATA
            );

            assert_eq!(text(served.get("command").unwrap()), "/bin/sh", "{file}");
            let args: Vec<String> = (served.get("args").unwrap().as_array().unwrap().iter())
                .map(text)
                .collect();
            let command = format!("{}/server.sh", mcp_dir(2));
            assert_eq!(args[3..], [&index, &command, "--data", &notes], "{file}");
            let env = served.get("env").unwrap();
            for key in ["NOTES_DIR", "PLUGIN_DATA"] {
                assert_eq!(text(env.get(key).unwrap()), SERVERS_DATA, "{key}: {file}");
            }
            continue;
        }
        if harness.starts_with("antigravity") {
            let file = configured(&scratch, "notes", ANTIGRAVITY_MCP).expect("no MCP file");
            let parsed = extensions::json::parse(&file).expect("not JSON");
            let server = |name: &str| {
                (parsed.get("mcpServers").and_then(|all| all.get(name)))
                    .unwrap_or_else(|| panic!("{name}: {file}"))
                    .clone()
            };
            let text = |value: &extensions::json::Value| value.as_str().unwrap().to_string();
            let (more, served) = (server("more"), server("notes"));
            assert_eq!(
                text(more.get("command").unwrap()),
                format!("{}/server.sh", mcp_dir(1))
            );
            assert!(more.get("args").is_none(), "{file}");
            assert_eq!(
                text(more.get("env").unwrap().get("PLUGIN_DATA").unwrap()),
                MORE_DATA
            );
            assert_eq!(
                text(served.get("command").unwrap()),
                format!("{}/server.sh", mcp_dir(2))
            );
            let args: Vec<String> = (served.get("args").unwrap().as_array().unwrap().iter())
                .map(text)
                .collect();
            assert_eq!(args, ["--data", &notes], "{file}");
            assert_eq!(text(served.get("cwd").unwrap()), index, "{file}");
            let env = served.get("env").unwrap();
            for key in ["NOTES_DIR", "PLUGIN_DATA"] {
                assert_eq!(text(env.get(key).unwrap()), SERVERS_DATA, "{key}: {file}");
            }
            continue;
        }
        if harness.starts_with("opencode") {
            let file = configured(&scratch, "notes", OPENCODE_MCP).expect("no MCP file");
            let member = |name: &str, key: &str| {
                let server = json_server(&file, &["mcp", "servers"], name);
                let value = server.get(key).unwrap_or_else(|| panic!("{key}: {file}"));
                extensions::json::text(value, extensions::json::Layout::Spaced)
            };
            let more = format!("[\"{}/server.sh\"]", mcp_dir(1));
            assert_eq!(member("more", "command"), more);
            let more = format!("{{\"PLUGIN_DATA\": \"{MORE_DATA}\"}}");
            assert_eq!(member("more", "environment"), more);
            let command = format!("[\"{}/server.sh\", \"--data\", \"{notes}\"]", mcp_dir(2));
            assert_eq!(member("notes", "command"), command);
            assert_eq!(member("notes", "cwd"), format!("\"{index}\""));
            let env = format!(
                "{{\"NOTES_DIR\": \"{SERVERS_DATA}\", \"PLUGIN_DATA\": \"{SERVERS_DATA}\"}}"
            );
            assert_eq!(member("notes", "environment"), env);
            continue;
        }
        let file = configured(&scratch, "notes", CODEX_MCP).expect("no MCP file");
        let table = |name: &str| {
            let table = format!("[mcp_servers.\"{name}\"]\n");
            let start = file.find(&table).unwrap_or_else(|| panic!("{file}"));
            let rest = &file[start + table.len()..];
            rest[..rest.find("\n[").unwrap_or(rest.len())].to_string()
        };
        let more = format!(
            "command = \"{}/server.sh\"\nenv = {{ \"PLUGIN_DATA\" = \"{MORE_DATA}\" }}\n",
            mcp_dir(1)
        );
        assert_eq!(table("more"), more, "{file}");
        let notes = [
            format!("args = [\"--data\", \"{notes}\"]\n"),
            format!("cwd = \"{index}\"\n"),
            format!(
                "env = {{ \"NOTES_DIR\" = \"{SERVERS_DATA}\", \"PLUGIN_DATA\" = \"{SERVERS_DATA}\" }}\n"
            ),
        ];
        let served = table("notes");
        for line in notes {
            assert!(served.contains(&line), "{line}: {file}");
        }
    }
}

// spec(MCP under Codex): A server with any other `${VAR}` produces a build warning that names it, and gets the text as it is.
// spec(MCP under Codex): `ap build --strict` makes that an error.
#[test]
fn a_variable_codex_wont_expand_is_a_warning() {
    let scratch = Scratch::new("mcp-variable-codex");
    let dir = scratch.project(
        "notes",
        "AGENT codex:0.171.0\nOS minimal\nMCP ./servers\nMCP plain https://mcp.example.com/mcp\nNETWORK +\nENV NOTES_ROOT /notes\n",
    );
    mcp_source(&dir.join("servers"), "mcp.json", NOTES_PLUGINS_MCP);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:3: warning: "), "{message}");
    assert!(message.contains("`notes`"), "{message}");
    let file = configured(&scratch, "notes", CODEX_MCP).expect("no MCP file");
    assert!(file.contains("\"${NOTES_ROOT}\""), "{file}");

    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).starts_with("Agentfile:3: "),
        "{}",
        stderr(&output)
    );

    // Claude Code expands it.
    scratch.write_agentfile(
        &dir,
        "AGENT claude\nOS minimal\nMCP ./servers\nENV NOTES_ROOT /notes\n",
    );
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

// spec(MCP under OpenCode): On OpenCode, the adapter writes each `${VAR}` as OpenCode's `{env:VAR}`, which OpenCode replaces with the variable's value in the guest when it reads the file, and with nothing when the variable is unset.
// spec(MCP under OpenCode): A server with a `${VAR:-default}` produces a build warning that names it, and gets the text as it is, because OpenCode has no default.
// spec(MCP under OpenCode): `ap build --strict` makes that an error.
#[test]
fn a_variable_with_a_default_is_a_warning_on_opencode() {
    let scratch = Scratch::new("mcp-default-opencode");
    let dir = scratch.project(
        "notes",
        "AGENT opencode:2.5.1\nOS minimal\nENV NOTES_ROOT /notes\nMCP ./servers\n",
    );
    let source = dir.join("servers");
    mcp_source(&source, "mcp.json", NOTES_PLUGINS_MCP);
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let file = configured(&scratch, "notes", OPENCODE_MCP).expect("no MCP file");
    assert!(file.contains("\"{env:NOTES_ROOT}\""), "{file}");

    let manifest = NOTES_PLUGINS_MCP.replace("${NOTES_ROOT}", "${NOTES_ROOT:-/srv}");
    mcp_source(&source, "mcp.json", &manifest);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:4: warning: "), "{message}");
    assert!(message.contains("`notes`"), "{message}");
    let file = configured(&scratch, "notes", OPENCODE_MCP).expect("no MCP file");
    assert!(file.contains("\"${NOTES_ROOT:-/srv}\""), "{file}");

    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:4: "), "{message}");
}

// spec(SKILL under OpenCode): Under OpenCode, the harness's skills directory is `~/.config/opencode/skills`.
#[test]
fn an_opencode_agent_gets_its_skill_and_aps_own_server() {
    let scratch = Scratch::new("opencode-extensions");
    let dir = scratch.project(
        "notes",
        "AGENT opencode:2.5.1\nOS minimal\nSKILL ./lint\nPOLICY +reviewer\n",
    );
    fs::create_dir_all(dir.join("lint")).unwrap();
    let skill = "---\nname: lint\ndescription: Lints the code.\n---\n\nRun the linter.\n";
    fs::write(dir.join("lint/SKILL.md"), skill).unwrap();
    let out = scratch.build(&dir, &[]);
    let built = ("built".to_string(), "SKILL ./lint".to_string());
    assert!(layer_lines(&out).contains(&built), "{out}");
    let image = layer_image(&scratch, "notes", "SKILL ./lint");
    let found = under(&image, "/home/agent/.config/opencode/skills/");
    assert!(found.contains_key("lint/SKILL.md"), "{found:?}");
    let file = configured(&scratch, "notes", OPENCODE_MCP).expect("no MCP file");
    let own = json_server(&file, &["mcp", "servers"], "ap");
    let url = own.get("url").and_then(extensions::json::Value::as_str);
    assert_eq!(url, Some("http://127.0.0.1:999/mcp"), "{file}");
}

/// Adds `text` to the end of the file at `path`, which it makes if needed.
fn append(path: &Path, text: &str) {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

const CLAUDE_PLUGINS: &str = "/etc/ap/plugins";
const CODEX_PLUGINS: &str = "/home/agent/.codex/plugins/cache/ap";

/// Writes a Claude Code plugin at `dir`: its manifest, named `name`, unless
/// `name` is `None`, the skill `lint`, the command `hello`, and the MCP
/// server `notes` in `.mcp.json`, whose command is the script beside it.
fn claude_plugin(dir: &Path, name: Option<&str>) {
    fs::create_dir_all(dir.join("skills/lint")).unwrap();
    fs::create_dir_all(dir.join("commands")).unwrap();
    if let Some(name) = name {
        fs::create_dir_all(dir.join(".claude-plugin")).unwrap();
        fs::write(
            dir.join(".claude-plugin/plugin.json"),
            format!("{{\"name\": \"{name}\"}}\n"),
        )
        .unwrap();
    }
    fs::write(
        dir.join("skills/lint/SKILL.md"),
        "---\nname: lint\ndescription: Lints the code.\n---\n\nRun the linter.\n",
    )
    .unwrap();
    fs::write(
        dir.join("commands/hello.md"),
        "---\ndescription: Says hello.\n---\n\nSay hello.\n",
    )
    .unwrap();
    fs::write(
        dir.join(".mcp.json"),
        "{\"mcpServers\": {\"notes\": {\"command\": \"${CLAUDE_PLUGIN_ROOT}/server.sh\"}}}\n",
    )
    .unwrap();
    plugin_script(dir);
}

/// Writes an Agent Plugins 1.0 plugin named `name` at `dir`: its root
/// `plugin.json`, the skill `lint`, and the MCP server `notes` in
/// `mcp.json`, whose command is the script beside it.
fn agent_plugin(dir: &Path, name: &str) {
    fs::create_dir_all(dir.join("skills/lint")).unwrap();
    fs::write(
        dir.join("plugin.json"),
        format!(
            "{{\"$schema\": \"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json\", \
             \"name\": \"{name}\"}}\n"
        ),
    )
    .unwrap();
    fs::write(
        dir.join("skills/lint/SKILL.md"),
        "---\nname: lint\ndescription: Lints the code.\n---\n\nRun the linter.\n",
    )
    .unwrap();
    fs::write(
        dir.join("mcp.json"),
        "{\"$schema\": \"https://agent-plugins.org/schemas/1.0.0/mcp.schema.json\", \
         \"mcpServers\": {\"notes\": {\"type\": \"stdio\", \"command\": \"./server.sh\"}}}\n",
    )
    .unwrap();
    plugin_script(dir);
}

/// Writes the script a plugin's server runs, executable, and gives the
/// plugin's files modes that don't depend on the umask.
fn plugin_script(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(dir.join("server.sh"), "#!/bin/sh\nexec cat\n").unwrap();
    fs::set_permissions(dir.join("server.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    let files = [
        "skills/lint/SKILL.md",
        ".claude-plugin/plugin.json",
        "plugin.json",
        "commands/hello.md",
        ".mcp.json",
        "mcp.json",
    ];
    for file in files
        .map(|file| dir.join(file))
        .iter()
        .filter(|path| path.exists())
    {
        fs::set_permissions(file, fs::Permissions::from_mode(0o644)).unwrap();
    }
}

/// The files a `PLUGIN` layer puts in the plugin directory `dir`, each with
/// what it holds.
fn plugin_files(
    scratch: &Scratch,
    name: &str,
    label: &str,
    dir: &str,
) -> BTreeMap<String, common::erofs::Entry> {
    let image = layer_image(scratch, name, label);
    (under(&image, &format!("{dir}/")).into_iter())
        .filter(|(_, entry)| !matches!(entry, common::erofs::Entry::Dir(_)))
        .collect()
}

/// What the file at `path` in `found` holds, as text.
fn file_text(found: &BTreeMap<String, common::erofs::Entry>, path: &str) -> String {
    match &found[path] {
        common::erofs::Entry::File(_, bytes) => String::from_utf8(bytes.clone()).unwrap(),
        entry => panic!("{path} is {entry:?}"),
    }
}

// spec(PLUGIN): `PLUGIN` installs a harness plugin.
// spec(PLUGIN): Without names, `<source>` must be a plugin.
// spec(PLUGIN): `ap` renders a plugin's skills, commands, subagents, hooks, and MCP servers for the harness version in the lockfile, as a plugin in the harness's own format.
// spec(PLUGIN under Claude Code): A plugin rendered for Claude Code gets `.claude-plugin/plugin.json`.
// spec(PLUGIN under Codex): A plugin rendered for Codex gets a root `plugin.json` in the Agent Plugins 1.0 format, unless the plugin has a hook on an event Codex fires.
#[test]
fn a_local_plugin_in_the_harness_s_own_format_is_installed_as_it_is() {
    let scratch = Scratch::new("plugin-own");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nPLUGIN ./tools\n");
    claude_plugin(&dir.join("tools"), Some("tools"));
    let out = scratch.build(&dir, &[]);
    assert!(
        layer_lines(&out).contains(&("built".to_string(), "PLUGIN ./tools".to_string())),
        "{out}"
    );
    let found = plugin_files(
        &scratch,
        "notes",
        "PLUGIN ./tools",
        &format!("{CLAUDE_PLUGINS}/1"),
    );
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            ".claude-plugin/plugin.json",
            ".mcp.json",
            "commands/hello.md",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
    assert_eq!(
        found[".claude-plugin/plugin.json"],
        common::erofs::Entry::File(0o644, b"{\"name\": \"tools\"}\n".to_vec())
    );
    assert_eq!(
        found["server.sh"],
        common::erofs::Entry::File(0o755, b"#!/bin/sh\nexec cat\n".to_vec())
    );
    // Claude Code is pointed at it on its command line, so its
    // configuration names no plugin.
    assert_eq!(configured(&scratch, "notes", CLAUDE_MCP), None);

    let scratch = Scratch::new("plugin-own-codex");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n");
    agent_plugin(&dir.join("tools"), "tools");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let at = format!("{CODEX_PLUGINS}/tools/local");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            "mcp.json",
            "plugin.json",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
    let file = configured(&scratch, "notes", CODEX_MCP).expect("no configuration");
    assert_eq!(file, "[plugins.\"tools@ap\"]\nenabled = true\n");
}

// spec(PLUGIN): Without names, a source with no plugin manifest and no marketplace manifest is read as a Claude Code plugin, from Claude Code's default locations, and is named after its directory.
// spec(PLUGIN under Claude Code): A plugin rendered for Claude Code gets `.claude-plugin/plugin.json`.
#[test]
fn a_claude_code_plugin_without_a_manifest_gets_one_named_after_its_directory() {
    let scratch = Scratch::new("plugin-no-manifest");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nPLUGIN ./tidy\n");
    claude_plugin(&dir.join("tidy"), None);
    scratch.build(&dir, &[]);
    let found = plugin_files(
        &scratch,
        "notes",
        "PLUGIN ./tidy",
        &format!("{CLAUDE_PLUGINS}/1"),
    );
    assert_eq!(
        found[".claude-plugin/plugin.json"],
        common::erofs::Entry::File(0o644, b"{\n  \"name\": \"tidy\"\n}\n".to_vec())
    );
}

/// Writes a marketplace at `dir` in `format`, `claude` or `codex`, that
/// lists `tools` and `tidy`, each a plugin in that harness's own format in
/// `plugins/`, `remote`, from npm, and `both`, whose entry adds commands to
/// a plugin with a manifest, which `strict` doesn't let it.
fn marketplace(dir: &Path, format: &str) {
    let file = match format {
        "claude" => ".claude-plugin/marketplace.json",
        _ => ".agents/plugins/marketplace.json",
    };
    let path = |name: &str| match format {
        "claude" => format!("\"./plugins/{name}\""),
        _ => format!("{{\"source\": \"local\", \"path\": \"./plugins/{name}\"}}"),
    };
    let entries: Vec<String> = ["tools", "tidy"]
        .iter()
        .map(|name| format!("{{\"name\": \"{name}\", \"source\": {}}}", path(name)))
        .chain([
            "{\"name\": \"remote\", \"source\": {\"source\": \"npm\", \"package\": \"remote\"}}"
                .to_string(),
            format!(
                "{{\"name\": \"both\", \"source\": {}, \"strict\": false, \
                 \"commands\": \"./commands\"}}",
                path("tools")
            ),
        ])
        .collect();
    let manifest = format!(
        "{{\"name\": \"mine\", \"owner\": {{\"name\": \"Me\"}}, \"plugins\": [{}]}}\n",
        entries.join(", ")
    );
    fs::create_dir_all(dir.join(file).parent().unwrap()).unwrap();
    fs::write(dir.join(file), manifest).unwrap();
    for name in ["tools", "tidy"] {
        match format {
            "claude" => claude_plugin(&dir.join("plugins").join(name), Some(name)),
            _ => agent_plugin(&dir.join("plugins").join(name), name),
        }
    }
    rename_components(&dir.join("plugins/tidy"));
}

/// Gives the components of the plugin at `dir`, which [`claude_plugin`] or
/// [`agent_plugin`] wrote, names of their own: the skill `sweep`, the
/// command `bye`, if it has one, and the MCP server `brush`.
fn rename_components(dir: &Path) {
    fs::rename(dir.join("skills/lint"), dir.join("skills/sweep")).unwrap();
    fs::write(
        dir.join("skills/sweep/SKILL.md"),
        "---\nname: sweep\ndescription: Sweeps the code.\n---\n",
    )
    .unwrap();
    if dir.join("commands/hello.md").exists() {
        fs::rename(dir.join("commands/hello.md"), dir.join("commands/bye.md")).unwrap();
    }
    for file in [".mcp.json", "mcp.json"] {
        if let Ok(text) = fs::read_to_string(dir.join(file)) {
            fs::write(dir.join(file), text.replace("\"notes\"", "\"brush\"")).unwrap();
        }
    }
}

// spec(PLUGIN): With `<name>` arguments, `<source>` must be a marketplace, and the names select the plugins to install.
#[test]
fn names_select_plugins_from_a_marketplace_in_the_harness_s_own_format() {
    let scratch = Scratch::new("plugin-marketplace");
    let lines = "PLUGIN ./market tidy tools\n";
    let dir = scratch.project("notes", &format!("AGENT claude\nOS minimal\n{lines}"));
    marketplace(&dir.join("market"), "claude");
    scratch.build(&dir, &[]);
    let label = "PLUGIN ./market tidy tools";
    for (index, name) in [(1, "tidy"), (2, "tools")] {
        let found = plugin_files(
            &scratch,
            "notes",
            label,
            &format!("{CLAUDE_PLUGINS}/{index}"),
        );
        let manifest = format!("{{\"name\": \"{name}\"}}\n");
        assert_eq!(
            found[".claude-plugin/plugin.json"],
            common::erofs::Entry::File(0o644, manifest.into_bytes())
        );
    }
    let image = layer_image(&scratch, "notes", label);
    assert!(under(&image, &format!("{CLAUDE_PLUGINS}/3")).is_empty());

    let scratch = Scratch::new("plugin-marketplace-codex");
    let dir = scratch.project(
        "notes",
        &format!("AGENT codex:0.171.0\nOS minimal\n{lines}"),
    );
    marketplace(&dir.join("market"), "codex");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    for name in ["tidy", "tools"] {
        let at = format!("{CODEX_PLUGINS}/{name}/local");
        let found = plugin_files(&scratch, "notes", label, &at);
        assert!(found.contains_key("plugin.json"), "{found:?}");
    }
    let file = configured(&scratch, "notes", CODEX_MCP).expect("no configuration");
    assert_eq!(
        file,
        "[plugins.\"tidy@ap\"]\nenabled = true\n\n[plugins.\"tools@ap\"]\nenabled = true\n"
    );

    // Codex reads its own marketplace's manifest, when there are both.
    let claude = dir.join("market/.claude-plugin/marketplace.json");
    fs::create_dir_all(claude.parent().unwrap()).unwrap();
    fs::write(
        &claude,
        "{\"name\": \"m\", \"plugins\": [{\"name\": \"other\", \"source\": \"./x\"}]}",
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    scratch.write_agentfile(&dir, "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./market\n");
    let message = stderr(&scratch.ap(&dir, &["build"]));
    assert!(
        message.contains("it lists `tools`, `tidy`, `remote`, `both`"),
        "{message}"
    );
}

// spec(PLUGIN): With `<name>` arguments, `<source>` must be a marketplace, and the names select the plugins to install.
// spec(PLUGIN): A source that is only a marketplace is an error that lists its plugins.
// spec(PLUGIN): An entry with any other kind of source, such as an npm package, is an error that names the plugin and the kind.
// spec(PLUGIN): An entry that sets `strict` to false, and any of those first six keys, is an error when its plugin has that manifest.
#[test]
fn a_marketplace_without_names_or_names_without_one_fail() {
    let scratch = Scratch::new("plugin-marketplace-bad");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\n\
         PLUGIN ./market\n\
         PLUGIN ./tools lint\n\
         PLUGIN ./market nope\n\
         PLUGIN ./market remote\n\
         PLUGIN ./market both\n",
    );
    marketplace(&dir.join("market"), "claude");
    claude_plugin(&dir.join("tools"), Some("tools"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 5, "{message}");
    for (line, number) in lines.iter().zip(3..) {
        assert!(
            line.starts_with(&format!("Agentfile:{number}: ")),
            "{message}"
        );
    }
    assert!(lines[0].contains("marketplace"), "{message}");
    assert!(
        lines[0].contains("it lists `tools`, `tidy`, `remote`, `both`"),
        "{message}"
    );
    assert!(lines[1].contains("isn't a marketplace"), "{message}");
    assert!(lines[2].contains("`nope`"), "{message}");
    assert!(
        lines[2].contains("it lists `tools`, `tidy`, `remote`, `both`"),
        "{message}"
    );
    assert!(lines[3].contains("`remote`"), "{message}");
    assert!(lines[3].contains("`npm`"), "{message}");
    // An entry that can't add components fails only when it is picked.
    assert!(
        lines[4].ends_with(
            "plugins/tools/.claude-plugin/plugin.json, with its marketplace entry: both set \
             components of `both`, which the entry's `strict` doesn't allow"
        ),
        "{message}"
    );
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(Build): Layers are independent, so changing one instruction rebuilds only that layer.
#[test]
fn a_plugin_layer_is_a_hit_until_a_file_in_it_changes() {
    let scratch = Scratch::new("plugin-hit");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nPLUGIN ./tools\nPLUGIN ./tidy\n",
    );
    claude_plugin(&dir.join("tools"), Some("tools"));
    claude_plugin(&dir.join("tidy"), Some("tidy"));
    rename_components(&dir.join("tidy"));
    scratch.build(&dir, &[]);
    let before = snapshot(&scratch.store());

    let second = layer_lines(&scratch.build(&dir, &[]));
    assert!(
        second.iter().all(|(status, _)| status == "hit"),
        "{second:?}"
    );
    assert_eq!(snapshot(&scratch.store()), before);

    fs::write(dir.join("tidy/server.sh"), "#!/bin/sh\nexec tee\n").unwrap();
    let third = layer_lines(&scratch.build(&dir, &[]));
    let statuses: Vec<(&str, &str)> = (third.iter())
        .map(|(status, label)| (status.as_str(), label.as_str()))
        .collect();
    assert_eq!(
        statuses[2..],
        [
            ("hit", "PLUGIN ./tools"),
            ("built", "PLUGIN ./tidy"),
            ("hit", "harness configuration")
        ],
        "{third:?}"
    );
}

// spec(PLUGIN): A broken component of a plugin, such as a skill that breaks the Agent Skills specification, a hooks file that isn't one, or an MCP server that breaks its file's format, is an error that names the component's file, and the server if it is one.
#[test]
fn a_plugin_the_reader_rejects_fails_and_names_its_line_and_file() {
    let scratch = Scratch::new("plugin-rejected");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nPLUGIN ./tools\nPLUGIN ./broken\n",
    );
    claude_plugin(&dir.join("tools"), Some("tools"));
    claude_plugin(&dir.join("broken"), Some("broken"));
    let skill = dir.join("broken/skills/lint/SKILL.md");
    fs::write(&skill, "---\nname: Lint\ndescription: x\n---\n").unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:4: "), "{message}");
    assert!(message.contains(&skill.display().to_string()), "{message}");

    let manifest = dir.join("broken/.claude-plugin/plugin.json");
    fs::write(&manifest, "{\"name\": 3}\n").unwrap();
    let output = scratch.ap(&dir, &["build"]);
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:4: "), "{message}");
    assert!(
        message.contains(&manifest.display().to_string()),
        "{message}"
    );
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(PLUGIN): In a plugin in the harness's own format, which `ap` installs as it is, a symlink at or above a file or folder where that format keeps a component by default, such as `hooks -> elsewhere`, or in such a folder, such as `skills/<name> -> elsewhere`, is an error that names it, because `ap` reads no component through a symlink.
// spec(PLUGIN): A symlink inside a skill's folder is a file of the skill, and stays.
#[test]
fn a_symlink_to_a_component_of_a_plugin_in_the_harness_s_own_format_fails() {
    let scratch = Scratch::new("plugin-own-symlink");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nPLUGIN ./tools\n");
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    symlink("../../server.sh", tools.join("skills/lint/run")).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let at = format!("{CLAUDE_PLUGINS}/1");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    assert_eq!(
        found["skills/lint/run"],
        common::erofs::Entry::Symlink(b"../../server.sh".to_vec())
    );

    // Claude Code would read the hooks in `evil/hooks.json` through the
    // symlink, and so would a skill or a command through one in its folder.
    fs::create_dir_all(tools.join("evil")).unwrap();
    fs::write(tools.join("evil/hooks.json"), "{\"hooks\": {}}\n").unwrap();
    let links = [
        ("evil", "hooks"),
        ("../evil", "skills/more"),
        ("../../evil", "commands/sub/more"),
    ];
    for (target, link) in links {
        let link = tools.join(link);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(target, &link).unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1));
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        assert!(message.starts_with("Agentfile:3: "), "{message}");
        let named = format!("{}: ", link.display());
        assert!(message.contains(&named), "{message}");
        fs::remove_file(&link).unwrap();
    }

    let scratch = Scratch::new("plugin-own-symlink-codex");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n");
    let tools = dir.join("tools");
    agent_plugin(&tools, "tools");
    fs::rename(tools.join("skills"), tools.join("evil")).unwrap();
    symlink("evil", tools.join("skills")).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    let named = format!("{}: ", tools.join("skills").display());
    assert!(message.contains(&named), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(PLUGIN): The first manifest in that order, and a `.codex-plugin/plugin.json` beside an Agent Plugins 1.0 `plugin.json` with no `extensions.com.openai` object, which `ap` reads together, is an error that names it when it is a symlink, or is in a folder that is one, such as `.antigravity-plugin -> x`, whether or not the folder has one, because `ap` reads no manifest through a symlink.
// spec(PLUGIN): A root `plugin.json` that is a symlink counts as one with either `$schema`, because `ap` can't see which it has.
#[test]
fn a_plugin_whose_manifest_is_behind_a_symlink_is_not_read_from_another() {
    let scratch = Scratch::new("plugin-linked-manifest");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    let tools = dir.join("tools");
    let build = |agent: &str| {
        let agentfile = format!("AGENT {agent}\nOS minimal\nPLUGIN ./tools\n");
        scratch.write_agentfile(&dir, &agentfile);
        scratch.ap(&dir, &["build"])
    };
    let builds = |agent: &str| {
        let output = build(agent);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    };
    let fails = |agent: &str, manifest: &str, why: &str| {
        let output = build(agent);
        let at = tools.join(manifest);
        let expected = format!("Agentfile:3: couldn't read {}: {why}\n", at.display());
        assert_eq!(stderr(&output), expected, "{agent}");
        assert_eq!(output.status.code(), Some(1));
    };
    let in_link = "it is in a folder that is a symlink";
    // Claude Code 2.1.323 and Antigravity 1.5.30 read each of their own
    // manifests through either symlink. Codex 0.171.0 loads nothing from a
    // plugin with one, even with another manifest after it.
    for (agent, manifest) in [
        ("claude", ".claude-plugin/plugin.json"),
        ("codex:0.171.0", "plugin.json"),
        ("codex:0.171.0", ".codex-plugin/plugin.json"),
        ("antigravity:1.5.30", ".antigravity-plugin/plugin.json"),
        ("antigravity:1.5.30", ".gemini-plugin/plugin.json"),
        ("antigravity:1.5.30", "plugin.json"),
    ] {
        // Without the symlink, `ap` reads a manifest that comes later.
        match agent {
            "claude" => agent_plugin(&tools, "later"),
            _ => claude_plugin(&tools, Some("later")),
        }
        builds(agent);
        fs::create_dir(tools.join("x")).unwrap();
        let target = match manifest.split_once('/') {
            Some((folder, _)) => {
                let folder = tools.join(folder);
                symlink("x", &folder).unwrap();
                fails(agent, manifest, in_link);
                fs::remove_file(&folder).unwrap();
                fs::create_dir(&folder).unwrap();
                "../x/plugin.json"
            }
            None => "x/plugin.json",
        };
        fs::write(tools.join("x/plugin.json"), "{\"name\": \"linked\"}\n").unwrap();
        symlink(target, tools.join(manifest)).unwrap();
        fails(agent, manifest, "it is a symlink");
        fs::remove_dir_all(&tools).unwrap();
    }

    // With a marketplace's manifest too, the source is still a plugin.
    marketplace(&tools, "codex");
    symlink("x", tools.join(".claude-plugin")).unwrap();
    fails("claude", ".claude-plugin/plugin.json", in_link);
    fs::remove_dir_all(&tools).unwrap();

    // `ap` reads `.codex-plugin/plugin.json` with this root `plugin.json`.
    agent_plugin(&tools, "tools");
    symlink("x", tools.join(".codex-plugin")).unwrap();
    fails("claude", ".codex-plugin/plugin.json", in_link);
    fs::remove_dir_all(&tools).unwrap();

    // A symlink to a manifest that `ap` doesn't read changes nothing.
    claude_plugin(&tools, Some("tools"));
    symlink(".claude-plugin", tools.join(".codex-plugin")).unwrap();
    symlink(".claude-plugin/plugin.json", tools.join("plugin.json")).unwrap();
    builds("claude");
}

// spec(PLUGIN): `ap` translates it for the harness set by `AGENT`, whatever format the plugin was written in.
// spec(Build): **Translation.** The harness adapter renders `SYSTEM`, `PLUGIN`, `SKILL`, and `MCP` into the harness's own files.
// spec(Build): Anything it cannot translate is a build warning.
// spec(PLUGIN): A component with no equivalent in that harness, such as a command or a subagent for Codex, or a hook on an event the harness never fires, produces a build warning that names it.
// spec(Build): `ap build --strict` turns warnings into errors.
// spec(PLUGIN): A plugin rendered from another format keeps its other files, so a script that a server or a hook runs is still there.
// spec(PLUGIN): `ap` takes out each file and folder that the harness would read a component from, and puts there the components that it renders.
#[test]
fn a_plugin_written_for_claude_code_is_translated_for_codex() {
    let scratch = Scratch::new("plugin-to-codex");
    let dir = scratch.project(
        "notes",
        "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\nPLUGIN ./market tidy\n",
    );
    claude_plugin(&dir.join("tools"), Some("tools"));
    // Claude Code reads no `mcp.json`, and Codex would.
    let stale = "{\"mcpServers\": {\"stale\": {\"type\": \"stdio\", \"command\": \"x\"}}}\n";
    fs::write(dir.join("tools/mcp.json"), stale).unwrap();
    marketplace(&dir.join("market"), "claude");
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 2, "{message}");
    assert!(lines[0].starts_with("Agentfile:3: "), "{message}");
    assert!(lines[0].contains("command `hello`"), "{message}");
    assert!(lines[1].starts_with("Agentfile:4: "), "{message}");
    assert!(lines[1].contains("command `bye`"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Agentfile:3: warning: Codex has no commands, so `ap` leaves out the plugin `tools`'s \
         command `hello`\n\
         Agentfile:4: warning: Codex has no commands, so `ap` leaves out the plugin `tidy`'s \
         command `bye`\n"
    );
    let at = format!("{CODEX_PLUGINS}/tools/local");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    // The files Codex doesn't read stay, so a script any of them names is
    // there.
    assert_eq!(
        paths,
        [
            ".claude-plugin/plugin.json",
            ".mcp.json",
            "commands/hello.md",
            "mcp.json",
            "plugin.json",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
    assert_eq!(
        file_text(&found, "plugin.json"),
        "{\n  \"$schema\": \"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json\",\n  \
         \"name\": \"tools\"\n}\n"
    );
    assert_eq!(
        file_text(&found, "mcp.json"),
        "{\n  \"$schema\": \"https://agent-plugins.org/schemas/1.0.0/mcp.schema.json\",\n  \
         \"mcpServers\": {\n    \"notes\": {\n      \"type\": \"stdio\",\n      \
         \"command\": \"./server.sh\"\n    }\n  }\n}\n"
    );
    let found = plugin_files(
        &scratch,
        "notes",
        "PLUGIN ./market tidy",
        &format!("{CODEX_PLUGINS}/tidy/local"),
    );
    assert!(found.contains_key("skills/sweep/SKILL.md"), "{found:?}");
    let file = configured(&scratch, "notes", CODEX_MCP).expect("no configuration");
    assert_eq!(
        file,
        "[plugins.\"tools@ap\"]\nenabled = true\n\n[plugins.\"tidy@ap\"]\nenabled = true\n"
    );
}

/// Writes `hooks/hooks.json` in the plugin at `dir`, with a hook that runs
/// `true` on each of `events`.
fn plugin_hooks(dir: &Path, events: &[&str]) {
    let events: Vec<String> = (events.iter())
        .map(|event| {
            format!(
                "\"{event}\": [{{\"hooks\": [{{\"type\": \"command\", \"command\": \"true\"}}]}}]"
            )
        })
        .collect();
    fs::create_dir_all(dir.join("hooks")).unwrap();
    let hooks = format!("{{\"hooks\": {{{}}}}}\n", events.join(", "));
    fs::write(dir.join("hooks/hooks.json"), hooks).unwrap();
}

// spec(PLUGIN under Codex): A plugin with such a hook gets `.codex-plugin/plugin.json` for Codex instead, because Codex loads no hooks from a root `plugin.json`.
// spec(PLUGIN): `ap` takes out each file and folder that the harness would read a component from, and puts there the components that it renders.
// spec(PLUGIN): A component with no equivalent in that harness, such as a command or a subagent for Codex, or a hook on an event the harness never fires, produces a build warning that names it.
#[test]
fn a_plugin_with_a_hook_codex_fires_gets_codex_s_compatibility_manifest() {
    let scratch = Scratch::new("plugin-codex-hook");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n");
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    // `Notification` is Claude Code's, and Codex never fires it.
    plugin_hooks(&tools, &["Stop", "Notification"]);
    // Codex would read each of these in place of what `ap` writes. It reads
    // a root `plugin.json` with any Agent Plugins `$schema`.
    let schema = "{\"$schema\": \"https://agent-plugins.org/schemas/2.0.0/plugin.schema.json\", \
                  \"name\": \"tools\"}\n";
    fs::write(tools.join("plugin.json"), schema).unwrap();
    fs::write(tools.join(".app.json"), "{\"apps\": {}}\n").unwrap();
    skill(&tools.join(".codex-plugin/migrated-command-skills/hello"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Agentfile:3: warning: Codex has no commands, so `ap` leaves out the plugin `tools`'s \
         command `hello`\n\
         Agentfile:3: warning: Codex never fires `Notification`, so `ap` leaves out the plugin \
         `tools`'s hooks on it\n"
    );
    let at = format!("{CODEX_PLUGINS}/tools/local");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            ".claude-plugin/plugin.json",
            ".codex-plugin/plugin.json",
            ".mcp.json",
            "commands/hello.md",
            "hooks/hooks.json",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
    assert_eq!(
        file_text(&found, ".codex-plugin/plugin.json"),
        "{\n  \"name\": \"tools\"\n}\n"
    );
    // Codex's own form, which starts the server where its `cwd` says, from
    // the plugin.
    assert_eq!(
        file_text(&found, ".mcp.json"),
        "{\n  \"mcpServers\": {\n    \"notes\": {\n      \"command\": \"./server.sh\",\n      \
         \"cwd\": \".\"\n    }\n  }\n}\n"
    );
    assert_eq!(
        file_text(&found, "hooks/hooks.json"),
        "{\n  \"hooks\": {\n    \"Stop\": [{\"hooks\": [{\"type\": \"command\", \
         \"command\": \"true\"}]}]\n  }\n}\n"
    );
    let file = configured(&scratch, "notes", CODEX_MCP).expect("no configuration");
    assert_eq!(file, "[plugins.\"tools@ap\"]\nenabled = true\n");
}

// spec(PLUGIN under Codex): A plugin rendered for Codex gets a root `plugin.json` in the Agent Plugins 1.0 format, unless the plugin has a hook on an event Codex fires.
// spec(PLUGIN): A component with no equivalent in that harness, such as a command or a subagent for Codex, or a hook on an event the harness never fires, produces a build warning that names it.
// spec(Build): Anything it cannot translate is a build warning.
#[test]
fn a_plugin_with_only_hooks_codex_never_fires_keeps_a_root_plugin_json() {
    let scratch = Scratch::new("plugin-codex-unfired");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n");
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    fs::remove_dir_all(tools.join("commands")).unwrap();
    plugin_hooks(&tools, &["Notification"]);
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(scratch.agents().list().unwrap().agents.is_empty());
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Agentfile:3: warning: Codex never fires `Notification`, so `ap` leaves out the plugin \
         `tools`'s hooks on it\n"
    );
    let at = format!("{CODEX_PLUGINS}/tools/local");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            ".claude-plugin/plugin.json",
            ".mcp.json",
            "mcp.json",
            "plugin.json",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
}

/// A hook handler of Claude Code's that Codex doesn't have.
const HTTP_HANDLER: &str = "{\"type\": \"http\", \"url\": \"http://localhost:8080/hook\"}";

// spec(PLUGIN under Codex): In a plugin rendered for Codex, a hook handler whose `type` names a type Codex doesn't have, such as Claude Code's `http`, is left out with a build warning that names it, because Codex loads no hooks from a hooks file that has one.
// spec(PLUGIN under Codex): A hook left with no handlers is left out too, and doesn't count as a hook on an event Codex fires.
#[test]
fn a_hook_handler_codex_doesn_t_have_is_left_out_for_codex() {
    let scratch = Scratch::new("plugin-codex-handler");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n");
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    fs::remove_dir_all(tools.join("commands")).unwrap();
    // Each group keeps the handlers of the four types Codex has, and the
    // group with only an `http` handler goes.
    let http = HTTP_HANDLER;
    let hooks = format!(
        "{{\"hooks\": {{\"Stop\": [{{\"matcher\": \"\", \"hooks\": [{http}, {{\"type\": \
         \"command\", \"command\": \"true\"}}, {http}]}}], \"PreToolUse\": [{{\"matcher\": \
         \"Bash\", \"hooks\": [{http}]}}, {{\"hooks\": [{{\"type\": \"mcp_tool\", \"server\": \
         \"notes\", \"tool\": \"note\"}}, {{\"type\": \"prompt\", \"prompt\": \"Check.\"}}, \
         {{\"type\": \"agent\", \"prompt\": \"Check.\"}}]}}]}}}}\n"
    );
    fs::create_dir_all(tools.join("hooks")).unwrap();
    fs::write(tools.join("hooks/hooks.json"), hooks).unwrap();
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.contains("Codex has no `http` hooks"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Agentfile:3: warning: Codex has no `http` hooks, so `ap` leaves out the plugin \
         `tools`'s `http` hooks on `Stop`\n\
         Agentfile:3: warning: Codex has no `http` hooks, so `ap` leaves out the plugin \
         `tools`'s `http` hooks on `PreToolUse`\n"
    );
    let at = format!("{CODEX_PLUGINS}/tools/local");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    assert!(found.contains_key(".codex-plugin/plugin.json"), "{found:?}");
    assert_eq!(
        file_text(&found, "hooks/hooks.json"),
        "{\n  \"hooks\": {\n    \"Stop\": [{\"matcher\": \"\", \"hooks\": [{\"type\": \
         \"command\", \"command\": \"true\"}]}],\n    \"PreToolUse\": [{\"hooks\": [{\"type\": \
         \"mcp_tool\", \"server\": \"notes\", \"tool\": \"note\"}, {\"type\": \"prompt\", \
         \"prompt\": \"Check.\"}, {\"type\": \"agent\", \"prompt\": \"Check.\"}]}]\n  }\n}\n"
    );
}

// spec(PLUGIN under Codex): A hook left with no handlers is left out too, and doesn't count as a hook on an event Codex fires.
#[test]
fn a_plugin_whose_only_handlers_codex_doesn_t_have_gets_a_root_plugin_json() {
    let scratch = Scratch::new("plugin-codex-unread");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n");
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    fs::remove_dir_all(tools.join("commands")).unwrap();
    let hooks = format!("{{\"hooks\": {{\"Stop\": [{{\"hooks\": [{HTTP_HANDLER}]}}]}}}}\n");
    fs::create_dir_all(tools.join("hooks")).unwrap();
    fs::write(tools.join("hooks/hooks.json"), hooks).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Agentfile:3: warning: Codex has no `http` hooks, so `ap` leaves out the plugin \
         `tools`'s `http` hooks on `Stop`\n"
    );
    let at = format!("{CODEX_PLUGINS}/tools/local");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            ".claude-plugin/plugin.json",
            ".mcp.json",
            "mcp.json",
            "plugin.json",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
}

// spec(PLUGIN under Codex): In a plugin rendered with `.codex-plugin/plugin.json`, each `SKILL.md` inside a skill, no more than 6 folders below `skills/` and in no hidden folder, is checked as a skill of its own, because Codex lists it as one: an invalid one fails the build, and its name joins the check for two components with one name.
#[test]
fn a_skill_inside_a_skill_of_a_codex_plugin_is_checked_as_one() {
    let scratch = Scratch::new("plugin-codex-nested");
    let codex = |lines: &str| format!("AGENT codex:0.171.0\nOS minimal\n{lines}");
    let dir = scratch.project("notes", &codex("PLUGIN ./tools\nSKILL ./inner\n"));
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    fs::remove_dir_all(tools.join("commands")).unwrap();
    skill(&tools.join("skills/lint/x/inner"));
    skill(&dir.join("inner"));
    // Without a hook, the plugin has a root `plugin.json`, and Codex reads
    // no skill inside another.
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    // With one, Codex lists it as `tools:inner`, so it may share its name
    // with the `SKILL` line's.
    plugin_hooks(&tools, &["Stop"]);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    // It may not share it with another skill of its plugin.
    skill(&tools.join("skills/inner"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        "Agentfile:3: a skill named `tools:inner` comes from line 3 too\n"
    );
    fs::remove_dir_all(tools.join("skills/inner")).unwrap();

    // An invalid one fails, and the error names its file, down to the sixth
    // folder below `skills/`. Below that, in a hidden folder, or behind a
    // symlink, Codex doesn't look.
    scratch.write_agentfile(&dir, &codex("PLUGIN ./tools\n"));
    let broken = |at: &str| {
        let dir = tools.join(at);
        fs::create_dir_all(&dir).unwrap();
        let text = "---\nname: Broken\ndescription: x\n---\n";
        fs::write(dir.join("SKILL.md"), text).unwrap();
    };
    broken("skills/lint/a/b/c/d/e/f");
    broken("skills/lint/.hidden/broken");
    broken("skills/lint/a/.b/broken");
    fs::create_dir_all(tools.join("skills/lint/linked")).unwrap();
    symlink(
        "../a/b/c/d/e/f/SKILL.md",
        tools.join("skills/lint/linked/SKILL.md"),
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let at = format!("{CODEX_PLUGINS}/tools/local");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    assert!(
        found.contains_key("skills/lint/x/inner/SKILL.md"),
        "{found:?}"
    );

    // A skill inside another where Codex doesn't look is still one of its
    // own.
    skill(&tools.join("extra/a/.private/sub"));
    skill(&tools.join("extra/a"));
    fs::write(
        tools.join(".claude-plugin/plugin.json"),
        "{\"name\": \"tools\", \"skills\": [\"./extra/a/.private/sub\", \"./extra/a\"]}\n",
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    assert!(found.contains_key("skills/a/SKILL.md"), "{found:?}");
    assert!(found.contains_key("skills/sub/SKILL.md"), "{found:?}");
    broken("skills/lint/a/b/c/d/e");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    let file = tools.join("skills/lint/a/b/c/d/e/SKILL.md");
    assert!(message.contains(&file.display().to_string()), "{message}");
    assert!(message.contains("`Broken`"), "{message}");
}

// spec(PLUGIN): `ap` translates it for the harness set by `AGENT`, whatever format the plugin was written in.
// spec(Build): **Translation.** The harness adapter renders `SYSTEM`, `PLUGIN`, `SKILL`, and `MCP` into the harness's own files.
// spec(Build): Anything it cannot translate is a build warning.
// spec(PLUGIN): A component with no equivalent in that harness, such as a command or a subagent for Codex, or a hook on an event the harness never fires, produces a build warning that names it.
// spec(Build): `ap build --strict` turns warnings into errors.
// spec(PLUGIN): A plugin rendered from another format keeps its other files, so a script that a server or a hook runs is still there.
// spec(PLUGIN): `ap` takes out each file and folder that the harness would read a component from, and puts there the components that it renders.
// spec(PLUGIN across harnesses): An Agent Plugins 1.0 stdio server with no `cwd` starts in the plugin on Claude Code too, as it does on Codex.
// spec(PLUGIN across harnesses): A hook's command from a plugin read from `.codex-plugin/plugin.json` runs under Claude Code with `PLUGIN_ROOT` and `PLUGIN_DATA` set too, as Codex runs it.
// spec(PLUGIN across harnesses): `ap` writes only the `export` before it, and no `cd`, because Codex doesn't run a hook in the plugin's folder.
#[test]
fn a_plugin_written_for_codex_is_translated_for_claude_code() {
    let scratch = Scratch::new("plugin-to-claude");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nPLUGIN ./tools\nPLUGIN ./hooked\n",
    );
    agent_plugin(&dir.join("tools"), "tools");
    // A plugin Codex reads from its compatibility manifest, with a hook on
    // an event Claude Code fires, and one on an event it never fires.
    let hooked = dir.join("hooked");
    fs::create_dir_all(hooked.join(".codex-plugin")).unwrap();
    fs::create_dir_all(hooked.join("hooks")).unwrap();
    fs::write(
        hooked.join(".codex-plugin/plugin.json"),
        "{\"name\": \"hooked\"}\n",
    )
    .unwrap();
    fs::write(
        hooked.join("hooks/hooks.json"),
        "{\"hooks\": {\"PreToolUse\": [{\"matcher\": \"Bash\", \"hooks\": [{\"type\": \
         \"command\", \"command\": \"$PLUGIN_ROOT/check.sh\", \"timeout\": 30}]}], \"Interrupt\": \
         [{\"hooks\": [{\"type\": \"command\", \"command\": \"./stop.sh\"}]}]}}\n",
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:4: "), "{message}");
    assert!(message.contains("`Interrupt`"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Agentfile:4: warning: Claude Code never fires `Interrupt`, so `ap` leaves out the \
         plugin `hooked`'s hooks on it\n"
    );
    let found = plugin_files(
        &scratch,
        "notes",
        "PLUGIN ./tools",
        &format!("{CLAUDE_PLUGINS}/1"),
    );
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            ".claude-plugin/plugin.json",
            ".mcp.json",
            "mcp.json",
            "plugin.json",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
    assert_eq!(
        file_text(&found, ".claude-plugin/plugin.json"),
        "{\n  \"name\": \"tools\"\n}\n"
    );
    // Codex starts an Agent Plugins server in the plugin, and Claude Code
    // ignores a `cwd`, so the server starts through a shell that changes to
    // the plugin first.
    assert_eq!(
        file_text(&found, ".mcp.json"),
        "{\n  \"mcpServers\": {\n    \"notes\": {\n      \"type\": \"stdio\",\n      \
         \"command\": \"/bin/sh\",\n      \"args\": [\"-c\", \"cd \\\"$1\\\" && shift && exec \
         \\\"$@\\\"\", \"sh\", \"${CLAUDE_PLUGIN_ROOT}\", \"${CLAUDE_PLUGIN_ROOT}/server.sh\"]\n    \
         }\n  }\n}\n"
    );
    let found = plugin_files(
        &scratch,
        "notes",
        "PLUGIN ./hooked",
        &format!("{CLAUDE_PLUGINS}/2"),
    );
    assert_eq!(
        file_text(&found, "hooks/hooks.json"),
        "{\n  \"hooks\": {\n    \"PreToolUse\": [{\"matcher\": \"Bash\", \"hooks\": \
         [{\"type\": \"command\", \"command\": \"export \
         PLUGIN_ROOT=\\\"$CLAUDE_PLUGIN_ROOT\\\" PLUGIN_DATA=\\\"$CLAUDE_PLUGIN_DATA\\\"; \
         $PLUGIN_ROOT/check.sh\", \"timeout\": 30}]}]\n  }\n}\n"
    );

    // An Agent Plugins plugin's hooks are left out, because Codex loads
    // none, and Claude Code doesn't get them either.
    fs::create_dir_all(dir.join("tools/hooks")).unwrap();
    fs::write(dir.join("tools/hooks/hooks.json"), "{\"hooks\": {}}\n").unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    assert!(
        message.starts_with(
            "Agentfile:3: warning: `ap` leaves out the plugin `tools`'s hooks in \
             `hooks/hooks.json`"
        ),
        "{message}"
    );
    let found = plugin_files(
        &scratch,
        "notes",
        "PLUGIN ./tools",
        &format!("{CLAUDE_PLUGINS}/1"),
    );
    assert!(!found.contains_key("hooks/hooks.json"), "{found:?}");

    // Nor through a symlink, which the reader doesn't follow.
    fs::remove_dir_all(dir.join("tools/hooks")).unwrap();
    fs::create_dir_all(dir.join("tools/evil")).unwrap();
    fs::write(dir.join("tools/evil/hooks.json"), "{\"hooks\": {}}\n").unwrap();
    std::os::unix::fs::symlink("evil", dir.join("tools/hooks")).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    assert!(!message.contains("`tools`"), "{message}");
    let found = plugin_files(
        &scratch,
        "notes",
        "PLUGIN ./tools",
        &format!("{CLAUDE_PLUGINS}/1"),
    );
    assert!(found.contains_key("evil/hooks.json"), "{found:?}");
    assert!(!found.contains_key("hooks"), "{found:?}");
}

// spec(PLUGIN across harnesses): In a plugin's MCP servers, `${CLAUDE_PLUGIN_ROOT}` and `${CLAUDE_PLUGIN_DATA}` become `${PLUGIN_ROOT}` and `${PLUGIN_DATA}` for Codex, and the other way around for Claude Code.
// spec(PLUGIN across harnesses): A stdio server's command that names a file in the plugin starts with `${CLAUDE_PLUGIN_ROOT}/` for Claude Code, and with `./` for Codex.
// spec(PLUGIN under Codex): Codex starts a plugin's stdio server only by a bare command or a path in the plugin.
// spec(PLUGIN under Codex): A server rendered for Codex with another command produces a build warning that names it, and isn't installed.
// spec(PLUGIN under Codex): One with a `${VAR}` that Codex doesn't set, any but `${PLUGIN_ROOT}` and `${PLUGIN_DATA}`, produces a build warning that names it, and gets the text as it is.
#[test]
fn a_plugin_s_servers_get_the_variables_and_commands_of_the_harness() {
    let scratch = Scratch::new("plugin-servers");
    let dir = scratch.project(
        "notes",
        "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\nENV KEY val\n",
    );
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    fs::write(
        tools.join(".mcp.json"),
        r#"{"mcpServers": {
            "notes": {"command": "bin/serve", "args": ["${CLAUDE_PLUGIN_ROOT}/a", "${CLAUDE_PLUGIN_DATA}"], "env": {"KEY": "${KEY}"}},
            "bare": {"command": "node"},
            "fixed": {"command": "/usr/bin/serve"}
        }}"#,
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 3, "{message}");
    assert!(
        lines
            .iter()
            .all(|line| line.starts_with("Agentfile:3: warning: "))
    );
    let warned = |what: &[&str]| {
        lines
            .iter()
            .any(|line| what.iter().all(|w| line.contains(w)))
    };
    assert!(warned(&["command `hello`"]), "{message}");
    assert!(warned(&["server `fixed`", "`/usr/bin/serve`"]), "{message}");
    assert!(warned(&["server `notes`", "`${KEY}`"]), "{message}");
    let found = plugin_files(
        &scratch,
        "notes",
        "PLUGIN ./tools",
        &format!("{CODEX_PLUGINS}/tools/local"),
    );
    let common::erofs::Entry::File(_, mcp) = &found["mcp.json"] else {
        panic!("{found:?}");
    };
    // In the file's order.
    let expected = "{\n  \"$schema\": \"https://agent-plugins.org/schemas/1.0.0/mcp.schema.json\",\n  \
         \"mcpServers\": {\n    \"notes\": {\n      \"type\": \"stdio\",\n      \
         \"command\": \"./bin/serve\",\n      \"args\": [\"${PLUGIN_ROOT}/a\", \
         \"${PLUGIN_DATA}\"],\n      \"env\": {\"KEY\": \"${KEY}\"}\n    },\n    \"bare\": {\n      \
         \"type\": \"stdio\",\n      \"command\": \"node\"\n    }\n  }\n}\n";
    assert_eq!(String::from_utf8_lossy(mcp), expected);

    // And the other way around, for Claude Code.
    scratch.write_agentfile(&dir, "AGENT claude\nOS minimal\nPLUGIN ./other\n");
    let other = dir.join("other");
    agent_plugin(&other, "other");
    fs::write(
        other.join("mcp.json"),
        r#"{"$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json", "mcpServers": {
            "notes": {"type": "stdio", "command": "./bin/serve", "args": ["${PLUGIN_ROOT}/a", "${PLUGIN_DATA}"], "cwd": "./work"}
        }}"#,
    )
    .unwrap();
    fs::create_dir_all(other.join("work")).unwrap();
    fs::write(other.join("work/keep"), "").unwrap();
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let found = plugin_files(
        &scratch,
        "notes",
        "PLUGIN ./other",
        &format!("{CLAUDE_PLUGINS}/1"),
    );
    let common::erofs::Entry::File(_, mcp) = &found[".mcp.json"] else {
        panic!("{found:?}");
    };
    let mcp = String::from_utf8_lossy(mcp);
    assert!(
        mcp.contains(
            "\"sh\", \"${CLAUDE_PLUGIN_ROOT}/work\", \"${CLAUDE_PLUGIN_ROOT}/bin/serve\", \
             \"${CLAUDE_PLUGIN_ROOT}/a\", \"${CLAUDE_PLUGIN_DATA}\"]"
        ),
        "{mcp}"
    );
}

// spec(PLUGIN): A component with no equivalent in that harness, such as a command or a subagent for Codex, or a hook on an event the harness never fires, produces a build warning that names it.
// spec(Build): `ap build --strict` turns warnings into errors.
// spec(PLUGIN): A plugin in the harness's own format gets the same warning for a component that the harness wouldn't load or run as written, and keeps the component, because `ap` installs such a plugin as it is.
// spec(PLUGIN under Codex): One with a `${VAR}` that Codex doesn't set, any but `${PLUGIN_ROOT}` and `${PLUGIN_DATA}`, produces a build warning that names it, and gets the text as it is.
#[test]
fn a_plugin_in_the_harness_s_own_format_gets_the_warnings_of_a_rendered_one() {
    let line = "PLUGIN ./tools";
    let hook = r#"{"type": "command", "command": "./stop.sh"}"#;
    let codex_servers = r#"{"$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json", "mcpServers": {
        "notes": {"type": "stdio", "command": "node", "args": ["${PLUGIN_ROOT}/a"], "env": {"KEY": "${KEY}"}},
        "below": {"type": "stdio", "command": "node", "cwd": "${PLUGIN_ROOT}/${KEY}"},
        "root": {"type": "stdio", "command": "node", "cwd": "${PLUGIN_ROOT}"},
        "events": {"type": "sse", "url": "https://events.example.com/sse"}}}"#;
    let claude_hooks = format!(
        r#"{{"hooks": {{"Stop": [{{"hooks": [{hook}]}}],
            "Interrupt": [{{"hooks": [{hook}]}}, {{"hooks": [{hook}]}}]}}}}"#
    );
    let antigravity_servers = r#"{"mcpServers": {"notes": {"command": "${PLUGIN_ROOT}/serve", "env": {"KEY": "${KEY}"}}}}"#;
    let antigravity_hooks = format!(
        r#"{{"tidy": {{"Notification": [{hook}], "Stop": [{hook}, {{"type": "http", "url": "https://example.com"}}],
            "PreToolUse": [{{"matcher": "run_command", "hooks": [
                {{"command": "./check.sh", "if": "Bash(git push *)"}}]}}]}}}}"#
    );
    let subagent = "---\nname: self\ndescription: Works.\n---\n\nWork.\n";
    type Write = fn(&Path, &str);
    type Files<'a> = &'a [(&'a str, &'a str)];
    // The harness, its own format, where it goes, the files that the harness
    // doesn't take as written, and why.
    let cases: [(&str, Write, String, Files, &[&str]); 3] = [
        (
            "codex:0.171.0",
            agent_plugin,
            format!("{CODEX_PLUGINS}/tools/local"),
            &[("mcp.json", codex_servers)],
            &[
                "Codex expands no `${KEY}` in a plugin's MCP server, so the plugin `tools`'s MCP \
                 server `notes` gets it as it is",
                "Codex expands no `${KEY}` in a plugin's MCP server, so the plugin `tools`'s MCP \
                 server `below` gets it as it is",
                "Codex has no `sse` transport, and `ap` keeps the plugin `tools`'s MCP server \
                 `events` as written",
            ],
        ),
        (
            "claude",
            |dir, name| claude_plugin(dir, Some(name)),
            format!("{CLAUDE_PLUGINS}/1"),
            &[("hooks/hooks.json", &claude_hooks)],
            &[
                "Claude Code never fires `Interrupt`, and `ap` keeps the plugin `tools`'s hooks on \
                 it as written",
            ],
        ),
        (
            "antigravity:1.5.30",
            antigravity_plugin,
            format!("{ANTIGRAVITY_PLUGINS}/tools"),
            &[
                ("mcp_config.json", antigravity_servers),
                ("hooks.json", &antigravity_hooks),
                ("agents/self.md", subagent),
            ],
            &[
                "Antigravity expands no `${PLUGIN_ROOT}` where the plugin `tools`'s MCP server \
                 `notes` has it, so the server gets it as it is",
                "Antigravity loads no subagent with the name of one of its own, and `ap` keeps the \
                 plugin `tools`'s subagent `self` as written",
                "Antigravity never fires `Notification`, and `ap` keeps the plugin `tools`'s hooks \
                 on it as written",
                "Antigravity has no `http` hooks, and `ap` keeps the plugin `tools`'s `http` hooks \
                 on `Stop` as written",
                "Antigravity ignores a hook's `if`, and `ap` keeps the plugin `tools`'s \
                 `PreToolUse` hooks with the `if` `Bash(git push *)` as written",
            ],
        ),
    ];
    for (agent, write, at, files, warnings) in cases {
        let scratch = Scratch::new(&format!("plugin-own-warnings-{}", &agent[..5]));
        let agentfile = format!("AGENT {agent}\nOS minimal\n{line}\nENV KEY val\n");
        let dir = scratch.project("notes", &agentfile);
        let tools = dir.join("tools");
        write(&tools, "tools");
        // With nothing that the harness doesn't take, it has no warning.
        let output = scratch.ap(&dir, &["build", "--strict"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(stderr(&output), "", "{agent}");

        for (file, text) in files {
            fs::create_dir_all(tools.join(file).parent().unwrap()).unwrap();
            fs::write(tools.join(file), text).unwrap();
        }
        let output = scratch.ap(&dir, &["build", "--strict"]);
        assert_eq!(output.status.code(), Some(1), "{agent}");
        let said: String = (warnings.iter())
            .map(|warning| format!("Agentfile:3: {warning}\n"))
            .collect();
        assert_eq!(stderr(&output), said);

        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(
            stderr(&output),
            said.replace("Agentfile:3: ", "Agentfile:3: warning: ")
        );
        // Each file is as its author wrote it.
        let found = plugin_files(&scratch, "notes", line, &at);
        for (file, text) in files {
            assert_eq!(file_text(&found, file), *text, "{agent}: {file}");
        }
    }
}

// spec(PLUGIN under Codex): Codex expands no `${VAR}` in the `.mcp.json` of a plugin with `.codex-plugin/plugin.json`, so there `ap` writes, in a stdio server's `args` and `env`, the plugin's directory in the guest in place of `${PLUGIN_ROOT}`, and in place of `${PLUGIN_DATA}` the data directory that Codex gives the plugin's hooks, `~/.codex/plugins/data/<plugin>-ap`.
#[test]
fn a_codex_plugin_with_a_hook_gets_its_directories_in_its_servers() {
    let scratch = Scratch::new("plugin-codex-variables");
    let dir = scratch.project(
        "notes",
        "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\nENV KEY val\n",
    );
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    fs::remove_dir_all(tools.join("commands")).unwrap();
    plugin_hooks(&tools, &["Stop"]);
    fs::write(
        tools.join(".mcp.json"),
        r#"{"mcpServers": {"notes": {"command": "node",
            "args": ["${CLAUDE_PLUGIN_ROOT}/server.js", "--db=${CLAUDE_PLUGIN_DATA}/db"],
            "env": {"ROOT": "${CLAUDE_PLUGIN_ROOT}", "DATA": "${CLAUDE_PLUGIN_DATA}",
                "KEY": "${KEY}"}}}}"#,
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    // Only the variable that Codex doesn't set is left as it is.
    assert_eq!(
        stderr(&output),
        "Agentfile:3: warning: Codex expands no `${KEY}` in a plugin's MCP server, so the \
         plugin `tools`'s MCP server `notes` gets it as it is\n"
    );
    let at = format!("{CODEX_PLUGINS}/tools/local");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    assert!(found.contains_key(".codex-plugin/plugin.json"), "{found:?}");
    let data = "/home/agent/.codex/plugins/data/tools-ap";
    assert_eq!(
        file_text(&found, ".mcp.json"),
        format!(
            "{{\n  \"mcpServers\": {{\n    \"notes\": {{\n      \"command\": \"node\",\n      \
             \"args\": [\"{at}/server.js\", \"--db={data}/db\"],\n      \"env\": {{\"DATA\": \
             \"{data}\", \"KEY\": \"${{KEY}}\", \"ROOT\": \"{at}\"}},\n      \"cwd\": \".\"\n    \
             }}\n  }}\n}}\n"
        )
    );
}

// spec(PLUGIN under Codex): A plugin rendered for Codex whose name a root `plugin.json` can't have is an error that names it.
#[test]
fn a_plugin_whose_name_codex_can_t_take_fails_for_codex() {
    let scratch = Scratch::new("plugin-codex-name");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n");
    claude_plugin(&dir.join("tools"), Some("My_Tools"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("`My_Tools`"), "{message}");
    assert!(message.contains("root `plugin.json`"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());
    // Claude Code takes the name.
    scratch.write_agentfile(&dir, "AGENT claude\nOS minimal\nPLUGIN ./tools\n");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

// spec(PLUGIN): When the `hooks` key of its `extensions.com.openai` object or, when that object is absent, of `.codex-plugin/plugin.json` names any, a build warning names that key.
// spec(PLUGIN): Otherwise, a `hooks/hooks.json` gets the warning.
// spec(PLUGIN): A `hooks` key that is `null` or empty names none.
#[test]
fn an_agent_plugins_plugin_s_hooks_are_a_warning_for_codex() {
    let scratch = Scratch::new("plugin-codex-hooks");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n");
    let tools = dir.join("tools");
    agent_plugin(&tools, "tools");
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    fs::create_dir_all(tools.join("hooks")).unwrap();
    fs::write(tools.join("hooks/hooks.json"), "{\"hooks\": {}}\n").unwrap();
    let warned = |manifest: &str| {
        fs::write(tools.join("plugin.json"), manifest).unwrap();
        let output = scratch.ap(&dir, &["build", "--strict"]);
        assert_eq!(output.status.code(), Some(1));
        stderr(&output)
    };
    let schema = "\"$schema\": \"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json\"";
    let message = warned(&format!("{{{schema}, \"name\": \"tools\"}}"));
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("`hooks/hooks.json`"), "{message}");
    let message = warned(&format!(
        "{{{schema}, \"name\": \"tools\", \"extensions\": {{\"com.openai\": {{\"hooks\": \
         \"./hooks/hooks.json\"}}}}}}"
    ));
    assert!(
        message.contains("`extensions.com.openai.hooks` in `plugin.json`"),
        "{message}"
    );
    // A key that names none leaves `hooks/hooks.json` to the warning.
    let message = warned(&format!(
        "{{{schema}, \"name\": \"tools\", \"extensions\": {{\"com.openai\": {{\"hooks\": \
         []}}}}}}"
    ));
    assert!(message.contains("`hooks/hooks.json`"), "{message}");
}

const ANTIGRAVITY_PLUGINS: &str = "/home/agent/.gemini/config/plugins";

/// Writes an Antigravity plugin named `name` at `dir`: its manifest, the
/// skill `lint`, the subagent `reviewer`, and the MCP server `notes` in
/// `mcp_config.json`, whose command is the script beside it.
fn antigravity_plugin(dir: &Path, name: &str) {
    fs::create_dir_all(dir.join(".antigravity-plugin")).unwrap();
    fs::create_dir_all(dir.join("skills/lint")).unwrap();
    fs::create_dir_all(dir.join("agents")).unwrap();
    fs::write(
        dir.join(".antigravity-plugin/plugin.json"),
        format!("{{\"name\": \"{name}\", \"version\": \"1.0.0\"}}\n"),
    )
    .unwrap();
    fs::write(
        dir.join("skills/lint/SKILL.md"),
        "---\nname: lint\ndescription: Lints the code.\n---\n\nRun the linter.\n",
    )
    .unwrap();
    fs::write(
        dir.join("agents/review.md"),
        "---\nname: reviewer\ndescription: Reviews the code.\n---\n\nReview.\n",
    )
    .unwrap();
    fs::write(
        dir.join("mcp_config.json"),
        "{\"mcpServers\": {\"notes\": {\"command\": \"/bin/sh\", \"args\": \
         [\"${PLUGIN_ROOT}/server.sh\"]}}}\n",
    )
    .unwrap();
    plugin_script(dir);
}

/// Writes an Antigravity plugin named `name` at `dir`, as
/// [`antigravity_plugin`] does, with its manifest in `.gemini-plugin/`.
fn gemini_plugin(dir: &Path, name: &str) {
    antigravity_plugin(dir, name);
    fs::rename(dir.join(".antigravity-plugin"), dir.join(".gemini-plugin")).unwrap();
}

// spec(PLUGIN across harnesses): A hook's command from an Antigravity plugin runs in the plugin's folder under Claude Code and Codex too, with `PLUGIN_ROOT` and `PLUGIN_DATA` set, as Antigravity runs it.
// spec(PLUGIN across harnesses): So `ap` writes a `cd` to that folder before the command, and for Claude Code, which sets neither variable, an `export` of both.
// spec(PLUGIN across harnesses): A hook handler from an Antigravity plugin with no `type` gets the type `command`, which is Antigravity's default, because Claude Code and Codex load no handler without one.
#[test]
fn an_antigravity_plugin_s_hook_runs_in_its_folder_under_claude_code_and_codex() {
    for (agent, at, before) in hook_folders() {
        let scratch = Scratch::new(&format!("plugin-antigravity-hook-{}", &agent[..5]));
        let line = "PLUGIN ./tools";
        let dir = scratch.project("notes", &format!("AGENT {agent}\nOS minimal\n{line}\n"));
        let tools = dir.join("tools");
        antigravity_plugin(&tools, "tools");
        // Codex takes neither of these.
        fs::remove_dir_all(tools.join("agents")).unwrap();
        fs::remove_file(tools.join("mcp_config.json")).unwrap();
        fs::write(
            tools.join("hooks.json"),
            r#"{"lint": {
                "Stop": [{"command": "./scripts/lint.sh \"$PLUGIN_DATA\" || true", "timeout": 10}],
                "PreToolUse": [{"matcher": "", "hooks": [
                    {"type": "command", "command": "\"$PLUGIN_ROOT\"/check.sh"}]}]}}"#,
        )
        .unwrap();
        let output = scratch.ap(&dir, &["build", "--strict"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let found = plugin_files(&scratch, "notes", line, &at);
        let hooks = extensions::json::parse(&file_text(&found, "hooks/hooks.json")).unwrap();
        let before = before.replace('"', "\\\"");
        let expected = extensions::json::parse(&format!(
            r#"{{"hooks": {{
                "Stop": [{{"hooks": [{{"type": "command", "command":
                    "{before}./scripts/lint.sh \"$PLUGIN_DATA\" || true", "timeout": 10}}]}}],
                "PreToolUse": [{{"matcher": "", "hooks": [{{"type": "command", "command":
                    "{before}\"$PLUGIN_ROOT\"/check.sh", "timeout": 30}}]}}]}}}}"#
        ))
        .unwrap();
        assert_eq!(hooks, expected, "{agent}");
    }
}

// spec(PLUGIN across harnesses): A hook handler from an Antigravity plugin whose `timeout` is missing or isn't a number above 0 gets 30 seconds, which is what Antigravity gives one without, and not the 600 of Claude Code and Codex.
// spec(PLUGIN across harnesses): A fraction of a second is rounded up, and a `timeout` above 2147483647 becomes that, as in a plugin rendered for Antigravity.
// spec(PLUGIN across harnesses): The matcher of a `PreToolUse` or `PostToolUse` hook from an Antigravity plugin gets the harness's names for the tools that it matches in Antigravity, where it is a regular expression for a whole name.
// spec(PLUGIN across harnesses): For Claude Code, they are `Bash` for `run_command`, `Read` for `view_file` and `read_file`, `Write` for `write_to_file` and `write_file`, `Edit` for `replace_file_content`, `multi_replace_file_content`, and `edit_file`, `Glob` for `find_by_name`, `Grep` for `grep_search`, `NotebookEdit` for `notebook_edit`, `WebFetch` for `read_url_content`, `WebSearch` for `search_web`, `Agent` for `invoke_subagent`, and `mcp__.*` for `call_mcp_tool`.
// spec(PLUGIN across harnesses): For Codex, they are `Bash` for `run_command`, `apply_patch` for each tool that is `Write` or `Edit` in Claude Code, `spawn_agent|collaborationspawn_agent` for `invoke_subagent`, whose name in Codex depends on the model, `webrun` for `search_web` and `read_url_content`, and `mcp__.*` for `call_mcp_tool`.
// spec(PLUGIN across harnesses): A matcher with `mcp__.*` is written to match whole names, such as `^(Bash|mcp__.*)$`.
// spec(PLUGIN across harnesses): A matcher that is empty, `*`, or `.*` stays as written, and one with a part that is nothing but `.*`, such as `run_command|.*`, becomes `*`.
// spec(PLUGIN across harnesses): `ap` splits such a matcher into parts as it does a regular expression for Antigravity (see [PLUGIN under Antigravity](#plugin-under-antigravity)), but each part has to match a whole name.
// spec(PLUGIN across harnesses): Each tool that a part matches and `ap` knows no name for in the harness is left out with a build warning that names it, such as `list_dir`, because Claude Code and Codex list folders with commands, or `view_file` for Codex, which reads files with commands too.
// spec(PLUGIN across harnesses): Such a hook on `Glob` or `Grep`, which Claude Code has only in an agent or subagent without `Bash`, or on `webrun`, which Codex has only with some models, runs only there, and gets a build warning that says so.
// spec(PLUGIN across harnesses): A part that matches no tool that `ap` knows in Antigravity, such as `Bash`, is left out with a build warning that names it too, and so is a group whose matcher has nothing else.
#[test]
fn an_antigravity_plugin_s_tool_hooks_name_claude_code_s_and_codex_s_tools() {
    // Each matcher, and for Claude Code and for Codex, the one it becomes, and
    // the tools that get a warning, after the harness that has none, or has
    // one only at times.
    type Case<'a> = (&'a str, [(Option<&'a str>, &'a [(&'a str, &'a str)]); 2]);
    const OWN: &str = "Antigravity";
    let cases: [Case; 36] = [
        ("run_command", [(Some("Bash"), &[]), (Some("Bash"), &[])]),
        (
            "view_file",
            [(Some("Read"), &[]), (None, &[("Codex", "view_file")])],
        ),
        (
            "read_file",
            [(Some("Read"), &[]), (None, &[("Codex", "read_file")])],
        ),
        (
            "write_to_file",
            [(Some("Write"), &[]), (Some("apply_patch"), &[])],
        ),
        (
            "write_file",
            [(Some("Write"), &[]), (Some("apply_patch"), &[])],
        ),
        (
            "replace_file_content",
            [(Some("Edit"), &[]), (Some("apply_patch"), &[])],
        ),
        (
            "multi_replace_file_content",
            [(Some("Edit"), &[]), (Some("apply_patch"), &[])],
        ),
        (
            "edit_file",
            [(Some("Edit"), &[]), (Some("apply_patch"), &[])],
        ),
        (
            "notebook_edit",
            [
                (Some("NotebookEdit"), &[]),
                (None, &[("Codex", "notebook_edit")]),
            ],
        ),
        (
            "read_url_content",
            [
                (Some("WebFetch"), &[]),
                (Some("webrun"), &[("Codex", "webrun")]),
            ],
        ),
        (
            "search_web",
            [
                (Some("WebSearch"), &[]),
                (Some("webrun"), &[("Codex", "webrun")]),
            ],
        ),
        (
            "invoke_subagent",
            [
                (Some("Agent"), &[]),
                (Some("spawn_agent|collaborationspawn_agent"), &[]),
            ],
        ),
        (
            "call_mcp_tool",
            [(Some("^(mcp__.*)$"), &[]), (Some("^(mcp__.*)$"), &[])],
        ),
        (
            "find_by_name",
            [
                (Some("Glob"), &[("Claude Code", "Glob")]),
                (None, &[("Codex", "find_by_name")]),
            ],
        ),
        (
            "grep_search",
            [
                (Some("Grep"), &[("Claude Code", "Grep")]),
                (None, &[("Codex", "grep_search")]),
            ],
        ),
        (
            "list_dir",
            [
                (None, &[("Claude Code", "list_dir")]),
                (None, &[("Codex", "list_dir")]),
            ],
        ),
        ("", [(Some(""), &[]), (Some(""), &[])]),
        ("*", [(Some("*"), &[]), (Some("*"), &[])]),
        (".*", [(Some(".*"), &[]), (Some(".*"), &[])]),
        // Each alternative, and each tool once.
        (
            "run_command|grep_search",
            [
                (Some("Bash|Grep"), &[("Claude Code", "Grep")]),
                (Some("Bash"), &[("Codex", "grep_search")]),
            ],
        ),
        (
            "write_to_file|edit_file|write_file",
            [(Some("Write|Edit"), &[]), (Some("apply_patch"), &[])],
        ),
        (
            "run_command|call_mcp_tool",
            [
                (Some("^(Bash|mcp__.*)$"), &[]),
                (Some("^(Bash|mcp__.*)$"), &[]),
            ],
        ),
        (
            "grep_search|search_web|call_mcp_tool",
            [
                (
                    Some("^(Grep|WebSearch|mcp__.*)$"),
                    &[("Claude Code", "Grep")],
                ),
                (
                    Some("^(webrun|mcp__.*)$"),
                    &[("Codex", "grep_search"), ("Codex", "webrun")],
                ),
            ],
        ),
        ("run_command|", [(Some("Bash"), &[]), (Some("Bash"), &[])]),
        ("run_command|.*", [(Some("*"), &[]), (Some("*"), &[])]),
        // Always the whole name.
        ("^run_command$", [(Some("Bash"), &[]), (Some("Bash"), &[])]),
        (
            "^(run_command|edit_file)$",
            [(Some("Bash|Edit"), &[]), (Some("Bash|apply_patch"), &[])],
        ),
        ("command", [(None, &[(OWN, "command")]); 2]),
        // Each tool that a part matches.
        (
            "run_.*",
            [
                (Some("Bash"), &[("Claude Code", "run_workflow")]),
                (Some("Bash"), &[("Codex", "run_workflow")]),
            ],
        ),
        (
            ".*_file",
            [
                (Some("Edit|Read|Write"), &[]),
                (
                    Some("apply_patch"),
                    &[("Codex", "read_file"), ("Codex", "view_file")],
                ),
            ],
        ),
        (
            "browser_.*",
            [
                (None, &[("Claude Code", "browser_subagent")]),
                (None, &[("Codex", "browser_subagent")]),
            ],
        ),
        // Parts that Antigravity has no tool for, or that `ap` can't read.
        ("Bash", [(None, &[(OWN, "Bash")]); 2]),
        (
            "run_command, view_file",
            [(None, &[(OWN, "run_command, view_file")]); 2],
        ),
        (
            "run_command|mcp__github__.*",
            [(Some("Bash"), &[(OWN, "mcp__github__.*")]); 2],
        ),
        (
            "run_(command|tests)",
            [(None, &[(OWN, "run_(command|tests)")]); 2],
        ),
        ("^$", [(None, &[(OWN, "^$")]); 2]),
    ];
    // Each timeout, and the one it becomes.
    let timeouts = [
        ("", "30"),
        (", \"timeout\": null", "30"),
        (", \"timeout\": 0", "30"),
        (", \"timeout\": -1", "30"),
        (", \"timeout\": \"5\"", "30"),
        (", \"timeout\": 5", "5"),
        (", \"timeout\": 600", "600"),
        (", \"timeout\": 1.5", "2"),
        (", \"timeout\": 1e99", "2147483647"),
    ];
    let group = |at: usize, matcher: &str, before: &str| {
        format!(
            "{{\"matcher\": \"{matcher}\", \"hooks\": [{{\"type\": \"command\", \"command\": \
             \"{before}echo {at}\", \"timeout\": 9}}]}}"
        )
    };
    let groups: Vec<String> = (cases.iter().enumerate())
        .map(|(at, (matcher, _))| group(at, matcher, ""))
        .collect();
    let handlers: Vec<String> = (timeouts.iter())
        .map(|(written, _)| format!("{{\"command\": \"true\"{written}}}"))
        .collect();
    let handlers = handlers.join(", ");
    let written = format!(
        "{{\"guard\": {{\"PreToolUse\": [{}], \"PostToolUse\": [{{\"hooks\": [{handlers}]}}], \
         \"Stop\": [{handlers}]}}}}",
        groups.join(", ")
    );
    for (index, (agent, at, before)) in hook_folders().into_iter().enumerate() {
        let scratch = Scratch::new(&format!("plugin-antigravity-tools-{index}"));
        let line = "PLUGIN ./tools";
        let dir = scratch.project("notes", &format!("AGENT {agent}\nOS minimal\n{line}\n"));
        let manifest = dir.join("tools/.antigravity-plugin");
        fs::create_dir_all(&manifest).unwrap();
        fs::write(manifest.join("plugin.json"), "{\"name\": \"tools\"}\n").unwrap();
        fs::write(dir.join("tools/hooks.json"), &written).unwrap();

        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        // One warning for each tool, though two matchers have it.
        let mut unknown = Vec::new();
        for tool in cases.iter().flat_map(|(_, to)| to[index].1) {
            if !unknown.contains(&tool) {
                unknown.push(tool);
            }
        }
        let expected: String = (unknown.iter())
            .map(|(harness, tool)| {
                let when = match *tool {
                    "Glob" | "Grep" => "in an agent or subagent without `Bash`",
                    "webrun" => "with some models",
                    _ => {
                        return format!(
                            "Agentfile:3: warning: `ap` knows no {harness} tool for `{tool}`, so \
                             it leaves out the plugin `tools`'s `PreToolUse` hooks for it\n"
                        );
                    }
                };
                format!(
                    "Agentfile:3: warning: {harness} has the tool `{tool}` only {when}, so the \
                     plugin `tools`'s `PreToolUse` hooks for it run only there\n"
                )
            })
            .collect();
        assert_eq!(stderr(&output), expected, "{agent}");
        let found = plugin_files(&scratch, "notes", line, &at);
        let hooks = extensions::json::parse(&file_text(&found, "hooks/hooks.json")).unwrap();
        let before = before.replace('"', "\\\"");
        let groups: Vec<String> = (cases.iter().enumerate())
            .filter_map(|(at, (_, to))| Some(group(at, to[index].0?, &before)))
            .collect();
        let handlers: Vec<String> = (timeouts.iter())
            .map(|(_, timeout)| {
                format!(
                    "{{\"type\": \"command\", \"command\": \"{before}true\", \
                     \"timeout\": {timeout}}}"
                )
            })
            .collect();
        let handlers = handlers.join(", ");
        let expected = extensions::json::parse(&format!(
            "{{\"hooks\": {{\"PreToolUse\": [{}], \"PostToolUse\": [{{\"hooks\": \
             [{handlers}]}}], \"Stop\": [{{\"hooks\": [{handlers}]}}]}}}}",
            groups.join(", ")
        ))
        .unwrap();
        assert_eq!(hooks, expected, "{agent}");
    }
}

/// Claude Code and Codex, each with the folder of the plugin `tools` from an
/// Agentfile's first `PLUGIN`, and what `ap` writes before the command of a
/// hook from an Antigravity plugin.
fn hook_folders() -> [(&'static str, String, &'static str); 2] {
    [
        (
            "claude",
            format!("{CLAUDE_PLUGINS}/1"),
            "cd \"$CLAUDE_PLUGIN_ROOT\" || exit 1; export PLUGIN_ROOT=\"$CLAUDE_PLUGIN_ROOT\" \
             PLUGIN_DATA=\"$CLAUDE_PLUGIN_DATA\"; ",
        ),
        (
            "codex:0.171.0",
            format!("{CODEX_PLUGINS}/tools/local"),
            "cd \"$PLUGIN_ROOT\" || exit 1; ",
        ),
    ]
}

// spec(PLUGIN under Antigravity): A plugin rendered for Antigravity gets `.antigravity-plugin/plugin.json`, which Antigravity reads before a root `plugin.json` that the plugin keeps among its other files.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, `.antigravity-plugin/plugin.json` gets the `version` that the plugin's manifest sets, when it is text.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, each subagent's file goes directly in `agents/`, because Antigravity reads no folder below it.
// spec(PLUGIN under Antigravity): Of two subagents whose files have one name, the second is left out with a build warning that names it.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, the hooks go under one hook named after the plugin, in `hooks.json`.
// spec(PLUGIN under Antigravity): A hook on an event that takes no matcher, such as `SessionStart` or `Stop`, gets the handlers of each group it keeps.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, a hook handler whose `type` isn't `command` is left out with a build warning that names it, because Antigravity runs only `command` handlers.
// spec(PLUGIN under Antigravity): A hook left with no handlers is left out too.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, `${CLAUDE_PLUGIN_ROOT}` and `${CLAUDE_PLUGIN_DATA}` become `${PLUGIN_ROOT}` and `${PLUGIN_DATA}` in its MCP servers.
// spec(PLUGIN under Antigravity): In a hook's command, which Antigravity runs in the plugin's folder, `${CLAUDE_PLUGIN_ROOT}` and `$CLAUDE_PLUGIN_ROOT` become `.`, as Antigravity's own import of a Claude Code plugin writes them, and `${CLAUDE_PLUGIN_DATA}` and `$CLAUDE_PLUGIN_DATA` become `${PLUGIN_DATA}`.
// spec(PLUGIN under Antigravity): A stdio server's command that names a file in the plugin becomes the file's path in the guest, below `~/.gemini/config/plugins/<plugin>/`, because Antigravity expands no variable in a command.
// spec(PLUGIN under Antigravity): An Agent Plugins 1.0 stdio server with no `cwd` starts in the plugin on Antigravity too, and the `cwd` of an Agent Plugins 1.0 or Codex stdio server that starts with `./` becomes a path below `${PLUGIN_ROOT}`.
// spec(PLUGIN under Antigravity): A plugin's MCP server rendered for Antigravity with `${PLUGIN_ROOT}` or `${PLUGIN_DATA}` in its `command`, `url`, or `headers`, where Antigravity expands neither, or with any other `${` that isn't `${VAR}` or `${VAR:-default}`, such as `${user_config.key}`, produces a build warning that names it, and gets the text as it is.
// spec(PLUGIN): A component with no equivalent in that harness, such as a command or a subagent for Codex, or a hook on an event the harness never fires, produces a build warning that names it.
// spec(Build): `ap build --strict` turns warnings into errors.
#[test]
fn a_plugin_written_for_another_harness_is_translated_for_antigravity() {
    let scratch = Scratch::new("plugin-to-antigravity");
    let dir = scratch.project(
        "notes",
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./tools\nPLUGIN ./portable\nPLUGIN ./codex\nNETWORK +\nENV KEY val\n",
    );
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    fs::write(
        tools.join(".claude-plugin/plugin.json"),
        "{\"name\": \"tools\", \"version\": \"2.0.0\"}\n",
    )
    .unwrap();
    fs::create_dir_all(tools.join("agents/review")).unwrap();
    let agent = |name: &str| format!("---\nname: {name}\ndescription: Does {name}.\n---\n\nGo.\n");
    fs::write(tools.join("agents/helper.md"), agent("helper")).unwrap();
    fs::write(tools.join("agents/review/helper.md"), agent("audit")).unwrap();
    fs::create_dir_all(tools.join("hooks")).unwrap();
    fs::write(
        tools.join("hooks/hooks.json"),
        r#"{"hooks": {
            "SessionStart": [
                {"matcher": "startup", "hooks": [
                    {"type": "command", "command": "${CLAUDE_PLUGIN_ROOT}/start.sh"}]},
                {"matcher": "resume", "hooks": [
                    {"type": "command", "command": "echo ${CLAUDE_PLUGIN_DATA}"}]},
                {"matcher": "clear|startup", "hooks": [{"type": "command",
                    "command": "echo $CLAUDE_PLUGIN_DATA \"$CLAUDE_PLUGIN_ROOT\"/x $CLAUDE_PLUGIN_ROOTS"}]},
                {"matcher": "*", "hooks": [{"type": "command", "command": "echo all"}]},
                {"hooks": [{"type": "command", "command": "echo any"}]}],
            "PreToolUse": [
                {"matcher": "run_command", "hooks": [
                    {"type": "http", "url": "https://example.com/hook"},
                    {"type": "command", "command": "./check.sh"}]},
                {"matcher": "view_file", "hooks": [{"type": "prompt", "prompt": "Check."}]}],
            "Notification": [{"hooks": [{"type": "command", "command": "true"}]}]}}"#,
    )
    .unwrap();
    fs::write(
        tools.join(".mcp.json"),
        r#"{"mcpServers": {
            "notes": {"command": "${CLAUDE_PLUGIN_ROOT}/server.sh",
                "args": ["--db=${CLAUDE_PLUGIN_DATA}/db"], "env": {"KEY": "${KEY}"}},
            "docs": {"type": "http", "url": "https://example.com/mcp",
                "headers": {"X-Key": "${KEY}", "X-Data": "${CLAUDE_PLUGIN_DATA}"}},
            "wiki": {"type": "http", "url": "https://example.com/${KEY:-wiki}",
                "headers": {"Authorization": "Bearer ${user_config.token}"}},
            "events": {"type": "sse", "url": "https://example.com/sse"}}}"#,
    )
    .unwrap();
    let portable = dir.join("portable");
    agent_plugin(&portable, "portable");
    fs::rename(portable.join("skills/lint"), portable.join("skills/fmt")).unwrap();
    let skill = "---\nname: fmt\ndescription: Formats the code.\n---\n\nFormat.\n";
    fs::write(portable.join("skills/fmt/SKILL.md"), skill).unwrap();
    fs::write(
        portable.join("mcp.json"),
        "{\"$schema\": \"https://agent-plugins.org/schemas/1.0.0/mcp.schema.json\", \
         \"mcpServers\": {\"notes\": {\"type\": \"stdio\", \"command\": \"./server.sh\"}, \
         \"cache\": {\"type\": \"stdio\", \"command\": \"cache\", \"cwd\": \"./work/\"}}}\n",
    )
    .unwrap();
    // A Codex plugin's relative `cwd` is from the plugin too.
    let codex = dir.join("codex");
    fs::create_dir_all(codex.join(".codex-plugin")).unwrap();
    fs::write(
        codex.join(".codex-plugin/plugin.json"),
        "{\"name\": \"codex\"}\n",
    )
    .unwrap();
    fs::write(
        codex.join(".mcp.json"),
        "{\"mcpServers\": {\"cache\": {\"command\": \"cache\", \"cwd\": \"work\"}}}\n",
    )
    .unwrap();

    let warnings = [
        "Antigravity expands no `${PLUGIN_DATA}` where the plugin `tools`'s MCP server `docs` has it, \
         so the server gets it as it is",
        "Antigravity expands no `${user_config.token}` where the plugin `tools`'s MCP server `wiki` has it, \
         so the server gets it as it is",
        "Antigravity has no `sse` transport, so `ap` leaves out the plugin `tools`'s MCP server \
         `events`",
        "Antigravity has no commands, so `ap` leaves out the plugin `tools`'s command `hello`",
        "Antigravity reads subagents only from the files directly in `agents/`, and the plugin \
         `tools` has two named `helper.md`, so `ap` leaves out its subagent `review:audit`",
        "Antigravity runs `SessionStart` hooks only when a conversation starts, so `ap` leaves \
         out the plugin `tools`'s `SessionStart` hooks for `resume`",
        "Antigravity has no `http` hooks, so `ap` leaves out the plugin `tools`'s `http` hooks \
         on `PreToolUse`",
        "Antigravity has no `prompt` hooks, so `ap` leaves out the plugin `tools`'s `prompt` \
         hooks on `PreToolUse`",
        "Antigravity never fires `Notification`, so `ap` leaves out the plugin `tools`'s hooks \
         on it",
        &tool_hook_warning("PreToolUse"),
    ];
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), warnings.len(), "{message}");
    for (line, warning) in lines.iter().zip(warnings) {
        assert_eq!(*line, format!("Agentfile:3: {warning}"), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let expected: String = (warnings.iter())
        .map(|warning| format!("Agentfile:3: warning: {warning}\n"))
        .collect();
    assert_eq!(stderr(&output), expected);
    let at = format!("{ANTIGRAVITY_PLUGINS}/tools");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    // The files Antigravity doesn't read stay, so a script any of them
    // names is there.
    assert_eq!(
        paths,
        [
            ".antigravity-plugin/plugin.json",
            ".claude-plugin/plugin.json",
            ".mcp.json",
            "agents/helper.md",
            "commands/hello.md",
            "hooks.json",
            "hooks/hooks.json",
            "mcp_config.json",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
    assert_eq!(
        file_text(&found, "agents/helper.md"),
        "---\nname: \"helper\"\ndescription: \"Does helper.\"\ntools: [read_file, edit_file, \
         write_file, run_command, manage_task, search_web]\n---\n\nGo.\n"
    );
    assert_eq!(
        file_text(&found, ".antigravity-plugin/plugin.json"),
        "{\n  \"name\": \"tools\",\n  \"version\": \"2.0.0\"\n}\n"
    );
    assert_eq!(
        file_text(&found, "hooks.json"),
        "{\n  \"tools\": {\n    \"SessionStart\": [{\"type\": \"command\", \"command\": \
         \"./start.sh\", \"timeout\": 60}, {\"type\": \"command\", \"command\": \
         \"echo ${PLUGIN_DATA} \\\".\\\"/x $CLAUDE_PLUGIN_ROOTS\", \"timeout\": 60}, \
         {\"type\": \"command\", \"command\": \"echo all\", \"timeout\": 60}, \
         {\"type\": \"command\", \"command\": \"echo any\", \"timeout\": 60}],\n    \
         \"PreToolUse\": [{\"matcher\": \"run_command\", \"hooks\": [{\"type\": \"command\", \
         \"command\": \"./check.sh\", \"timeout\": 60}]}]\n  }\n}\n"
    );
    let mcp = file_text(&found, "mcp_config.json");
    let server = extensions::json::parse(&mcp).unwrap();
    let server = server.get("mcpServers").unwrap();
    assert!(server.get("events").is_none(), "{mcp}");
    let notes = server.get("notes").unwrap();
    assert_eq!(
        extensions::json::text(notes, extensions::json::Layout::Compact),
        "{\"command\":\"/home/agent/.gemini/config/plugins/tools/server.sh\",\
         \"args\":[\"--db=${PLUGIN_DATA}/db\"],\"env\":{\"KEY\":\"${KEY}\"}}"
    );
    let docs = server.get("docs").unwrap();
    assert_eq!(
        extensions::json::text(docs, extensions::json::Layout::Compact),
        "{\"serverUrl\":\"https://example.com/mcp\",\
         \"headers\":{\"X-Data\":\"${PLUGIN_DATA}\",\"X-Key\":\"${KEY}\"}}"
    );

    // An Agent Plugins plugin keeps its root `plugin.json`, and its server
    // starts in the plugin.
    let at = format!("{ANTIGRAVITY_PLUGINS}/portable");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./portable", &at);
    assert!(found.contains_key("plugin.json"), "{found:?}");
    assert_eq!(
        file_text(&found, ".antigravity-plugin/plugin.json"),
        "{\n  \"name\": \"portable\"\n}\n"
    );
    let mcp = file_text(&found, "mcp_config.json");
    let servers = extensions::json::parse(&mcp).unwrap();
    let servers = servers.get("mcpServers").unwrap();
    let server = |name| {
        let server = servers.get(name).unwrap();
        extensions::json::text(server, extensions::json::Layout::Compact)
    };
    assert_eq!(
        server("notes"),
        "{\"command\":\"/home/agent/.gemini/config/plugins/portable/server.sh\",\
         \"cwd\":\"${PLUGIN_ROOT}\"}"
    );
    assert_eq!(
        server("cache"),
        "{\"command\":\"cache\",\"cwd\":\"${PLUGIN_ROOT}/work\"}"
    );
    let at = format!("{ANTIGRAVITY_PLUGINS}/codex");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./codex", &at);
    assert_eq!(
        file_text(&found, "mcp_config.json"),
        "{\n  \"mcpServers\": {\n    \"cache\": {\n      \"command\": \"cache\",\n      \
         \"cwd\": \"${PLUGIN_ROOT}/work\"\n    }\n  }\n}\n"
    );
}

// spec(PLUGIN under Antigravity): A hook on `PreToolUse` or `PostToolUse` gets Antigravity's names for the tools that its matcher names in Claude Code: `run_command` for `Bash`, `view_file|read_file` for `Read`, `write_to_file|write_file` for `Write`, `replace_file_content|edit_file` for `Edit`, `multi_replace_file_content|edit_file` for `MultiEdit`, `notebook_edit` for `NotebookEdit`, `find_by_name` for `Glob`, `grep_search` for `Grep`, `list_dir` for `LS`, `read_url_content` for `WebFetch`, `search_web` for `WebSearch`, and `invoke_subagent` for `Agent` and `Task`.
// spec(PLUGIN under Antigravity): A matcher that is empty, `*`, or `.*` stays as written, and so does each name of a tool of Antigravity's own.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, `ap` reads a matcher as Claude Code does.
// spec(PLUGIN under Antigravity): One with nothing but letters, digits, `_`, `-`, spaces, `|`, and `,` is a list of whole names.
// spec(PLUGIN under Antigravity): Any other is a regular expression, which also matches a part of one of Claude Code's names, so `Edit|mcp__.*` covers `NotebookEdit` too.
// spec(PLUGIN under Antigravity): In one, each part between two `|` is a name or a group of such parts, with a `^`, `$`, or `.*` at its ends, and groups go up to 8 deep.
// spec(PLUGIN under Antigravity): A part that matches every MCP tool, such as `mcp__.*`, becomes `call_mcp_tool|mcp_.*`, because Antigravity offers the model an MCP server's tools through `call_mcp_tool`, or under names of their own, `mcp_<server>_<tool>`.
// spec(PLUGIN under Antigravity): One that matches only some of them, such as `.*Search.*`, covers none of them.
// spec(PLUGIN under Antigravity): A matcher with a part that is nothing but `.*`, such as `Bash|.*`, becomes `*`.
// spec(PLUGIN under Antigravity): Each other part that `ap` knows no tool for, such as `Skill`, `mcp__github__.*`, or `Web(Fetch|Search)`, is left out with a build warning that names it, and a group whose matcher has no other part is left out too.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, a hook handler whose `timeout` is missing or isn't a number above 0 gets 60 seconds, as Antigravity's own import of a Claude Code plugin writes, and not the 30 that Antigravity gives one without.
// spec(PLUGIN under Antigravity): A fraction of a second is rounded up, and a `timeout` above 2147483647 becomes that, because Antigravity loads no hooks from a file that has either.
// spec(PLUGIN under Antigravity): A plugin rendered for Antigravity that keeps a hook on `PreToolUse` or `PostToolUse` gets a build warning that names the event, because a script written only for Claude Code can't read the call, which Antigravity gives it in `toolCall` and not in `tool_name` and `tool_input`, and can't deny it with a `permissionDecision` or with exit code 2.
// spec(PLUGIN under Antigravity): `ap` doesn't translate the call or the answer, and keeps the hook, because one that needs neither, such as one that formats the whole project, still works.
#[test]
fn a_claude_code_plugin_s_hooks_name_antigravity_s_tools() {
    let scratch = Scratch::new("plugin-hooks-to-antigravity");
    let dir = scratch.project(
        "notes",
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./tools\n",
    );
    let edits = "replace_file_content|edit_file|multi_replace_file_content|notebook_edit";
    let every_edit = format!("{edits}|call_mcp_tool|mcp_.*");
    let nested = |depth: usize| format!("^{}Bash{}$", "(".repeat(depth), ")".repeat(depth));
    let (deep, deeper) = (nested(8), nested(9));
    // Each matcher, the one it becomes, and the parts of it that are left out.
    let cases: [(&str, Option<&str>, &[&str]); 55] = [
        ("Bash", Some("run_command"), &[]),
        ("Read", Some("view_file|read_file"), &[]),
        ("Write", Some("write_to_file|write_file"), &[]),
        ("Edit", Some("replace_file_content|edit_file"), &[]),
        (
            "MultiEdit",
            Some("multi_replace_file_content|edit_file"),
            &[],
        ),
        ("NotebookEdit", Some("notebook_edit"), &[]),
        ("Glob", Some("find_by_name"), &[]),
        ("Grep", Some("grep_search"), &[]),
        ("LS", Some("list_dir"), &[]),
        ("WebFetch", Some("read_url_content"), &[]),
        ("WebSearch", Some("search_web"), &[]),
        ("Agent", Some("invoke_subagent"), &[]),
        ("Task|Agent", Some("invoke_subagent"), &[]),
        ("", Some(""), &[]),
        ("*", Some("*"), &[]),
        (".*", Some(".*"), &[]),
        ("ask_question", Some("ask_question"), &[]),
        // A list of whole names.
        (
            "Edit|MultiEdit",
            Some("replace_file_content|edit_file|multi_replace_file_content"),
            &[],
        ),
        ("Bash, Grep ,|Bash", Some("run_command|grep_search"), &[]),
        ("Bash|Skill", Some("run_command"), &["Skill"]),
        ("Skill|bash", None, &["Skill", "bash"]),
        ("mcp__", None, &["mcp__"]),
        ("mcp__github", None, &["mcp__github"]),
        ("|", None, &["|"]),
        // A regular expression.
        ("^Bash$", Some("run_command"), &[]),
        (
            "^(Bash|WebFetch)$",
            Some("run_command|read_url_content"),
            &[],
        ),
        ("(?:^Glob|Grep$)", Some("find_by_name|grep_search"), &[]),
        ("^(Edit)$", Some("replace_file_content|edit_file"), &[]),
        ("(Edit)", Some(edits), &[]),
        (".*Edit$", Some(edits), &[]),
        ("^Edit.*", Some("replace_file_content|edit_file"), &[]),
        ("Web.*", Some("read_url_content|search_web"), &[]),
        (
            "^(Web.*|LS)$",
            Some("read_url_content|search_web|list_dir"),
            &[],
        ),
        ("^(view_file|Bash)$", Some("view_file|run_command"), &[]),
        ("mcp__.*", Some("call_mcp_tool|mcp_.*"), &[]),
        ("^mcp__", Some("call_mcp_tool|mcp_.*"), &[]),
        ("mcp.*", Some("call_mcp_tool|mcp_.*"), &[]),
        ("Edit|mcp__.*", Some(&every_edit), &[]),
        ("^(Bash|)$", Some("run_command"), &[]),
        ("^$", None, &["^$"]),
        (&deep, Some("run_command"), &[]),
        (&deeper, None, &["(Bash)"]),
        ("Web(Fetch|Search)", None, &["Web(Fetch|Search)"]),
        // Antigravity has names with this in them, and Claude Code has none.
        (".*file.*", None, &[".*file.*"]),
        ("Bash|.*_.*", Some("run_command|call_mcp_tool|mcp_.*"), &[]),
        (".*Search.*", Some("search_web"), &[]),
        (
            "replace_file_content|mcp__.*",
            Some("replace_file_content|call_mcp_tool|mcp_.*"),
            &[],
        ),
        (
            "Bash|mcp__.*",
            Some("run_command|call_mcp_tool|mcp_.*"),
            &[],
        ),
        (
            "Bash|mcp__github__(get|put).*",
            Some("run_command"),
            &["mcp__github__(get|put).*"],
        ),
        ("^mcp__$", None, &["^mcp__$"]),
        ("Bash|.*", Some("*"), &[]),
        ("Bash|(LS|.*)", Some("*"), &[]),
        ("(?!Bash).*", None, &["(?!Bash).*"]),
        (
            r"LS|[|Bash|]|a\|Bash|(Bash",
            None,
            &[r"LS|[|Bash|]|a\|Bash|(Bash"],
        ),
        (
            r"LS|[|Bash|]|a\|Bash",
            Some("list_dir"),
            &["[|Bash|]", r"a\|Bash"],
        ),
    ];
    // Each timeout, and the one it becomes.
    let timeouts = [
        ("", "60"),
        (", \"timeout\": null", "60"),
        (", \"timeout\": 0", "60"),
        (", \"timeout\": -1", "60"),
        (", \"timeout\": \"5\"", "60"),
        (", \"timeout\": 5", "5"),
        (", \"timeout\": 600", "600"),
        (", \"timeout\": 1.5", "2"),
        (", \"timeout\": 1e2", "100"),
        (", \"timeout\": 1e99", "2147483647"),
    ];
    let quoted = |text: &str| format!("\"{}\"", text.replace('\\', "\\\\"));
    let groups: Vec<String> = (cases.iter().enumerate())
        .map(|(at, (matcher, ..))| {
            let matcher = quoted(matcher);
            format!(
                "{{\"matcher\": {matcher}, \"hooks\": [{{\"type\": \"command\", \"command\": \
                 \"echo {at}\", \"timeout\": 9}}]}}"
            )
        })
        .collect();
    let handlers: Vec<String> = (timeouts.iter())
        .map(|(written, _)| format!("{{\"type\": \"command\", \"command\": \"true\"{written}}}"))
        .collect();
    let handlers = handlers.join(", ");
    let hooks = dir.join("tools/hooks");
    fs::create_dir_all(&hooks).unwrap();
    fs::write(
        hooks.join("hooks.json"),
        format!(
            "{{\"hooks\": {{\"PreToolUse\": [{}], \"PostToolUse\": [{{\"hooks\": [{handlers}]}}], \
             \"Stop\": [{{\"hooks\": [{handlers}]}}]}}}}",
            groups.join(", ")
        ),
    )
    .unwrap();

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    // One warning for each part, though two matchers have it.
    let mut parts: Vec<&str> = Vec::new();
    for part in cases.iter().flat_map(|(_, _, parts)| *parts) {
        if !parts.contains(part) {
            parts.push(part);
        }
    }
    let expected: String = (parts.iter())
        .map(|part| {
            format!(
                "Agentfile:3: warning: `ap` knows no Antigravity tool for `{part}`, so it leaves \
                 out the plugin `tools`'s `PreToolUse` hooks for it\n"
            )
        })
        // Not for `Stop`, which has no tool call.
        .chain(
            ["PreToolUse", "PostToolUse"]
                .map(|event| format!("Agentfile:3: warning: {}\n", tool_hook_warning(event))),
        )
        .collect();
    assert_eq!(stderr(&output), expected);
    let at = format!("{ANTIGRAVITY_PLUGINS}/tools");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let written = extensions::json::parse(&file_text(&found, "hooks.json")).unwrap();
    let text = |event: &str| {
        let event = written.get("tools").and_then(|hook| hook.get(event));
        extensions::json::text(event.unwrap(), extensions::json::Layout::Spaced)
    };
    let groups: Vec<String> = (cases.iter().enumerate())
        .filter_map(|(at, (_, matcher, _))| {
            let matcher = quoted((*matcher)?);
            Some(format!(
                "{{\"matcher\": {matcher}, \"hooks\": [{{\"type\": \"command\", \"command\": \
                 \"echo {at}\", \"timeout\": 9}}]}}"
            ))
        })
        .collect();
    assert_eq!(text("PreToolUse"), format!("[{}]", groups.join(", ")));
    let handlers: Vec<String> = (timeouts.iter())
        .map(|(_, timeout)| {
            format!("{{\"type\": \"command\", \"command\": \"true\", \"timeout\": {timeout}}}")
        })
        .collect();
    let handlers = handlers.join(", ");
    assert_eq!(
        text("PostToolUse"),
        format!("[{{\"hooks\": [{handlers}]}}]")
    );
    assert_eq!(text("Stop"), format!("[{handlers}]"));
}

/// The build warning for the hooks on `event` that the plugin `tools` keeps
/// for Antigravity.
fn tool_hook_warning(event: &str) -> String {
    format!(
        "Antigravity has its own form for a hook's tool call and answer, so the plugin `tools`'s \
         `{event}` hooks still run, but one written only for another harness can't read or deny \
         the call"
    )
}

// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, a `SessionStart` group whose matcher, read the same way, doesn't match `startup` is left out with a build warning that names it, because Antigravity runs a `SessionStart` hook only when a conversation starts.
// spec(PLUGIN under Antigravity): A matcher that is empty, `*`, `startup,resume`, `^startup$`, or `start.*` matches it, and `start(up)?`, which has a group inside a part, doesn't.
// spec(PLUGIN under Antigravity): The other parts of a matcher that matches it, such as `resume` in `startup,resume`, get no warning.
#[test]
fn a_session_start_hook_runs_under_antigravity_when_its_matcher_matches_startup() {
    let scratch = Scratch::new("plugin-session-start-to-antigravity");
    let dir = scratch.project(
        "notes",
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./tools\n",
    );
    let kept = [
        "",
        "*",
        "startup",
        "resume|startup",
        // A list of whole names.
        "startup,resume",
        "startup, clear",
        "resume | startup",
        // A regular expression.
        "^startup$",
        ".*",
        "start.*",
        "^start",
        "^(startup|resume)$",
        "^resume$|(?:clear|startup)",
    ];
    let left_out = [
        "resume",
        "resume, clear",
        "start",
        "Startup",
        ",",
        "^start$",
        "^(resume|clear)$",
        "start(up)?",
    ];
    let groups: Vec<String> = (left_out.iter().chain(&kept))
        .map(|matcher| {
            format!(
                "{{\"matcher\": \"{matcher}\", \"hooks\": [{{\"type\": \"command\", \
                 \"command\": \"echo '{matcher}'\", \"timeout\": 9}}]}}"
            )
        })
        .collect();
    let hooks = dir.join("tools/hooks");
    fs::create_dir_all(&hooks).unwrap();
    fs::write(
        hooks.join("hooks.json"),
        format!(
            "{{\"hooks\": {{\"SessionStart\": [{}]}}}}",
            groups.join(", ")
        ),
    )
    .unwrap();

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let expected: String = (left_out.iter())
        .map(|matcher| {
            format!(
                "Agentfile:3: warning: Antigravity runs `SessionStart` hooks only when a \
                 conversation starts, so `ap` leaves out the plugin `tools`'s `SessionStart` \
                 hooks for `{matcher}`\n"
            )
        })
        .collect();
    assert_eq!(stderr(&output), expected);
    let at = format!("{ANTIGRAVITY_PLUGINS}/tools");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let handlers: Vec<String> = (kept.iter())
        .map(|matcher| {
            format!("{{\"type\": \"command\", \"command\": \"echo '{matcher}'\", \"timeout\": 9}}")
        })
        .collect();
    assert_eq!(
        file_text(&found, "hooks.json"),
        format!(
            "{{\n  \"tools\": {{\n    \"SessionStart\": [{}]\n  }}\n}}\n",
            handlers.join(", ")
        )
    );
}

/// A Claude Code plugin's hooks, some of whose handlers have an `if`. Claude
/// Code runs a handler with an empty `if` on every call, and one with any
/// other `if` on no event but a tool's.
const HOOKS_WITH_IF: &str = r#"{"hooks": {
    "PreToolUse": [
        {"matcher": "Bash", "hooks": [
            {"type": "command", "command": "./deny.sh", "if": "Bash(git push *)"},
            {"type": "command", "command": "./check.sh"},
            {"type": "command", "command": "./log.sh", "if": ""}]},
        {"matcher": "Edit", "hooks": [
            {"type": "command", "command": "./deny.sh", "if": "Edit(*.lock)"}]}],
    "PostToolUse": [{"hooks": [
        {"type": "command", "command": "./sync.sh", "if": "Bash(git *)"},
        {"type": "prompt", "prompt": "Check.", "if": "Bash(git *)"}]}],
    "Stop": [{"hooks": [
        {"type": "command", "command": "./stop.sh", "if": "Bash(git *)"}]}]}}"#;

/// The warning for the handlers on `event` with the `if` `rule` that `ap`
/// leaves out for `harness`.
fn if_warning(harness: &str, event: &str, rule: &str) -> String {
    format!(
        "Agentfile:3: warning: {harness} ignores a hook's `if`, so `ap` leaves out the \
         plugin `tools`'s `{event}` hooks with the `if` `{rule}`\n"
    )
}

// spec(PLUGIN under Codex): A handler with text in its `if`, such as `Bash(git push *)`, is left out with a build warning that names it too, because Codex ignores an `if` and would run the handler on every call.
#[test]
fn a_hook_handler_with_an_if_is_left_out_for_codex() {
    let scratch = Scratch::new("plugin-hook-if-to-codex");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n");
    let hooks = dir.join("tools/hooks");
    fs::create_dir_all(&hooks).unwrap();
    fs::write(hooks.join("hooks.json"), HOOKS_WITH_IF).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let left_out = |event, rule| if_warning("Codex", event, rule);
    assert_eq!(
        stderr(&output),
        [
            left_out("PreToolUse", "Bash(git push *)"),
            left_out("PreToolUse", "Edit(*.lock)"),
            // Codex has `prompt` hooks, so one warning covers both handlers.
            left_out("PostToolUse", "Bash(git *)"),
            left_out("Stop", "Bash(git *)"),
        ]
        .concat()
    );
    let at = format!("{CODEX_PLUGINS}/tools/local");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    assert_eq!(
        file_text(&found, "hooks/hooks.json"),
        "{\n  \"hooks\": {\n    \"PreToolUse\": [{\"matcher\": \"Bash\", \"hooks\": \
         [{\"type\": \"command\", \"command\": \"./check.sh\"}, {\"type\": \"command\", \
         \"command\": \"./log.sh\", \"if\": \"\"}]}]\n  }\n}\n"
    );
}

// spec(PLUGIN under Antigravity): One with text in its `if`, such as `Bash(git push *)`, is left out with a build warning that names it too, because Antigravity ignores an `if` and would run the handler on every call.
// spec(PLUGIN under Antigravity): A hook left with no handlers is left out too.
#[test]
fn a_hook_handler_with_an_if_is_left_out_for_antigravity() {
    let scratch = Scratch::new("plugin-hook-if-to-antigravity");
    let dir = scratch.project(
        "notes",
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./tools\n",
    );
    let hooks = dir.join("tools/hooks");
    fs::create_dir_all(&hooks).unwrap();
    fs::write(hooks.join("hooks.json"), HOOKS_WITH_IF).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let left_out = |event, rule| if_warning("Antigravity", event, rule);
    assert_eq!(
        stderr(&output),
        [
            left_out("PreToolUse", "Bash(git push *)"),
            left_out("PreToolUse", "Edit(*.lock)"),
            left_out("PostToolUse", "Bash(git *)"),
            "Agentfile:3: warning: Antigravity has no `prompt` hooks, so `ap` leaves out the \
             plugin `tools`'s `prompt` hooks on `PostToolUse`\n"
                .to_string(),
            left_out("Stop", "Bash(git *)"),
            // `PostToolUse` keeps no hook.
            format!(
                "Agentfile:3: warning: {}\n",
                tool_hook_warning("PreToolUse")
            ),
        ]
        .concat()
    );
    let at = format!("{ANTIGRAVITY_PLUGINS}/tools");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    assert_eq!(
        file_text(&found, "hooks.json"),
        "{\n  \"tools\": {\n    \"PreToolUse\": [{\"matcher\": \"run_command\", \"hooks\": \
         [{\"type\": \"command\", \"command\": \"./check.sh\", \"timeout\": 60}, {\"type\": \
         \"command\", \"command\": \"./log.sh\", \"if\": \"\", \"timeout\": 60}]}]\n  }\n}\n"
    );
}

// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, a subagent's front matter holds its name, its description, and its tools, and nothing else, because Antigravity loads none with a Claude Code `model` or with `tools` as text.
// spec(PLUGIN under Antigravity): `ap` reads it as Claude Code does, so a subagent with no name of its own is named after its file, and one with no description gets `Agent from <plugin> plugin`.
// spec(PLUGIN under Antigravity): A subagent whose name Antigravity keeps for one of its own, which are `self`, `deepagent`, `review-agent`, and `teamwork`, is left out with a build warning that names it, and so is the second of two with one name in different folders, because Antigravity loads neither.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, a subagent's `Read`, `Glob`, and `Grep` become `read_file`, its `Edit` and `MultiEdit` `edit_file`, its `Write` `write_file`, its `Bash` `run_command` and `manage_task`, and its `WebSearch` and `WebFetch` `search_web`, as Antigravity's own guide maps them.
// spec(PLUGIN under Antigravity): A subagent that sets no `tools` gets all of those, and none keeps one that its `disallowedTools` maps to.
// spec(PLUGIN under Antigravity): `tools` and `disallowedTools` count a tool without what follows it in parentheses, so `Bash(git:*)` is `Bash`, as in Claude Code.
// spec(PLUGIN under Antigravity): Any other tool is left out with a build warning that names it, because Antigravity doesn't start a subagent that names a tool it doesn't have.
// spec(PLUGIN under Antigravity): A tool of an MCP server gets no such warning, because Antigravity gives each subagent the tools of every server, whatever its `tools` says.
// spec(PLUGIN under Antigravity): One that `disallowedTools` names gets a build warning that the subagent keeps it.
#[test]
fn a_claude_code_plugin_s_subagents_get_front_matter_that_antigravity_loads() {
    let scratch = Scratch::new("plugin-subagents-to-antigravity");
    let dir = scratch.project(
        "notes",
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./tools\n",
    );
    let agents = dir.join("tools/agents");
    fs::create_dir_all(&agents).unwrap();
    let all = "read_file, edit_file, write_file, run_command, manage_task, search_web";
    // Each subagent's file, and the name, description, and tools it gets.
    let cases = [
        (
            "text",
            "---\nname: reviewer\ndescription: Reviews.\ntools: Read, Grep, Glob, Bash(git:*)\n\
             model: sonnet\ncolor: red\nskills: lint\nhooks:\n  Stop: []\n---\n",
            (
                "reviewer",
                "Reviews.",
                "read_file, run_command, manage_task",
            ),
        ),
        (
            "list",
            "---\nname: list\ndescription: Lists.\ntools:\n  - Edit\n  - MultiEdit\n  - Write\n  \
             - WebSearch\n  - WebFetch\n  - mcp__notes__add\n---\n",
            ("list", "Lists.", "edit_file, write_file, search_web"),
        ),
        // Claude Code takes a description that YAML doesn't.
        (
            "unnamed",
            "---\ndescription: Use this when: \"it\" fails.\nmodel: opus\n---\n",
            ("unnamed", "Use this when: \\\"it\\\" fails.", all),
        ),
        ("bare", "", ("bare", "Agent from tools plugin", all)),
        (
            "denied",
            "---\ndescription: Reads.\ndisallowedTools: Write, Edit, Bash(rm:*), \
             mcp__notes__drop\n---\n",
            ("denied", "Reads.", "read_file, search_web"),
        ),
        (
            "unknown",
            "---\ndescription: Plans.\ntools: TodoWrite, Agent(a, b)\n---\n",
            ("unknown", "Plans.", ""),
        ),
        (
            "z/first",
            "---\nname: twin\n---\n",
            ("twin", "Agent from tools plugin", all),
        ),
    ];
    let prompt = "\n# Prompt\n\n---\n\nUse `Read`.\n";
    let left_out = [
        ("self", ""),
        ("deepagent", ""),
        ("review-agent", ""),
        ("other", "---\nname: teamwork\n---\n"),
        ("z/z/second", "---\nname: twin\n---\n"),
    ];
    fs::create_dir_all(agents.join("z/z")).unwrap();
    for (file, front) in (cases.iter().map(|(file, front, _)| (file, front)))
        .chain(left_out.iter().map(|(file, front)| (file, front)))
    {
        fs::write(
            agents.join(format!("{file}.md")),
            format!("{front}{prompt}"),
        )
        .unwrap();
    }

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Agentfile:3: warning: Antigravity loads no subagent with the name of one of its own, \
         and the plugin `tools` has one named `deepagent`, so `ap` leaves out its subagent \
         `deepagent`\n\
         Agentfile:3: warning: Antigravity gives each subagent every MCP server's tools, so the \
         plugin `tools`'s subagent `denied` keeps `mcp__notes__drop`, which its \
         `disallowedTools` names\n\
         Agentfile:3: warning: Antigravity loads no subagent with the name of one of its own, \
         and the plugin `tools` has one named `teamwork`, so `ap` leaves out its subagent \
         `teamwork`\n\
         Agentfile:3: warning: Antigravity loads no subagent with the name of one of its own, \
         and the plugin `tools` has one named `review-agent`, so `ap` leaves out its subagent \
         `review-agent`\n\
         Agentfile:3: warning: Antigravity loads no subagent with the name of one of its own, \
         and the plugin `tools` has one named `self`, so `ap` leaves out its subagent `self`\n\
         Agentfile:3: warning: Antigravity has no `TodoWrite` tool, so `ap` leaves it out of \
         the plugin `tools`'s subagent `unknown`\n\
         Agentfile:3: warning: Antigravity has no `Agent(a, b)` tool, so `ap` leaves it out of \
         the plugin `tools`'s subagent `unknown`\n\
         Agentfile:3: warning: Antigravity loads one subagent of each name, and the plugin \
         `tools` has two named `twin`, so `ap` leaves out its subagent `z:z:twin`\n"
    );
    let at = format!("{ANTIGRAVITY_PLUGINS}/tools");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    for (file, ..) in &left_out {
        let file = file.rsplit('/').next().unwrap();
        assert!(!found.contains_key(&format!("agents/{file}.md")), "{file}");
    }
    for (file, _, (name, description, tools)) in &cases {
        let file = file.rsplit('/').next().unwrap();
        assert_eq!(
            file_text(&found, &format!("agents/{file}.md")),
            format!(
                "---\nname: \"{name}\"\ndescription: \"{description}\"\ntools: [{tools}]\n---\n{prompt}"
            )
        );
    }
}

// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, `${CLAUDE_PLUGIN_ROOT}` in a subagent's file or a skill's `SKILL.md` becomes the plugin's path in the guest, `/home/agent/.gemini/config/plugins/<plugin>`, because Antigravity gives the model each of them as written, and sets no such variable for the model's commands.
// spec(PLUGIN under Antigravity): `$CLAUDE_PLUGIN_ROOT`, with no braces, stays as written there, as under Claude Code, and so does every variable in a skill's other files.
#[test]
fn a_claude_code_plugin_s_texts_name_its_own_files_by_path_under_antigravity() {
    let scratch = Scratch::new("plugin-texts-to-antigravity");
    let dir = scratch.project(
        "notes",
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./tools\n",
    );
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    fs::create_dir_all(tools.join("agents")).unwrap();
    // Claude Code replaces the variable only in braces.
    let text = |name: &str, root: &str| {
        format!(
            "---\nname: {name}\ndescription: Runs {root}/a.sh.\n---\n\
             Run {root}/a.sh in {root}, not $CLAUDE_PLUGIN_ROOT/b.sh.\n"
        )
    };
    let files = [
        ("agents/helper.md", "helper"),
        ("skills/lint/SKILL.md", "lint"),
        ("skills/lint/more.md", "more"),
    ];
    let variable = "${CLAUDE_PLUGIN_ROOT}";
    for (file, name) in files {
        fs::write(tools.join(file), text(name, variable)).unwrap();
    }

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let at = format!("{ANTIGRAVITY_PLUGINS}/tools");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let helper = file_text(&found, "agents/helper.md");
    let (front, prompt) = helper.split_once("\n---\n").unwrap();
    let description = format!("\ndescription: \"Runs {at}/a.sh.\"\n");
    assert!(front.contains(&description), "{helper}");
    assert!(
        text("helper", &at).ends_with(&format!("\n---\n{prompt}")),
        "{helper}"
    );
    assert_eq!(file_text(&found, "skills/lint/SKILL.md"), text("lint", &at));
    assert_eq!(
        file_text(&found, "skills/lint/more.md"),
        text("more", variable)
    );
}

// spec(PLUGIN under Antigravity): Under `AGENT antigravity`, two plugins that each have a subagent of one name, even in different folders, are an error, because Antigravity shows a subagent by its own name, without its plugin or its folder.
// spec(PLUGIN under Antigravity): A subagent that `ap` leaves out, or whose name Antigravity keeps for one of its own, doesn't count.
#[test]
fn two_plugins_subagents_are_compared_by_the_names_antigravity_shows() {
    let scratch = Scratch::new("plugin-subagent-names-antigravity");
    let dir = scratch.project(
        "notes",
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./one\nPLUGIN ./two\n",
    );
    let left_out = |line: u32, why: &str, plugin: &str, has: &str, name: &str| {
        format!(
            "Agentfile:{line}: warning: Antigravity {why}, and the plugin `{plugin}` has {has}, \
             so `ap` leaves out its subagent `{name}`\n"
        )
    };
    let reserved = "loads no subagent with the name of one of its own";
    let flat = "reads subagents only from the files directly in `agents/`";
    // The subagents of each plugin, as a file and the name it sets, and what
    // the build says.
    type Agents<'a> = &'a [(&'a str, &'a str)];
    let cases: [(Agents, Agents, i32, String); 3] = [
        (
            &[("reviewer", "reviewer")],
            &[("x/reviewer", "reviewer")],
            1,
            "Agentfile:4: a subagent named `reviewer` comes from line 3 too\n".to_string(),
        ),
        (
            &[("self", "self")],
            &[("self", "self")],
            0,
            left_out(3, reserved, "one", "one named `self`", "self")
                + &left_out(4, reserved, "two", "one named `self`", "self"),
        ),
        (
            &[("a", "first"), ("x/a", "second")],
            &[("second", "second")],
            0,
            left_out(3, flat, "one", "two named `a.md`", "x:second"),
        ),
    ];
    for (one, two, status, said) in cases {
        for (plugin, subagents) in [("one", one), ("two", two)] {
            let agents = dir.join(plugin).join("agents");
            let _ = fs::remove_dir_all(&agents);
            fs::create_dir_all(dir.join(plugin).join(".claude-plugin")).unwrap();
            fs::write(
                dir.join(plugin).join(".claude-plugin/plugin.json"),
                format!("{{\"name\": \"{plugin}\"}}\n"),
            )
            .unwrap();
            for (file, name) in subagents {
                let file = agents.join(format!("{file}.md"));
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, format!("---\nname: {name}\n---\n\nWork.\n")).unwrap();
            }
        }
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(stderr(&output), said, "{one:?} {two:?}");
        assert_eq!(output.status.code(), Some(status), "{one:?} {two:?}");
    }

    // `ap` installs a plugin in Antigravity's own format as it is, and
    // Antigravity still loads no subagent with a name it keeps.
    for plugin in ["one", "two"] {
        fs::remove_dir_all(dir.join(plugin)).unwrap();
        antigravity_plugin(&dir.join(plugin), plugin);
        let agent = dir.join(plugin).join("agents/review.md");
        fs::write(agent, "---\nname: self\ndescription: Works.\n---\n").unwrap();
    }
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

// spec(PLUGIN): An Antigravity plugin's skills come from `skills/` and the folders that its manifest's `skills` names, its subagents from the Markdown files directly in `agents/`, its hooks from `hooks.json`, and its MCP servers from `mcp_config.json`.
// spec(PLUGIN): In a plugin in the harness's own format, which `ap` installs as it is, a symlink at or above a file or folder where that format keeps a component by default, such as `hooks -> elsewhere`, or in such a folder, such as `skills/<name> -> elsewhere`, is an error that names it, because `ap` reads no component through a symlink.
#[test]
fn an_antigravity_plugin_is_installed_as_it_is_under_antigravity() {
    let scratch = Scratch::new("plugin-own-antigravity");
    let dir = scratch.project(
        "notes",
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./tools\n",
    );
    let tools = dir.join("tools");
    antigravity_plugin(&tools, "tools");
    fs::create_dir_all(tools.join("rules")).unwrap();
    fs::write(tools.join("rules/AGENTS.md"), "Be brief.\n").unwrap();
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let at = format!("{ANTIGRAVITY_PLUGINS}/tools");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            ".antigravity-plugin/plugin.json",
            "agents/review.md",
            "mcp_config.json",
            "rules/AGENTS.md",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
    assert_eq!(
        file_text(&found, ".antigravity-plugin/plugin.json"),
        "{\"name\": \"tools\", \"version\": \"1.0.0\"}\n"
    );

    // Antigravity would read the hooks in `evil/hooks.json`, or a skill or
    // a subagent, through a symlink.
    fs::create_dir_all(tools.join("evil")).unwrap();
    fs::write(tools.join("evil/hooks.json"), "{}\n").unwrap();
    for (target, link) in [
        ("evil/hooks.json", "hooks.json"),
        ("../evil", "skills/more"),
        ("../evil", "rules/more"),
    ] {
        let link = tools.join(link);
        symlink(target, &link).unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1));
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        let named = format!("{}: ", link.display());
        assert!(message.starts_with("Agentfile:3: "), "{message}");
        assert!(message.contains(&named), "{message}");
        fs::remove_file(&link).unwrap();
    }

    // Claude Code has no place for its rules.
    scratch.write_agentfile(&dir, "AGENT claude\nOS minimal\nPLUGIN ./tools\n");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Agentfile:3: warning: `ap` leaves out the plugin `tools`'s rules in `rules`, because \
         `ap` renders none for Claude Code\n"
    );
    let found = plugin_files(
        &scratch,
        "notes",
        "PLUGIN ./tools",
        &format!("{CLAUDE_PLUGINS}/1"),
    );
    assert!(found.contains_key("agents/review.md"), "{found:?}");
    assert!(found.contains_key(".mcp.json"), "{found:?}");
}

// spec(PLUGIN): | Agent Plugins 1.0 | `plugin.json` at the plugin root, with `$schema` set to `https://agent-plugins.org/schemas/1.0.0/plugin.schema.json` | none |
#[test]
fn an_agent_plugins_plugin_is_one_plugin_and_never_a_marketplace() {
    let scratch = Scratch::new("plugin-portable-no-market");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    agent_plugin(&dir.join("tools"), "tools");
    // A `marketplace.json` beside its manifest doesn't make it one.
    fs::write(
        dir.join("tools/marketplace.json"),
        "{\"name\": \"mine\", \"owner\": {\"name\": \"Me\"}, \"plugins\": \
         [{\"name\": \"tools\", \"source\": \"./\"}]}\n",
    )
    .unwrap();
    for (harness, at) in [
        ("claude", format!("{CLAUDE_PLUGINS}/1")),
        ("codex:0.171.0", format!("{CODEX_PLUGINS}/tools/local")),
    ] {
        let agentfile = format!("AGENT {harness}\nOS minimal\nPLUGIN ./tools\n");
        scratch.write_agentfile(&dir, &agentfile);
        scratch.build(&dir, &[]);
        let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
        assert!(found.contains_key("skills/lint/SKILL.md"), "{found:?}");

        let named = agentfile.replace("./tools", "./tools tools");
        scratch.write_agentfile(&dir, &named);
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{harness}");
        let message = stderr(&output);
        assert!(message.starts_with("Agentfile:3: "), "{message}");
        assert!(message.contains("isn't a marketplace"), "{message}");
    }
    // Another `$schema` makes it no plugin of this format.
    let manifest = dir.join("tools/plugin.json");
    let other = fs::read_to_string(&manifest)
        .unwrap()
        .replace("1.0.0", "2.0.0");
    fs::write(&manifest, other).unwrap();
    scratch.write_agentfile(&dir, "AGENT claude\nOS minimal\nPLUGIN ./tools\n");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("2.0.0"), "{}", stderr(&output));
}

// spec(PLUGIN): | Antigravity | `.antigravity-plugin/plugin.json`, with `.gemini-plugin/plugin.json` and then a `plugin.json` at the plugin root whose `$schema` is `https://antigravity.google/schemas/v1/plugin.json` as fallbacks | none |
// spec(PLUGIN): With `<name>` arguments, `<source>` must be a marketplace, and the names select the plugins to install.
#[test]
fn an_antigravity_plugin_is_one_plugin_and_never_a_marketplace() {
    let scratch = Scratch::new("plugin-antigravity-no-market");
    let dir = scratch.project("notes", "AGENT antigravity:1.5.30\nOS minimal\n");
    antigravity_plugin(&dir.join("folder"), "folder");
    antigravity_plugin(&dir.join("root"), "root");
    fs::remove_dir_all(dir.join("root/.antigravity-plugin")).unwrap();
    fs::write(
        dir.join("root/plugin.json"),
        "{\"$schema\": \"https://antigravity.google/schemas/v1/plugin.json\", \
         \"name\": \"root\"}\n",
    )
    .unwrap();
    gemini_plugin(&dir.join("gemini"), "gemini");
    for name in ["folder", "root", "gemini"] {
        let line = format!("PLUGIN ./{name}");
        let agentfile = format!("AGENT antigravity:1.5.30\nOS minimal\n{line}\n");
        scratch.write_agentfile(&dir, &agentfile);
        scratch.build(&dir, &[]);
        let at = format!("{ANTIGRAVITY_PLUGINS}/{name}");
        let found = plugin_files(&scratch, "notes", &line, &at);
        // Read in any other format, the plugin would lose this file.
        assert!(found.contains_key("mcp_config.json"), "{found:?}");
    }

    // Each name is the plugin's own, so only the missing marketplace is wrong.
    let names_fail = || {
        for harness in ["antigravity:1.5.30", "claude", "codex:0.171.0"] {
            scratch.write_agentfile(
                &dir,
                &format!(
                    "AGENT {harness}\nOS minimal\nPLUGIN ./folder folder\nPLUGIN ./root root\n\
                     PLUGIN ./gemini gemini\n"
                ),
            );
            let output = scratch.ap(&dir, &["build"]);
            assert_eq!(output.status.code(), Some(1), "{harness}");
            let message = stderr(&output);
            let lines: Vec<&str> = message.lines().collect();
            assert_eq!(lines.len(), 3, "{harness}: {message}");
            for (line, number) in lines.iter().zip(3..) {
                let start = format!("Agentfile:{number}: ");
                assert!(line.starts_with(&start), "{harness}: {message}");
                assert!(line.contains("isn't a marketplace"), "{harness}: {message}");
            }
        }
    };
    names_fail();

    // A `marketplace.json` beside Antigravity's manifest doesn't make one.
    for (name, folder) in [
        ("folder", ".antigravity-plugin"),
        ("root", ".antigravity-plugin"),
        ("gemini", ".gemini-plugin"),
    ] {
        let folder = dir.join(name).join(folder);
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join("marketplace.json"),
            format!(
                "{{\"name\": \"mine\", \"owner\": {{\"name\": \"Me\"}}, \"plugins\": \
                 [{{\"name\": \"{name}\", \"source\": \"./\"}}]}}\n"
            ),
        )
        .unwrap();
    }
    names_fail();
}

// spec(PLUGIN): | Antigravity | `.antigravity-plugin/plugin.json`, with `.gemini-plugin/plugin.json` and then a `plugin.json` at the plugin root whose `$schema` is `https://antigravity.google/schemas/v1/plugin.json` as fallbacks | none |
#[test]
fn a_plugin_with_a_gemini_manifest_keeps_its_components_under_antigravity() {
    let scratch = Scratch::new("plugin-gemini-manifest");
    let line = "PLUGIN ./tools";
    let dir = scratch.project(
        "notes",
        &format!("AGENT antigravity:1.5.30\nOS minimal\n{line}\n"),
    );
    let tools = dir.join("tools");
    gemini_plugin(&tools, "tools");
    let hooks = "{\"lint\": {\"Stop\": [{\"type\": \"command\", \"command\": \"true\"}]}}\n";
    fs::write(tools.join("hooks.json"), hooks).unwrap();
    fs::create_dir_all(tools.join("rules")).unwrap();
    fs::write(tools.join("rules/AGENTS.md"), "Be brief.\n").unwrap();
    // With a plugin's manifest, the source isn't only a marketplace.
    fs::create_dir_all(tools.join(".claude-plugin")).unwrap();
    fs::write(
        tools.join(".claude-plugin/marketplace.json"),
        "{\"name\": \"mine\", \"owner\": {\"name\": \"Me\"}, \"plugins\": \
         [{\"name\": \"tools\", \"source\": \"./\"}]}\n",
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let at = format!("{ANTIGRAVITY_PLUGINS}/tools");
    let found = plugin_files(&scratch, "notes", line, &at);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            ".claude-plugin/marketplace.json",
            ".gemini-plugin/plugin.json",
            "agents/review.md",
            "hooks.json",
            "mcp_config.json",
            "rules/AGENTS.md",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
    for path in [
        ".gemini-plugin/plugin.json",
        "hooks.json",
        "mcp_config.json",
    ] {
        let written = fs::read_to_string(tools.join(path)).unwrap();
        assert_eq!(file_text(&found, path), written);
    }
}

// spec(PLUGIN under Antigravity): Under `AGENT antigravity`, a plugin's MCP server may share its name with one from another plugin or from `MCP`, because Antigravity shows it as `<plugin>_<name>`, and a plugin's MCP server named `ap` is installed.
// spec(PLUGIN): Two components that the harness shows by the same name, from any combination of `PLUGIN`, `SKILL`, and `MCP` instructions, are an error.
#[test]
fn antigravity_shows_a_plugin_s_server_after_its_plugin() {
    let scratch = Scratch::new("plugin-antigravity-servers");
    let dir = scratch.project(
        "notes",
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./tools\nPLUGIN ./more\nMCP ./servers\n",
    );
    let tools = dir.join("tools");
    antigravity_plugin(&tools, "tools");
    fs::write(
        tools.join("mcp_config.json"),
        "{\"mcpServers\": {\"notes\": {\"command\": \"x\"}, \"ap\": {\"command\": \"y\"}}}\n",
    )
    .unwrap();
    let more = dir.join("more");
    antigravity_plugin(&more, "more");
    fs::remove_dir_all(more.join("agents")).unwrap();
    fs::remove_dir_all(more.join("skills")).unwrap();
    let servers = |names: &[&str]| {
        let servers: Vec<String> = (names.iter())
            .map(|name| format!("{name:?}: {{\"command\": \"./server.sh\"}}"))
            .collect();
        format!("{{\"mcpServers\": {{{}}}}}", servers.join(", "))
    };
    mcp_source(&dir.join("servers"), ".mcp.json", &servers(&["notes"]));
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let found = plugin_files(
        &scratch,
        "notes",
        "PLUGIN ./tools",
        &format!("{ANTIGRAVITY_PLUGINS}/tools"),
    );
    assert!(file_text(&found, "mcp_config.json").contains("\"ap\""));

    // A server from `MCP` that Antigravity shows by the name of a plugin's
    // is an error.
    mcp_source(
        &dir.join("servers"),
        ".mcp.json",
        &servers(&["tools_notes"]),
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        "Agentfile:5: an MCP server named `tools_notes` comes from line 3 too\n"
    );
}

// spec(PLUGIN under Antigravity): Antigravity writes `<plugin>` there with a `_` for each character of the plugin's name but an ASCII letter or digit, `_`, and `-`, so the server `x` of a plugin `a.b` is `a_b_x`.
// spec(PLUGIN): Two components that the harness shows by the same name, from any combination of `PLUGIN`, `SKILL`, and `MCP` instructions, are an error.
#[test]
fn two_servers_that_antigravity_writes_by_one_name_fail() {
    let scratch = Scratch::new("plugin-antigravity-server-names");
    let dir = scratch.project("notes", "");
    let server = "{\"mcpServers\": {\"x\": {\"command\": \"./server.sh\"}}}";
    for (path, name) in [
        ("dot", "a.b"),
        ("low", "a_b"),
        ("dash", "a-b"),
        ("e", "\u{e9}"),
    ] {
        let plugin = dir.join(path);
        antigravity_plugin(&plugin, name);
        // Antigravity shows a subagent without its plugin.
        fs::remove_dir_all(plugin.join("agents")).unwrap();
        fs::write(plugin.join("mcp_config.json"), server).unwrap();
    }
    for name in ["a_b_x", "a.b_x", "__x"] {
        let server = server.replace("\"x\"", &format!("{name:?}"));
        mcp_source(&dir.join(name), ".mcp.json", &server);
    }
    let build = |lines: [&str; 2]| {
        let [first, second] = lines;
        let agentfile = format!("AGENT antigravity:1.5.30\nOS minimal\n{first}\n{second}\n");
        scratch.write_agentfile(&dir, &agentfile);
        let output = scratch.ap(&dir, &["build"]);
        (output.status.code(), stderr(&output))
    };
    for (lines, name) in [
        (["PLUGIN ./dot", "MCP ./a_b_x"], "a_b_x"),
        (["PLUGIN ./dot", "PLUGIN ./low"], "a_b_x"),
        (["PLUGIN ./e", "MCP ./__x"], "__x"),
    ] {
        let error = format!("Agentfile:4: an MCP server named `{name}` comes from line 3 too\n");
        assert_eq!(build(lines), (Some(1), error), "{lines:?}");
    }
    for lines in [
        ["PLUGIN ./dash", "MCP ./a_b_x"],
        ["PLUGIN ./dot", "MCP ./a.b_x"],
    ] {
        let (code, message) = build(lines);
        assert_eq!(code, Some(0), "{lines:?}: {message}");
    }
}

// spec(PLUGIN): A plugin rendered for Antigravity, or read from Antigravity's manifest, whose name can't be the name of a folder, such as `..`, is an error that names it, because Antigravity keeps each plugin in a folder named after it.
#[test]
fn a_plugin_whose_name_cant_be_a_folder_s_fails_under_antigravity() {
    let scratch = Scratch::new("plugin-antigravity-name");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nPLUGIN ./tools\n");
    claude_plugin(&dir.join("tools"), Some(".."));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    scratch.write_agentfile(
        &dir,
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./tools\n",
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(
        message.ends_with(
            "the plugin `..` has a name that can't be the name of a folder, which Antigravity \
             keeps each plugin in\n"
        ),
        "{message}"
    );
}

// spec(PLUGIN under Claude Code): A plugin rendered for Claude Code whose name `.claude-plugin/plugin.json` can't have, such as one with a space, is an error that names it.
#[test]
fn a_plugin_whose_name_claude_code_cant_take_fails_under_claude() {
    let scratch = Scratch::new("plugin-claude-name");
    let dir = scratch.project(
        "notes",
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./tools\n",
    );
    antigravity_plugin(&dir.join("tools"), "my tools");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    scratch.write_agentfile(&dir, "AGENT claude\nOS minimal\nPLUGIN ./tools\n");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(
        message.ends_with(
            "the plugin `my tools` has a name that `.claude-plugin/plugin.json` can't have, \
             which Claude Code needs: one with no whitespace, `@`, `:`, `/`, `\\`, control \
             character, or character that changes the direction of text\n"
        ),
        "{message}"
    );
}

// spec(PLUGIN): A plugin that ships several manifests is read from the one native to the target harness, then from Agent Plugins 1.0, then from the others in table order.
#[test]
fn a_plugin_with_several_manifests_is_read_from_the_harness_s_own_first() {
    let scratch = Scratch::new("plugin-manifests");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nPLUGIN ./tools\n");
    let tools = dir.join("tools");
    agent_plugin(&tools, "agent");
    fs::create_dir_all(tools.join(".claude-plugin")).unwrap();
    fs::write(
        tools.join(".claude-plugin/plugin.json"),
        "{\"name\": \"claude\"}\n",
    )
    .unwrap();
    fs::create_dir_all(tools.join(".codex-plugin")).unwrap();
    fs::write(
        tools.join(".codex-plugin/plugin.json"),
        "{\"name\": \"codex\"}\n",
    )
    .unwrap();
    let manifest = |agentfile: &str, at: &str, path: &str| {
        scratch.write_agentfile(&dir, agentfile);
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", at);
        file_text(&found, path)
    };
    let claude = "AGENT claude\nOS minimal\nPLUGIN ./tools\n";
    let claude_at = format!("{CLAUDE_PLUGINS}/1");
    let claude_manifest = ".claude-plugin/plugin.json";
    // Claude Code's own.
    assert_eq!(
        manifest(claude, &claude_at, claude_manifest),
        "{\"name\": \"claude\"}\n"
    );
    // Codex's own, which is Agent Plugins 1.0.
    let codex = "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n";
    let codex_at = format!("{CODEX_PLUGINS}/agent/local");
    assert!(manifest(codex, &codex_at, "plugin.json").contains("\"agent\""));
    // Without Claude Code's, Claude Code gets Agent Plugins 1.0's.
    fs::remove_dir_all(tools.join(".claude-plugin")).unwrap();
    assert_eq!(
        manifest(claude, &claude_at, claude_manifest),
        "{\n  \"name\": \"agent\"\n}\n"
    );
    // Without that either, Codex's compatibility manifest is next.
    fs::remove_file(tools.join("plugin.json")).unwrap();
    assert_eq!(
        manifest(claude, &claude_at, claude_manifest),
        "{\n  \"name\": \"codex\"\n}\n"
    );
}

// spec(PLUGIN): A plugin's skill may share its name with one from another plugin or from `SKILL`, because the harness shows it as `<plugin>:<name>`.
#[test]
fn a_plugin_s_skill_may_share_its_name_with_another_line_s() {
    for harness in ["claude", "codex:0.171.0", "antigravity:1.5.30"] {
        let scratch = Scratch::new(&format!("plugin-skill-shared-{}", &harness[..5]));
        let dir = scratch.project(
            "notes",
            &format!("AGENT {harness}\nOS minimal\nSKILL ./lint\nPLUGIN ./tools\nPLUGIN ./more\n"),
        );
        skill(&dir.join("lint"));
        for name in ["tools", "more"] {
            let plugin = dir.join(name);
            claude_plugin(&plugin, Some(name));
            fs::remove_file(plugin.join(".mcp.json")).unwrap();
        }
        // The command `hello` of each, which only Claude Code has, shares its
        // name too.
        let output = scratch.ap(&dir, &["build"]);
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(0), "{harness}: {message}");
    }
}

// spec(PLUGIN under Claude Code): Under `AGENT claude`, a plugin's command or subagent may share its name with one from another plugin or from `SKILL`, because Claude Code shows each as `<plugin>:<name>`.
// spec(PLUGIN under Claude Code): Under `AGENT claude`, a plugin's MCP server may share its name with one from another plugin or from `MCP`, because Claude Code shows it as `plugin:<plugin>:<name>`.
#[test]
fn claude_code_shows_a_plugin_s_components_after_its_plugin() {
    let scratch = Scratch::new("plugin-claude-shared");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\n\
         SKILL ./hello\n\
         SKILL ./helper\n\
         PLUGIN ./tools\n\
         PLUGIN ./more\n\
         MCP ./servers\n\
         ENV NOTES_ROOT /notes\n\
         ENV NOTES_TOKEN tok\n",
    );
    skill(&dir.join("hello"));
    skill(&dir.join("helper"));
    for name in ["tools", "more"] {
        let plugin = dir.join(name);
        claude_plugin(&plugin, Some(name));
        fs::create_dir_all(plugin.join("agents")).unwrap();
        fs::write(
            plugin.join("agents/helper.md"),
            "---\nname: helper\ndescription: Helps.\n---\n\nHelp.\n",
        )
        .unwrap();
    }
    mcp_source(&dir.join("servers"), ".mcp.json", NOTES_MCP);
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    // A server from `MCP` that Claude Code shows by the name of a plugin's
    // is an error.
    mcp_source(
        &dir.join("servers"),
        ".mcp.json",
        &NOTES_MCP.replace("\"notes\"", "\"plugin:tools:notes\""),
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        "Agentfile:7: an MCP server named `plugin:tools:notes` comes from line 5 too\n"
    );
}

// spec(PLUGIN): Two plugins with the same name, from one `PLUGIN` instruction or several, are an error.
// spec(PLUGIN under Codex): Under `AGENT codex`, a plugin's MCP server sharing its name with one from another plugin or from `MCP` is an error, because Codex shows it by its name alone.
#[test]
fn two_components_shown_by_one_name_fail_and_so_do_two_plugins() {
    let scratch = Scratch::new("plugin-twice");
    // The skill `lint` comes from three lines, each by a name of its own.
    let dir = scratch.project(
        "notes",
        "AGENT codex:0.171.0\nOS minimal\n\
         SKILL ./lint\n\
         PLUGIN ./tools\n\
         PLUGIN ./more\n\
         MCP ./servers\n",
    );
    skill(&dir.join("lint"));
    agent_plugin(&dir.join("tools"), "tools");
    agent_plugin(&dir.join("more"), "more");
    mcp_source(&dir.join("servers"), "mcp.json", NOTES_PLUGINS_MCP);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        "Agentfile:5: an MCP server named `notes` comes from line 4 too\n\
         Agentfile:6: an MCP server named `notes` comes from line 4 too\n"
    );
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    // Two plugins with one name, whatever their components, fail too.
    scratch.write_agentfile(
        &dir,
        "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./one\nPLUGIN ./two\n",
    );
    agent_plugin(&dir.join("one"), "tools");
    agent_plugin(&dir.join("two"), "tools");
    rename_components(&dir.join("two"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(
        message.starts_with("Agentfile:4: a plugin named `tools`"),
        "{message}"
    );
    assert!(message.contains("line 3"), "{message}");

    // So do two from one line.
    scratch.write_agentfile(
        &dir,
        "AGENT claude\nOS minimal\nPLUGIN ./market tools tools\n",
    );
    marketplace(&dir.join("market"), "claude");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let twice = "Agentfile:3: a plugin named `tools` comes from line 3 too";
    assert!(message.contains(twice), "{message}");
}

// spec(PLUGIN under Codex): Under `AGENT codex`, a plugin's MCP server named `ap` fails the build in every tier, and the error names the server, its plugin, and its line, because `ap`'s own server has that name.
// spec(PLUGIN under Claude Code): Under `AGENT claude`, a plugin's MCP server named `ap` is installed, because Claude Code shows it as `plugin:<plugin>:ap`.
#[test]
fn a_plugin_s_mcp_server_named_ap_fails_only_under_codex() {
    let error = "Agentfile:3: the MCP server `ap` in the plugin `tools` has the name of \
                 `ap`'s own MCP server";
    for (tier, os) in TIERS {
        let scratch = Scratch::new(&format!("plugin-server-ap-{tier}"));
        let agentfile = format!("AGENT codex:0.171.0\n{os}\nPLUGIN ./tools\n");
        let dir = scratch.project("notes", &agentfile);
        agent_plugin(&dir.join("tools"), "tools");
        let file = dir.join("tools/mcp.json");
        let text = fs::read_to_string(&file).unwrap();
        fs::write(&file, text.replace("\"notes\"", "\"ap\"")).unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{os}");
        let message = stderr(&output);
        assert!(message.starts_with(error), "{os}: {message}");
        assert_eq!(message.lines().count(), 1, "{os}: {message}");
    }

    let scratch = Scratch::new("plugin-server-ap-claude");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nPLUGIN ./tools\n");
    claude_plugin(&dir.join("tools"), Some("tools"));
    let file = dir.join("tools/.mcp.json");
    let text = fs::read_to_string(&file).unwrap();
    fs::write(&file, text.replace("\"notes\"", "\"ap\"")).unwrap();
    scratch.build(&dir, &[]);
    let at = format!("{CLAUDE_PLUGINS}/1");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let servers = file_text(&found, ".mcp.json");
    assert!(servers.contains("\"ap\""), "{servers}");
}

const OPENCODE_PLUGINS: &str = "/usr/local/lib/ap/plugins";
const OPENCODE_FILES: &str = "/home/agent/.config/opencode";

/// Writes the Claude Code plugin `tools` at `dir`, as [`claude_plugin`] does,
/// with fields that OpenCode can't take: what a command allows and takes, a
/// `model` with no provider, and a subagent's color. It has a hook, an output
/// style, and a command in the manifest too.
fn rich_plugin(dir: &Path) {
    claude_plugin(dir, Some("tools"));
    let files = [
        (
            ".claude-plugin/plugin.json",
            r#"{"name": "tools", "commands": {
  "hello": {"source": "./commands/hello.md", "argumentHint": "[who]"},
  "about": {"content": "Say what `tools` does.", "description": "Says what it is.", "model": "anthropic/claude-haiku-5-5"}
}}"#,
        ),
        (
            "commands/hello.md",
            "---\ndescription: Says hello.\nargument-hint: <name>\nallowed-tools: Read, Bash(git:*)\nmodel: sonnet\ncontext:\n---\nSay hello to $ARGUMENTS on !`date`.\n",
        ),
        (
            "skills/lint/SKILL.md",
            "---\nname: lint\ndescription: Lints the code.\nallowed-tools: Read\nmodel: opus\ndisallowed-tools: Bash\nlicense: MIT\nauthor: us\n---\n\nRun the linter.\n",
        ),
        (
            "agents/review.md",
            "---\nname: reviewer\ndescription: Reviews.\nmodel: inherit\ncolor: blue\ntools: Read, Bash(git:*), KillShell, mcp__plugin_tools_notes__add, mcp__*\ndisallowedTools: Write, KillShell, mcp__plugin_other_notes__add\n---\nReview it.\n",
        ),
        (
            "agents/deep/look.md",
            "---\ndescription: Looks.\nmodel: openai/gpt-6#high\n---\nLook.\n",
        ),
        (
            "hooks/hooks.json",
            r#"{"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "true"}]}]}}"#,
        ),
        ("output-styles/terse.md", "Be terse.\n"),
        (
            ".mcp.json",
            r#"{"mcpServers": {
  "notes": {"command": "./server.sh", "args": ["${CLAUDE_PLUGIN_DATA}/notes", "${WHERE:-here}"], "env": {"ROOT": "${CLAUDE_PLUGIN_ROOT}"}},
  "docs": {"type": "http", "url": "https://mcp.example.com/mcp"},
  "old": {"type": "sse", "url": "https://old.example.com/sse"}
}}"#,
        ),
    ];
    for (file, text) in files {
        fs::create_dir_all(dir.join(file).parent().unwrap()).unwrap();
        fs::write(dir.join(file), text).unwrap();
    }
}

// In T2, real Claude Code gives a plugin's server the guest's value of a
// variable. This checks that `ap build` leaves the reference to it.
// spec(PLUGIN): `ap` writes each component's fields as its plugin sets them, such as a command's `model` and allowed tools, a skill's or subagent's `model`, and an MCP server's `env`.
// spec(PLUGIN): `MODEL`, `EFFORT`, `MODE`, `ENV`, and `SECRET` don't change them, and a `${VAR}` in a server still resolves as [MCP](#mcp) says.
#[test]
fn a_plugin_s_fields_are_written_as_it_sets_them_whatever_the_agent_s_are() {
    let scratch = Scratch::new("plugin-fields");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    rich_plugin(&dir.join("tools"));
    // One that Claude Code gets rendered, and one that Codex does too.
    let skill = "---\nname: fmt\ndescription: Formats.\nmodel: haiku\n---\n\nFormat.\n";
    let env = r#""env": {"LEVEL": "${LEVEL}", "MODEL": "small", "TOKEN": "${TOKEN}"}"#;
    let portable = dir.join("portable");
    agent_plugin(&portable, "portable");
    let native = dir.join("native");
    antigravity_plugin(&native, "native");
    for (plugin, name, file) in [
        (&portable, "portable", "mcp.json"),
        (&native, "native", "mcp_config.json"),
    ] {
        fs::rename(plugin.join("skills/lint"), plugin.join("skills/fmt")).unwrap();
        fs::write(plugin.join("skills/fmt/SKILL.md"), skill).unwrap();
        let servers = fs::read_to_string(plugin.join(file)).unwrap();
        // Codex shows a server by its name alone, and starts only a bare
        // command or a file in the plugin.
        let servers = (servers.replace("\"command\":", &format!("{env}, \"command\":")))
            .replace("\"notes\"", &format!("\"{name}\""))
            .replace("\"/bin/sh\"", "\"sh\"");
        fs::write(plugin.join(file), servers).unwrap();
    }
    let subagent = "---\nname: reviewer\ndescription: Reviews.\nmodel: pro\n---\n\nReview.\n";
    fs::write(native.join("agents/review.md"), subagent).unwrap();

    let own = "MODEL opus\nEFFORT low\nMODE ask\nNETWORK +\nENV LEVEL 7\nENV MODEL large\n\
               SECRET TOKEN @api.example.com\n";
    let plugins = ["tools", "portable", "native"];
    for (harness, servers) in [("claude", ".mcp.json"), ("codex:0.171.0", "mcp.json")] {
        let built = |lines: &str| {
            let lines = plugins.map(|name| format!("PLUGIN ./{name}\n")).concat() + lines;
            let agentfile = format!("AGENT {harness}\nOS minimal\n{lines}");
            scratch.write_agentfile(&dir, &agentfile);
            scratch.build(&dir, &[]);
            [1, 2, 3].map(|index| {
                let name = plugins[index - 1];
                let at = match harness {
                    "claude" => format!("{CLAUDE_PLUGINS}/{index}"),
                    _ => format!("{CODEX_PLUGINS}/{name}/local"),
                };
                plugin_files(&scratch, "notes", &format!("PLUGIN ./{name}"), &at)
            })
        };
        let found = built("");
        assert_eq!(built(own), found, "{harness}");

        let [tools, portable, native] = &found;
        let mut whole = vec![(tools, "tools", "skills/lint/SKILL.md")];
        if harness == "claude" {
            whole.extend([
                (tools, "tools", "commands/hello.md"),
                (tools, "tools", "agents/review.md"),
                (tools, "tools", "agents/deep/look.md"),
                (tools, "tools", ".mcp.json"),
            ]);
            let agent = file_text(native, "agents/review.md");
            assert!(agent.contains("\nmodel: pro\n"), "{agent}");
        }
        for (files, plugin, path) in whole {
            let source = fs::read_to_string(dir.join(plugin).join(path)).unwrap();
            assert_eq!(file_text(files, path), source, "{harness}: {path}");
        }
        for (files, name) in [(portable, "portable"), (native, "native")] {
            assert_eq!(file_text(files, "skills/fmt/SKILL.md"), skill, "{harness}");
            let server = json_server(&file_text(files, servers), &["mcpServers"], name);
            let written = server.get("env").unwrap_or_else(|| panic!("{server:?}"));
            let set = extensions::json::parse(&format!("{{{env}}}")).unwrap();
            assert_eq!(Some(written), set.get("env"), "{harness}");
        }
    }
}

// spec(PLUGIN under OpenCode): OpenCode has no format for a plugin of the components that [PLUGIN](#plugin) names, so for OpenCode, each component is written where OpenCode reads that kind of file.
// spec(PLUGIN under OpenCode): Under OpenCode, a plugin keeps its other files in a directory of its own, and its MCP servers get its directory in the guest in place of `${CLAUDE_PLUGIN_ROOT}` and `${PLUGIN_ROOT}`, and a data directory of its own, `~/.local/share/ap/plugins/<plugin>`, in place of `${CLAUDE_PLUGIN_DATA}` and `${PLUGIN_DATA}`.
// spec(PLUGIN under OpenCode): `ap build` makes that directory, empty, in the image, as it does for `MCP`.
// spec(PLUGIN under OpenCode): Under OpenCode, every hook is a component with no equivalent, because OpenCode runs no hooks of this kind.
// spec(PLUGIN under OpenCode): Under OpenCode, a field that OpenCode can't take, such as a `model` with no provider, or the tools that a command allows, gets a build warning that names the component's file and the field, and is left out.
// spec(PLUGIN under OpenCode): Under OpenCode, `ap` keeps a command's `description` and `model`, and a subagent's `description`, `model`, `tools`, and `disallowedTools`.
// spec(PLUGIN under OpenCode): A `model` of `inherit` gets no warning, because OpenCode gives a command or a subagent with no `model` the conversation's.
// spec(PLUGIN under OpenCode): A skill's folder is installed as it is, and each field of its `SKILL.md` that Claude Code acts on and OpenCode ignores, such as the tools that it allows, gets a build warning.
// spec(PLUGIN under OpenCode): In either field, `mcp__*` and a tool of another plugin's MCP server get one too, and are left out, because `ap` can't tell which tools OpenCode has for them.
// spec(PLUGIN under OpenCode): OpenCode runs each shell command in a plugin's command, `!` and then text in backticks, without asking in any mode, so with `read`, `ask`, and `edit`, such a command gets a build warning.
// spec(PLUGIN under OpenCode): A tool in `tools` that OpenCode doesn't have gets a build warning, and is left out.
// spec(PLUGIN): A component with no equivalent in that harness, such as a command or a subagent for Codex, or a hook on an event the harness never fires, produces a build warning that names it.
// spec(Build): `ap build --strict` turns warnings into errors.
#[test]
fn a_plugin_s_components_go_where_opencode_reads_them() {
    let scratch = Scratch::new("plugin-to-opencode");
    let dir = scratch.project(
        "notes",
        "AGENT opencode:2.5.1\nOS minimal\nPLUGIN ./tools\nPLUGIN ./more\nMODE ask\nNETWORK +\n",
    );
    rich_plugin(&dir.join("tools"));
    agent_plugin(&dir.join("more"), "more");
    fs::remove_dir_all(dir.join("more/skills")).unwrap();
    let servers = r#"{"$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json", "mcpServers": {
  "below": {"type": "stdio", "command": "./server.sh"},
  "kept": {"type": "stdio", "command": "cat", "args": ["${PLUGIN_ROOT}/a"], "cwd": "${PLUGIN_DATA}/cache/../index/"}
}}"#;
    fs::write(dir.join("more/mcp.json"), servers).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    let mut warnings: Vec<&str> = (message.lines())
        .map(|line| {
            line.strip_prefix("Agentfile:3: warning: ")
                .expect("another line")
        })
        .collect();
    warnings.sort_unstable();
    assert_eq!(
        warnings,
        [
            "OpenCode has no `sse` transport, so the MCP server `old` isn't registered",
            "OpenCode has no default for a variable, so the MCP server `notes` gets its `${VAR:-default}` as it is",
            "OpenCode ignores `allowed-tools` in the plugin `tools`'s `skills/lint/SKILL.md`",
            "OpenCode ignores `disallowed-tools` in the plugin `tools`'s `skills/lint/SKILL.md`",
            "OpenCode ignores `model` in the plugin `tools`'s `skills/lint/SKILL.md`",
            "OpenCode never fires `Stop`, so `ap` leaves out the plugin `tools`'s hooks on it",
            "OpenCode runs the shell commands in the plugin `tools`'s command `hello` without asking, whatever `MODE` says",
            "`ap` leaves out `KillShell` from `tools` in the plugin `tools`'s `agents/review.md`, because OpenCode has no such tool",
            "`ap` leaves out `allowed-tools` in the plugin `tools`'s `commands/hello.md`, because `ap` writes no such field for OpenCode",
            "`ap` leaves out `argumentHint` in the plugin `tools`'s `.claude-plugin/plugin.json`, because `ap` writes no such field for OpenCode",
            "`ap` leaves out `color` in the plugin `tools`'s `agents/review.md`, because `ap` writes no such field for OpenCode",
            "`ap` leaves out `mcp__*` from `tools` in the plugin `tools`'s `agents/review.md`, because `ap` can't tell which tools OpenCode has for it",
            "`ap` leaves out `mcp__plugin_other_notes__add` from `disallowedTools` in the plugin `tools`'s `agents/review.md`, because `ap` can't tell which tools OpenCode has for it",
            "`ap` leaves out `model` in the plugin `tools`'s `commands/hello.md`, because it names no provider, as OpenCode's `<provider>/<model>` does",
            "`ap` leaves out the plugin `tools`'s output styles in `output-styles`, because `ap` renders none for OpenCode",
        ],
        "{message}"
    );
    let strict = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(strict.status.code(), Some(1));
    assert_eq!(stderr(&strict), message.replace(": warning: ", ": "));

    let label = "PLUGIN ./tools";
    let found = plugin_files(&scratch, "notes", label, OPENCODE_FILES);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            "agents/tools/deep:look.md",
            "agents/tools/reviewer.md",
            "commands/tools/about.md",
            "commands/tools/hello.md",
            "skills/tools/lint/SKILL.md",
        ]
    );
    for (path, expected) in [
        (
            "agents/tools/deep:look.md",
            "---\ndescription: \"Looks.\"\nmode: subagent\nmodel: \"openai/gpt-6#high\"\n---\nLook.\n",
        ),
        (
            "agents/tools/reviewer.md",
            "---\ndescription: \"Reviews.\"\nmode: subagent\n---\nReview it.\n",
        ),
        (
            "commands/tools/about.md",
            "---\ndescription: \"Says what it is.\"\nmodel: \"anthropic/claude-haiku-5-5\"\n---\nSay what `tools` does.",
        ),
        (
            "commands/tools/hello.md",
            "---\ndescription: \"Says hello.\"\n---\nSay hello to $ARGUMENTS on !`date`.\n",
        ),
    ] {
        assert_eq!(file_text(&found, path), expected, "{path}");
    }
    let root = format!("{OPENCODE_PLUGINS}/tools");
    let kept = plugin_files(&scratch, "notes", label, &root);
    assert_eq!(
        kept["server.sh"],
        common::erofs::Entry::File(0o755, b"#!/bin/sh\nexec cat\n".to_vec())
    );

    let data = "/home/agent/.local/share/ap/plugins/tools";
    let file = configured(&scratch, "notes", OPENCODE_MCP).expect("no configuration");
    let server = |name: &str| {
        let server = json_server(&file, &["mcp", "servers"], name);
        extensions::json::text(&server, extensions::json::Layout::Compact)
    };
    assert_eq!(
        server("notes"),
        format!(
            r#"{{"type":"local","command":["{root}/server.sh","{data}/notes","${{WHERE:-here}}"],"environment":{{"ROOT":"{root}"}},"codemode":false}}"#
        )
    );
    let more =
        [OPENCODE_PLUGINS, "/home/agent/.local/share/ap/plugins"].map(|it| format!("{it}/more"));
    let [more, more_data] = &more;
    assert_eq!(
        server("below"),
        format!(
            r#"{{"type":"local","command":["{more}/server.sh"],"cwd":"{more}","codemode":false}}"#
        )
    );
    assert_eq!(
        server("kept"),
        format!(
            r#"{{"type":"local","command":["cat","{more}/a"],"cwd":"{more_data}/index","codemode":false}}"#
        )
    );
    assert!(server("docs").contains("https://mcp.example.com/mcp"));
    assert!(!file.contains("\"old\""), "{file}");
    let image = layer_image(&scratch, "notes", "harness configuration");
    let (found, owners) = common::erofs::read_image(&image);
    let made: Vec<&String> = (found.keys())
        .filter(|path| path.starts_with("/home/agent/.local/share/ap/plugins/"))
        .collect();
    assert_eq!(made, [more_data, &format!("{more_data}/index"), data]);
    let agent = (guest::agent::ID as u16, guest::agent::ID as u16);
    assert!(made.iter().all(|path| owners[*path] == agent), "{owners:?}");

    // With these, OpenCode asks before no shell command at all.
    for mode in ["auto", "full"] {
        let agentfile = format!("AGENT opencode:2.5.1\nOS minimal\nPLUGIN ./tools\nMODE {mode}\n");
        scratch.write_agentfile(&dir, &agentfile);
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert!(!stderr(&output).contains("whatever `MODE` says"), "{mode}");
    }
}

// spec(PLUGIN under OpenCode): Under `AGENT opencode`, a plugin's skill can't share its name with another skill, because OpenCode shows a skill by its name alone.
// spec(PLUGIN under OpenCode): A command shows as `/<plugin>/<name>`, and a subagent as `<plugin>/<name>`, so each may share its name with one from another plugin.
// spec(PLUGIN under OpenCode): Under `AGENT opencode`, a `SKILL` with the name of a plugin that has skills is an error, because its folder would hide that plugin's skills from OpenCode.
// spec(PLUGIN under OpenCode): Under `AGENT opencode`, a plugin's MCP server sharing its name with one from another plugin or from `MCP` is an error, because OpenCode shows it by its name alone.
#[test]
fn opencode_shows_a_plugin_s_skill_and_server_by_their_names_alone() {
    let scratch = Scratch::new("plugin-names-opencode");
    let dir = scratch.project(
        "notes",
        "AGENT opencode:2.5.1\nOS minimal\n\
         PLUGIN ./tools\n\
         PLUGIN ./tidy\n",
    );
    for name in ["tools", "tidy"] {
        claude_plugin(&dir.join(name), Some(name));
        fs::create_dir_all(dir.join(name).join("agents")).unwrap();
        fs::write(dir.join(name).join("agents/look.md"), "Look.\n").unwrap();
    }
    // The two still have a command and a subagent of one name.
    rename_components(&dir.join("tidy"));
    fs::rename(
        dir.join("tidy/commands/bye.md"),
        dir.join("tidy/commands/hello.md"),
    )
    .unwrap();
    scratch.build(&dir, &[]);

    scratch.write_agentfile(
        &dir,
        "AGENT opencode:2.5.1\nOS minimal\n\
         MCP ./servers\n\
         SKILL ./skills/tidy\n\
         SKILL ./lint\n\
         PLUGIN ./tools\n\
         PLUGIN ./more\n\
         PLUGIN ./tidy\n\
         PLUGIN ./empty\n\
         SKILL ./skills/empty\n",
    );
    mcp_source(&dir.join("servers"), "mcp.json", NOTES_PLUGINS_MCP);
    for source in ["lint", "skills/tidy", "skills/empty"] {
        skill(&dir.join(source));
    }
    claude_plugin(&dir.join("more"), Some("more"));
    fs::remove_dir_all(dir.join("more/skills")).unwrap();
    // It has no skills for the skill `empty` to hide.
    fs::create_dir_all(dir.join("empty/commands")).unwrap();
    fs::write(dir.join("empty/commands/hello.md"), "Hello.\n").unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(
        message.lines().collect::<Vec<_>>(),
        [
            "Agentfile:4: the skill `tidy` has the name of the plugin on line 8, so OpenCode would find none of that plugin's skills",
            "Agentfile:6: a skill named `lint` comes from line 5 too",
            "Agentfile:6: an MCP server named `notes` comes from line 3 too",
            "Agentfile:7: an MCP server named `notes` comes from line 3 too",
        ]
    );
}

// spec(PLUGIN under OpenCode): Under `AGENT opencode`, a plugin's MCP server named `ap` fails the build in every tier, and the error names the server, its plugin, and its line, because `ap`'s own server has that name.
#[test]
fn a_plugin_s_mcp_server_named_ap_fails_under_opencode() {
    for (tier, os) in TIERS {
        let scratch = Scratch::new(&format!("plugin-server-ap-opencode-{tier}"));
        let agentfile = format!("AGENT opencode:2.5.1\n{os}\nPLUGIN ./tools\n");
        let dir = scratch.project("notes", &agentfile);
        agent_plugin(&dir.join("tools"), "tools");
        let file = dir.join("tools/mcp.json");
        let text = fs::read_to_string(&file).unwrap();
        fs::write(&file, text.replace("\"notes\"", "\"ap\"")).unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{os}");
        let message = stderr(&output);
        let error = "Agentfile:3: the MCP server `ap` in the plugin `tools` has the name of \
                     `ap`'s own MCP server";
        assert!(message.starts_with(error), "{os}: {message}");
        assert_eq!(message.lines().count(), 1, "{os}: {message}");
    }
}

// spec(PLUGIN under OpenCode): A plugin whose folder OpenCode wouldn't read, such as one named `.tools` or `node_modules`, is an error that names it.
// spec(PLUGIN under OpenCode): A command or a subagent whose name can't be a file's, such as one with a `/`, gets a build warning that names it, and is left out.
#[test]
fn a_name_that_opencode_can_t_have_in_a_path_is_never_one() {
    let scratch = Scratch::new("plugin-paths-opencode");
    let dir = scratch.project(
        "notes",
        "AGENT opencode:2.5.1\nOS minimal\nPLUGIN ./tools\n",
    );
    let tools = dir.join("tools");
    for name in [".tools", "node_modules", "venv"] {
        claude_plugin(&tools, Some(name));
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{name}");
        let message = stderr(&output);
        assert!(message.starts_with("Agentfile:3: "), "{message}");
        assert!(
            message.contains(&format!("the plugin `{name}`")),
            "{message}"
        );
    }

    let manifest = r#"{"name": "tools", "commands": {"../../up": {"content": "Up."}, "on": {"content": "On."}}}"#;
    fs::write(tools.join(".claude-plugin/plugin.json"), manifest).unwrap();
    fs::create_dir_all(tools.join("agents")).unwrap();
    fs::write(tools.join("agents/a.md"), "---\nname: a/../b\n---\nGo.\n").unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    assert_eq!(
        message.lines().collect::<Vec<_>>(),
        [
            "Agentfile:3: warning: OpenCode names a command after its file, and the plugin `tools` has one named `../../up`, so `ap` leaves out its command `../../up`",
            "Agentfile:3: warning: OpenCode names a subagent after its file, and the plugin `tools` has one named `a/../b`, so `ap` leaves out its subagent `a/../b`",
        ]
    );
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", OPENCODE_FILES);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        ["commands/tools/on.md", "skills/tools/lint/SKILL.md"]
    );
}

/// A remote whose first commit holds what `fill` writes, beside
/// `README.md`. Its server serves it at `path`, where GitHub would serve
/// the repository `path`.
fn plugin_remote(scratch: &Scratch, path: &str, fill: impl FnOnce(&Path)) -> Remote {
    Remote::serve_at(scratch, path, Access::Public, |work| {
        fill(work);
        common::repo::run(work, &["add", "."]);
    })
}

/// Commits a submodule at `path` to `remote`, which a fetch could get, because
/// it is the repository itself.
fn add_submodule(remote: &mut Remote, path: &str) {
    let url = &remote.url;
    let module = format!("[submodule \"shared\"]\n\tpath = {path}\n\turl = {url}\n");
    fs::write(remote.work.join(".gitmodules"), module).unwrap();
    common::repo::run(&remote.work, &["add", ".gitmodules"]);
    let gitlink = format!("160000,{},{path}", remote.commits[0]);
    let args = ["update-index", "--add", "--cacheinfo", &gitlink];
    common::repo::run(&remote.work, &args);
    remote.advance("two, with a submodule\n");
}

/// Gives each file under `work` the mode that git keeps for it, so that a
/// local source has the modes that a remote one has.
fn plain_modes(work: &Path) {
    let mut chmod = Command::new("chmod");
    let status = chmod.args(["-R", "u=rwX,go=rX"]).arg(work).status();
    assert!(status.unwrap().success());
}

// spec(PLUGIN): `PLUGIN` installs a harness plugin.
// spec(PLUGIN): Without names, a source with no plugin manifest and no marketplace manifest is read as a Claude Code plugin, from Claude Code's default locations, and is named after its directory.
// spec(PLUGIN): At the root of a remote source, that is the repository's name.
// spec(Sources): `ap build` does not fetch a remote source's submodules, so what it installs has none of their files.
// spec(Sources): Every ref resolves to a commit at build time and is recorded in the lockfile.
// spec(Sources): `ap build` fetches a remote source, which is any form but a local path, with the `git` on your host.
// spec(Build): Builds reuse locked resolutions; `ap update` resolves them again and rebuilds the agent.
#[test]
fn a_remote_plugin_source_installs_the_plugin_at_the_locked_commit() {
    let scratch = Scratch::new("plugin-remote");
    let mut remote = plugin_remote(&scratch, "plugged/tidy", |work| claude_plugin(work, None));
    let url = remote.url.clone();
    add_submodule(&mut remote, "skills/shared");
    let label = format!("PLUGIN {url}");
    let dir = scratch.project("notes", &with_repo(&format!("{label}\n")));
    let out = scratch.build(&dir, &[]);
    assert!(
        layer_lines(&out).contains(&("built".to_string(), label.clone())),
        "{out}"
    );
    let locked = |commit: &str| [format!("SOURCE {url} HEAD refs/heads/main {commit}")];
    assert_eq!(source_lines(&dir), locked(remote.head()));
    let at = format!("{CLAUDE_PLUGINS}/1");
    let found = plugin_files(&scratch, "notes", &label, &at);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            ".claude-plugin/plugin.json",
            ".gitmodules",
            ".mcp.json",
            "README.md",
            "commands/hello.md",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
    // It has no manifest, so it gets one named after the repository.
    assert_eq!(
        file_text(&found, ".claude-plugin/plugin.json"),
        "{\n  \"name\": \"tidy\"\n}\n"
    );
    assert_eq!(
        found["server.sh"],
        common::erofs::Entry::File(0o755, b"#!/bin/sh\nexec cat\n".to_vec())
    );

    // A second build fetches nothing, though the remote moved.
    let locked_at = remote.head().to_string();
    let before = snapshot(&scratch.store());
    let moved = remote.advance("three\n");
    rebuild_hits(&scratch, &dir, &remote.server);
    assert_eq!(snapshot(&scratch.store()), before);
    assert_eq!(source_lines(&dir), locked(&locked_at));

    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(source_lines(&dir), locked(&moved));
    let found = plugin_files(&scratch, "notes", &label, &at);
    assert_eq!(file_text(&found, "README.md"), "three\n");
}

// spec(PLUGIN): `PLUGIN` installs a harness plugin.
// spec(Sources): A subdirectory that a remote source's commit doesn't have is an error that names it.
// spec(Sources): | Shorthand | `anthropics/skills/skills/algorithmic-art@main` | A GitHub repository (`owner/repo`), with an optional subdirectory and an optional `@ref` |
#[test]
fn a_remote_plugin_source_with_a_subdirectory_and_a_ref_installs_only_its_files() {
    let scratch = Scratch::new("plugin-remote-subdirectory");
    let mut remote = plugin_remote(&scratch, "plugged/many", |work| {
        claude_plugin(&work.join("external/tools"), Some("tools"));
        claude_plugin(&work.join("external/tidy"), None);
        rename_components(&work.join("external/tidy"));
    });
    // The tag names the first commit, and the branch moves past it.
    let first = remote.commits[0].clone();
    common::repo::run(&remote.bare, &["tag", "v1", &first]);
    let script = "#!/bin/sh\nexec tee\n";
    fs::write(remote.work.join("external/tools/server.sh"), script).unwrap();
    common::repo::run(&remote.work, &["add", "."]);
    let main = remote.advance("three\n");
    let via = PathBuf::from(common::git_server::Proxy::start(remote.server.port).url());
    let tools = "PLUGIN plugged/many/external/tools@v1";
    let tidy = "PLUGIN https://github.com/plugged/many/tree/main/external/tidy";
    let dir = scratch.project("notes", &with_repo(&format!("{tools}\n{tidy}\n")));
    let output = scratch.ap_with(&dir, &["build"], &[("https_proxy", &via)]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let github = "https://github.com/plugged/many";
    assert_eq!(
        source_lines(&dir),
        [
            format!("SOURCE {github} v1 refs/tags/v1 {first}"),
            format!("SOURCE {github} main refs/heads/main {main}"),
        ]
    );
    let found = plugin_files(&scratch, "notes", tools, &format!("{CLAUDE_PLUGINS}/1"));
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            ".claude-plugin/plugin.json",
            ".mcp.json",
            "commands/hello.md",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
    assert_eq!(file_text(&found, "server.sh"), "#!/bin/sh\nexec cat\n");
    // With no manifest, it is named after its directory.
    let found = plugin_files(&scratch, "notes", tidy, &format!("{CLAUDE_PLUGINS}/2"));
    assert_eq!(
        file_text(&found, ".claude-plugin/plugin.json"),
        "{\n  \"name\": \"tidy\"\n}\n"
    );

    scratch.write_agentfile(&dir, &with_repo("PLUGIN plugged/many/external/gone@main\n"));
    let output = scratch.ap_with(&dir, &["build"], &[("https_proxy", &via)]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        format!("Agentfile:3: {github}: {main} has no directory `external/gone`\n")
    );
}

/// The same plugin from a local and a remote source is the same layer, byte
/// for byte, under every harness, whether `ap` installs it as it is or
/// renders it.
// spec(PLUGIN): `ap` renders a plugin's skills, commands, subagents, hooks, and MCP servers for the harness version in the lockfile, as a plugin in the harness's own format.
#[test]
fn a_remote_plugin_is_rendered_as_a_local_one_is() {
    let scratch = Scratch::new("plugin-remote-rendered");
    let fill = |work: &Path| {
        rich_plugin(work);
        fs::write(work.join("README.md"), "two\n").unwrap();
        // Antigravity's rendering edits each `SKILL.md`, and Codex's reads
        // the skill inside a skill, because of the hook.
        let text = "---\nname: lint\ndescription: Lints.\n---\nRun ${CLAUDE_PLUGIN_ROOT}/a.sh.\n";
        fs::write(work.join("skills/lint/SKILL.md"), text).unwrap();
        skill(&work.join("skills/lint/inner"));
        symlink("../../server.sh", work.join("skills/lint/run")).unwrap();
        plain_modes(work);
    };
    let remote = plugin_remote(&scratch, "plugged/tools", fill);
    let line = format!("PLUGIN {}", remote.url);
    for agent in [
        "claude:2.1.3",
        "codex:0.171.0",
        "antigravity:1.5.30",
        "opencode:2.5.1",
    ] {
        let name = agent.split(':').next().unwrap();
        let mut layers = Vec::new();
        let mut warned = Vec::new();
        for (kind, plugin) in [("local", "PLUGIN ./tools"), ("remote", line.as_str())] {
            let name = format!("{name}-{kind}");
            let dir = scratch.project(&name, &format!("AGENT {agent}\nOS minimal\n{plugin}\n"));
            fill(&dir.join("tools"));
            let output = scratch.ap(&dir, &["build"]);
            assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
            warned.push(stderr(&output));
            let image = layer_image(&scratch, &name, plugin);
            layers.push(common::erofs::read_image(&image));
        }
        assert!(!layers[0].0.is_empty());
        assert_eq!(layers[0], layers[1], "{agent}");
        assert_eq!(warned[0], warned[1], "{agent}");
    }
}

// spec(PLUGIN): With `<name>` arguments, `<source>` must be a marketplace, and the names select the plugins to install.
// spec(PLUGIN): A source that is only a marketplace is an error that lists its plugins.
#[test]
fn names_select_plugins_from_a_remote_marketplace() {
    let scratch = Scratch::new("plugin-remote-marketplace");
    let remote = plugin_remote(&scratch, "plugged/market", |work| {
        marketplace(work, "claude");
        // An entry can name a directory that is a symlink out of the
        // repository, which `ap` doesn't follow.
        let manifest = work.join(".claude-plugin/marketplace.json");
        let text = fs::read_to_string(&manifest).unwrap();
        let linked = "\"plugins\": [{\"name\": \"linked\", \"source\": \"./plugins/linked\"}, ";
        fs::write(&manifest, text.replace("\"plugins\": [", linked)).unwrap();
        symlink("/etc", work.join("plugins/linked")).unwrap();
    });
    let url = &remote.url;
    let label = format!("PLUGIN {url} tidy tools");
    let dir = scratch.project("notes", &with_repo(&format!("{label}\n")));
    scratch.build(&dir, &[]);
    assert_eq!(
        source_lines(&dir),
        [format!(
            "SOURCE {url} HEAD refs/heads/main {}",
            remote.head()
        )]
    );
    for (index, name) in [(1, "tidy"), (2, "tools")] {
        let at = format!("{CLAUDE_PLUGINS}/{index}");
        let found = plugin_files(&scratch, "notes", &label, &at);
        assert_eq!(
            file_text(&found, ".claude-plugin/plugin.json"),
            format!("{{\"name\": \"{name}\"}}\n")
        );
        assert!(!found.contains_key("README.md"), "{found:?}");
    }
    rebuild_hits(&scratch, &dir, &remote.server);

    let lines = ["", " nope", " remote", " linked"].map(|names| format!("PLUGIN {url}{names}\n"));
    scratch.write_agentfile(&dir, &with_repo(&lines.concat()));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let all = "it lists `linked`, `tools`, `tidy`, `remote`, `both`";
    let expected = [
        format!(
            "this is a marketplace, not a plugin, so name the plugins to install from it, and {all}"
        ),
        format!("the marketplace has no plugin named `nope`, and {all}"),
        "the source of the plugin `remote` is of the kind `npm`, and `ap` builds a marketplace's \
         plugin only from a directory in it or a git repository"
            .to_string(),
        "the plugin `linked` is at `./plugins/linked`, which isn't a directory in it".to_string(),
    ];
    let expected: String = (expected.iter().zip(3..))
        .map(|(why, line)| format!("Agentfile:{line}: {url}: {}: {why}\n", remote.head()))
        .collect();
    assert_eq!(stderr(&output), expected);
}

/// Writes a marketplace's manifest in `format`, `claude` or `codex`, at
/// `dir`, with `entries`, each a JSON object.
fn listing(dir: &Path, format: &str, entries: &[String]) {
    let file = dir.join(match format {
        "claude" => ".claude-plugin/marketplace.json",
        _ => ".agents/plugins/marketplace.json",
    });
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let entries = entries.join(", ");
    let text = format!("{{\"name\": \"m\", \"plugins\": [{entries}]}}\n");
    fs::write(file, text).unwrap();
}

/// The entry that names the plugin `name`, whose source is the JSON object
/// `source`.
fn entry_from(name: &str, source: &str) -> String {
    format!("{{\"name\": \"{name}\", \"source\": {source}}}")
}

/// Each kind of git source that Claude Code's and Codex's marketplaces have
/// installs the same plugin, at the commit that its `sha`, its `ref`, or the
/// default branch names.
// spec(PLUGIN): A marketplace's entry can name a plugin in another git repository.
// spec(PLUGIN): `ap build` fetches that repository as it fetches a remote source, and the lockfile records its commit.
// spec(PLUGIN): | `github` | `repo` | `ref`, `sha` |
// spec(PLUGIN): | `url` | `url` | `path`, `ref`, `sha` |
// spec(PLUGIN): | `git-subdir` | `url`, `path` | `ref`, `sha` |
// spec(PLUGIN): A `sha` counts before a `ref`, and without either it is the default branch.
// spec(PLUGIN): `path` is the plugin's directory in the repository.
// spec(PLUGIN): `repo` is `owner/repo` on GitHub.
#[test]
fn a_marketplace_s_plugin_can_be_in_another_repository() {
    for (format, agent) in [("claude", "claude:2.1.3"), ("codex", "codex:0.171.0")] {
        let scratch = Scratch::new(&format!("plugin-elsewhere-{format}"));
        let fill = |dir: &Path| match format {
            "claude" => claude_plugin(dir, Some("tools")),
            _ => agent_plugin(dir, "tools"),
        };
        let remote = plugin_remote(&scratch, "plugged/many", |work| {
            fill(work);
            fill(&work.join("external/tools"));
            fs::write(work.join("external/tools/inside"), "").unwrap();
        });
        let (first, main) = (remote.commits[0].clone(), remote.head().to_string());
        common::repo::run(&remote.bare, &["tag", "v1", &first]);
        let via = PathBuf::from(common::git_server::Proxy::start(remote.server.port).url());
        let (url, github) = (&remote.url, "https://github.com/plugged/many");
        let head = format!("HEAD refs/heads/main {main}");
        let v1 = format!("v1 refs/tags/v1 {first}");
        let sha = format!("{first} - {first}");
        let git = |kind: &str, rest: String| format!("{{\"source\": \"{kind}\", {rest}}}");
        let path = "\"path\": \"external/tools\"";
        let mut cases = vec![
            (git("url", format!("\"url\": \"{url}\"")), url, &head, false),
            (
                git(
                    "url",
                    format!("\"url\": \"{url}\", {path}, \"ref\": \"v1\""),
                ),
                url,
                &v1,
                true,
            ),
            (
                git("git-subdir", format!("\"url\": \"{url}\", {path}")),
                url,
                &head,
                true,
            ),
        ];
        let github = github.to_string();
        let shorthand = "\"url\": \"plugged/many\", \"path\": \"./external/tools/\"";
        let shorthand = format!("{shorthand}, \"ref\": \"main\", \"sha\": \"{first}\"");
        cases.push((git("git-subdir", shorthand), &github, &sha, true));
        if format == "claude" {
            let repo = "\"repo\": \"plugged/many\", \"ref\": \"v1\"".to_string();
            cases.push((git("github", repo), &github, &v1, false));
        }
        for (number, (source, repository, locked, below)) in cases.into_iter().enumerate() {
            let name = format!("notes-{number}");
            let label = "PLUGIN ./market tools";
            let dir = scratch.project(&name, &format!("AGENT {agent}\nOS minimal\n{label}\n"));
            listing(
                &dir.join("market"),
                format,
                &[entry_from("tools", &source), entry_from("other", "\"./x\"")],
            );
            let output = scratch.ap_with(&dir, &["build"], &[("https_proxy", &via)]);
            assert_eq!(
                output.status.code(),
                Some(0),
                "{source}: {}",
                stderr(&output)
            );
            assert_eq!(
                source_lines(&dir),
                [format!("SOURCE {repository} {locked}")],
                "{source}"
            );
            let at = match format {
                "claude" => format!("{CLAUDE_PLUGINS}/1"),
                _ => format!("{CODEX_PLUGINS}/tools/local"),
            };
            let found = plugin_files(&scratch, &name, label, &at);
            assert!(found.contains_key("skills/lint/SKILL.md"), "{source}");
            assert_eq!(found.contains_key("inside"), below, "{source}");
            assert_eq!(found.contains_key("README.md"), !below, "{source}");
            rebuild_hits(&scratch, &dir, &remote.server);
        }
    }
}

/// The marketplace is in one repository, and lists a plugin in it and one in
/// another. The lockfile keeps both at their commits, even when the download
/// cache is gone, until `ap update`.
// spec(PLUGIN): `ap build` fetches that repository as it fetches a remote source, and the lockfile records its commit.
// spec(PLUGIN): A plugin there with no manifest is named after its entry.
// spec(PLUGIN): An error in a plugin there names that repository.
// spec(Build): Builds reuse locked resolutions; `ap update` resolves them again and rebuilds the agent.
#[test]
fn a_remote_marketplace_s_plugin_in_another_repository_stays_at_its_locked_commit() {
    let scratch = Scratch::new("plugin-elsewhere-remote");
    let mut other = plugin_remote(&scratch, "plugged/other", |work| {
        claude_plugin(&work.join("deep/x"), None);
        rename_components(&work.join("deep/x"));
    });
    let source = |path: &str| {
        let url = &other.url;
        format!("{{\"source\": \"git-subdir\", \"url\": \"{url}\", \"path\": \"{path}\"}}")
    };
    let entries = [
        entry_from("tools", "\"./plugins/tools\""),
        entry_from("tidy", &source("deep/x")),
        entry_from("gone", &source("deep/gone")),
    ];
    let market = plugin_remote(&scratch, "plugged/market", |work| {
        listing(work, "claude", &entries);
        claude_plugin(&work.join("plugins/tools"), Some("tools"));
    });
    let label = format!("PLUGIN {} tools tidy", market.url);
    let dir = scratch.project("notes", &with_repo(&format!("{label}\n")));
    scratch.build(&dir, &[]);
    let locked = |other_at: &str| {
        [(&market.url, market.head()), (&other.url, other_at)]
            .map(|(url, commit)| format!("SOURCE {url} HEAD refs/heads/main {commit}"))
    };
    let first = other.head().to_string();
    let before = locked(&first);
    assert_eq!(source_lines(&dir), before);
    let found = plugin_files(&scratch, "notes", &label, &format!("{CLAUDE_PLUGINS}/2"));
    assert_eq!(
        file_text(&found, ".claude-plugin/plugin.json"),
        "{\n  \"name\": \"tidy\"\n}\n"
    );
    assert!(found.contains_key("skills/sweep/SKILL.md"), "{found:?}");
    rebuild_hits(&scratch, &dir, &market.server);
    rebuild_hits(&scratch, &dir, &other.server);

    let agent = scratch.agent("notes");
    fs::remove_dir_all(scratch.home.join(".cache/ap/git")).unwrap();
    let url = other.url.clone();
    let moved = {
        fs::write(other.work.join("deep/x/new"), "").unwrap();
        common::repo::run(&other.work, &["add", "."]);
        other.advance("three\n")
    };
    let out = scratch.build(&dir, &[]);
    assert!(
        layer_lines(&out).iter().all(|(status, _)| status == "hit"),
        "{out}"
    );
    assert_eq!(source_lines(&dir), before);
    assert_eq!(scratch.agent("notes").layers, agent.layers);

    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        source_lines(&dir)[1],
        format!("SOURCE {url} HEAD refs/heads/main {moved}")
    );
    let found = plugin_files(&scratch, "notes", &label, &format!("{CLAUDE_PLUGINS}/2"));
    assert!(found.contains_key("new"), "{found:?}");

    scratch.write_agentfile(&dir, &with_repo(&format!("PLUGIN {} gone\n", market.url)));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        format!("Agentfile:3: {url}: {moved} has no directory `deep/gone`\n")
    );
}

/// Your approval of your git credentials for a marketplace's repository
/// covers no other repository that its entries name.
// spec(PLUGIN): Your git credentials for that repository are a [grant](#grants) of its own, which the grant for the marketplace doesn't cover.
// spec(Sources): The lockfile records it, so a later build asks before it fetches.
#[test]
fn a_private_repository_that_an_entry_names_asks_for_your_credentials_too() {
    let scratch = Scratch::new("plugin-elsewhere-private");
    plugin_remote(&scratch, "plugged/hidden", |work| {
        claude_plugin(work, Some("tools"));
    });
    // One server, which serves both only with credentials.
    let served = scratch.root.join("served");
    let private = git_server(&served, Access::Password(SIGNED_IN));
    let (url, hidden) = (private.url("plugged/market"), private.url("plugged/hidden"));
    let source = format!("{{\"source\": \"url\", \"url\": \"{hidden}\"}}");
    plugin_remote(&scratch, "plugged/market", |work| {
        listing(work, "claude", &[entry_from("tools", &source)]);
    });
    let marker = credential_helper(&scratch);
    let dir = scratch.project("notes", &with_repo(&format!("PLUGIN {url} tools\n")));
    let grant = |url: &str| format!("CREDENTIALS {url}\n");

    let asks = |also: &str, url: &str| {
        let output = scratch.ap_granting(&dir, &["build"], &[], also);
        assert_eq!(output.status.code(), Some(1));
        let message = stderr(&output);
        assert!(
            message.contains(&format!("\n  {}", grant(url))),
            "{message}"
        );
        assert!(source_lines(&dir).is_empty());
    };
    asks("", &url);
    assert!(!marker.exists(), "a credential helper ran");
    let before = private.authorizations().len();
    asks(&grant(&url), &hidden);
    let sent = private.authorizations().split_off(before);
    assert_eq!(
        sent.last(),
        Some(&None),
        "the credentials reached {hidden}: {sent:?}"
    );

    let both = grant(&url) + &grant(&hidden);
    let output = scratch.ap_granting(&dir, &["build"], &[], &both);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let locked = source_lines(&dir);
    assert_eq!(locked.len(), 2, "{locked:?}");
    assert!(
        locked.iter().all(|line| line.ends_with(" credentials")),
        "{locked:?}"
    );
    let _ = fs::remove_file(&marker);
    rebuild_hits(&scratch, &dir, &private);

    // On another machine, with the same lockfile, the build asks before it
    // runs `git`, as soon as it knows the repository.
    fs::remove_dir_all(scratch.home.join(".cache/ap/git")).unwrap();
    fs::remove_dir_all(scratch.store().join("approvals")).unwrap();
    let before = private.authorizations().len();
    let output = scratch.ap_granting(&dir, &["build"], &[], &grant(&url));
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(
        message.contains(&format!("\n  {}", grant(&hidden))),
        "{message}"
    );
    // `git` asks for the marketplace without them, and then with them. A
    // request for the other repository would be the last one, without them.
    let sent = private.authorizations().split_off(before);
    assert!(
        matches!(sent.last(), Some(Some(_))),
        "{hidden} was asked first: {sent:?}"
    );
    assert_eq!(source_lines(&dir), locked);
}

/// Claude Code gives a plugin the components that its entry sets, and the
/// plugin that `ap` installs has them in its manifest, in every harness's
/// rendering.
// spec(PLUGIN): The keys `commands`, `agents`, `skills`, `hooks`, `outputStyles`, and `themes` of a Claude Code marketplace's entry add to its plugin's components, as Claude Code reads them.
// spec(PLUGIN): The hooks on an event in the entry replace the plugin's own on that event.
// spec(PLUGIN): When the plugin has no `.claude-plugin/plugin.json`, the entry is its manifest, so its hooks replace all of the plugin's own, and its `mcpServers`, `lspServers`, `userConfig`, and `channels` count too.
#[test]
fn a_marketplace_entry_s_components_are_its_plugin_s() {
    let scratch = Scratch::new("plugin-entry");
    let entry = "{\"name\": \"tidy\", \"source\": \"./plugins/tidy\", \"version\": \"1.2.0\", \
                 \"strict\": false, \"commands\": [\"./extra/deploy.md\"], \
                 \"skills\": \"./extra/skills\", \"agents\": \"./extra/judge.md\", \
                 \"hooks\": {\"Stop\": [{\"hooks\": [{\"type\": \"command\", \
                 \"command\": \"entry\"}]}]}, \
                 \"mcpServers\": {\"entry\": {\"command\": \"./server.sh\"}}, \
                 \"lspServers\": {\"rust\": {\"command\": \"rust-analyzer\", \
                 \"extensionToLanguage\": {\".rs\": \"rust\"}}}, \
                 \"userConfig\": {\"team\": {\"type\": \"string\"}}, \
                 \"channels\": [{\"server\": \"entry\"}]}";
    let fill = |market: &Path| {
        let tidy = market.join("plugins/tidy");
        listing(market, "claude", &[entry.to_string()]);
        claude_plugin(&tidy, None);
        plugin_hooks(&tidy, &["Stop", "SessionStart"]);
        skill(&tidy.join("extra/skills/polish"));
        fs::write(tidy.join("extra/deploy.md"), "Deploy.\n").unwrap();
        let judge = "---\nname: judge\ndescription: Judges.\n---\nJudge.\n";
        fs::write(tidy.join("extra/judge.md"), judge).unwrap();
    };
    let label = "PLUGIN ./market tidy";
    let dir = scratch.project("notes", &with_repo(&format!("{label}\n")));
    fill(&dir.join("market"));
    scratch.build(&dir, &[]);
    let found = plugin_files(&scratch, "notes", label, &format!("{CLAUDE_PLUGINS}/1"));
    let manifest = file_text(&found, ".claude-plugin/plugin.json");
    let value = extensions::json::object(manifest.as_bytes(), 1 << 20).unwrap();
    let text = |key: &str| {
        let value = value
            .get(key)
            .unwrap_or_else(|| panic!("{key}: {manifest}"));
        extensions::json::text(value, extensions::json::Layout::Compact)
    };
    assert_eq!(text("name"), "\"tidy\"");
    assert_eq!(text("version"), "\"1.2.0\"");
    assert_eq!(text("commands"), "[\"./commands\",\"./extra/deploy.md\"]");
    assert_eq!(text("agents"), "[\"./extra/judge.md\"]");
    assert_eq!(text("skills"), "[\"./extra/skills\"]");
    assert_eq!(
        text("hooks"),
        "{\"Stop\":[{\"hooks\":[{\"type\":\"command\",\"command\":\"entry\"}]}]}"
    );
    assert!(text("lspServers").contains("rust-analyzer"), "{manifest}");
    assert!(text("mcpServers").contains("\"entry\""), "{manifest}");
    assert!(text("userConfig").contains("\"team\""), "{manifest}");
    assert!(text("channels").contains("\"entry\""), "{manifest}");
    assert!(!found.contains_key("hooks/hooks.json"), "{found:?}");
    assert!(found.contains_key("commands/hello.md"), "{found:?}");

    // A change to the entry alone makes the layer again.
    let file = dir.join("market/.claude-plugin/marketplace.json");
    let changed = fs::read_to_string(&file).unwrap().replace("1.2.0", "1.3.0");
    fs::write(&file, changed).unwrap();
    let out = scratch.build(&dir, &[]);
    assert!(
        layer_lines(&out).contains(&("built".to_string(), label.to_string())),
        "{out}"
    );

    let dir = scratch.project(
        "codex",
        &format!("AGENT codex:0.171.0\nOS minimal\n{label}\n"),
    );
    fill(&dir.join("market"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    for warned in ["`hello`", "`deploy`", "`judge`"] {
        assert!(message.contains(warned), "{message}");
    }
    let found = plugin_files(
        &scratch,
        "codex",
        label,
        &format!("{CODEX_PLUGINS}/tidy/local"),
    );
    for path in ["skills/lint/SKILL.md", "skills/polish/SKILL.md"] {
        assert!(found.contains_key(path), "{found:?}");
    }
    let servers = file_text(&found, ".mcp.json");
    assert!(servers.contains("\"entry\""), "{servers}");
    assert!(servers.contains("\"notes\""), "{servers}");
}

/// Three entries share one root, as in `anthropics/skills`, and each lists
/// its own skills.
// spec(PLUGIN): An entry whose source is the marketplace's root, and that sets `skills`, gives its plugin only the skills that it lists.
#[test]
fn entries_that_share_the_marketplace_s_root_each_get_the_skills_they_list() {
    let scratch = Scratch::new("plugin-entry-root");
    let label = "PLUGIN ./market documents examples";
    let dir = scratch.project("notes", &with_repo(&format!("{label}\n")));
    let market = dir.join("market");
    let entry = |name: &str, skills: &str| {
        format!(
            "{{\"name\": \"{name}\", \"source\": \"./\", \"strict\": false, \"skills\": [{skills}]}}"
        )
    };
    let entries = [
        entry("documents", "\"./skills/pdf\", \"./skills/docx\""),
        entry("examples", "\"./skills/art\""),
    ];
    listing(&market, "claude", &entries);
    for name in ["pdf", "docx", "art"] {
        skill(&market.join("skills").join(name));
    }
    scratch.build(&dir, &[]);
    for (index, name, skills) in [
        (1, "documents", vec!["docx", "pdf"]),
        (2, "examples", vec!["art"]),
    ] {
        let at = format!("{CLAUDE_PLUGINS}/{index}");
        let found = plugin_files(&scratch, "notes", label, &at);
        let manifest = file_text(&found, ".claude-plugin/plugin.json");
        assert!(manifest.contains(name), "{manifest}");
        let has: Vec<&str> = (found.keys())
            .filter_map(|path| path.strip_prefix("skills/")?.strip_suffix("/SKILL.md"))
            .collect();
        assert_eq!(has, skills, "{name}");
    }
}

/// Each of two repositories has a plugin whose components take a little more
/// than half of what one `PLUGIN` line may read.
// spec(PLUGIN): For a `PLUGIN` whose names pick a plugin in another repository, each of these limits counts that repository too, once `ap build` has read the marketplace.
#[test]
fn a_plugin_s_repositories_share_its_limits() {
    let scratch = Scratch::new("plugin-elsewhere-limits");
    let remotes = ["one", "two"].map(|name| {
        plugin_remote(&scratch, &format!("plugged/{name}"), |work| {
            claude_plugin(work, Some(name));
            for at in 0..32 {
                let text = format!("Say {at}.\n").repeat(1 << 16);
                fs::write(work.join(format!("commands/c{at:02}.md")), text).unwrap();
            }
        })
    });
    let entry = |(remote, name): (&Remote, &str)| {
        let source = format!("{{\"source\": \"url\", \"url\": \"{}\"}}", remote.url);
        entry_from(name, &source)
    };
    let entries: Vec<String> = remotes.iter().zip(["one", "two"]).map(entry).collect();
    let dir = scratch.project("notes", &with_repo("PLUGIN ./market one\n"));
    listing(&dir.join("market"), "claude", &entries);
    scratch.build(&dir, &[]);
    scratch.write_agentfile(&dir, &with_repo("PLUGIN ./market one two\n"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let start = format!("Agentfile:3: {}: couldn't read ", remotes[1].url);
    assert!(message.starts_with(&start), "{message}");
    let exceeded = ": the manifests and components would take more than 16 MiB\n";
    assert!(message.ends_with(exceeded), "{message}");
}

/// Each of two repositories has a pack index of 512 MiB, the most that one can
/// have. The build fails before it reads either, which are no indexes.
// spec(PLUGIN): For a `PLUGIN` whose names pick a plugin in another repository, each of these limits counts that repository too, once `ap build` has read the marketplace.
#[cfg(target_os = "linux")]
#[test]
fn a_plugin_s_repositories_share_the_limit_on_pack_indexes() {
    let scratch = Scratch::new("plugin-elsewhere-indexes");
    let remotes = ["one", "two"].map(|name| {
        plugin_remote(&scratch, &format!("plugged/{name}"), |work| {
            claude_plugin(work, Some(name));
        })
    });
    let entries: Vec<String> = (remotes.iter().zip(["one", "two"]))
        .map(|(remote, name)| {
            let source = format!("{{\"source\": \"url\", \"url\": \"{}\"}}", remote.url);
            entry_from(name, &source)
        })
        .collect();
    let dir = scratch.project("notes", &with_repo("PLUGIN ./market one two\n"));
    listing(&dir.join("market"), "claude", &entries);
    scratch.build(&dir, &[]);
    for remote in &remotes {
        let fetched = scratch.home.join(".cache/ap/git").join(remote.head());
        let pack = fetched.join("objects/pack");
        assert_eq!(grow_pack_indexes(&pack, 512 << 20).len(), 1);
    }
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(
        message.starts_with(&format!("Agentfile:3: {}: ", remotes[1].url)),
        "{message}"
    );
    let exceeded = ": the pack indexes would take more than 512 MiB\n";
    assert!(message.ends_with(exceeded), "{message}");
}

// spec(PLUGIN): An entry whose git source lacks what its kind needs, or gives it in another form, or whose `path` leaves the repository, is an error only when you name its plugin.
#[test]
fn an_entry_that_names_no_repository_fails_only_when_it_is_picked() {
    let scratch = Scratch::new("plugin-elsewhere-broken");
    let dir = scratch.project("notes", &with_repo("PLUGIN ./market tidy\n"));
    let market = dir.join("market");
    claude_plugin(&market.join("tidy"), Some("tidy"));
    let below = "{\"source\": \"git-subdir\", \"url\": \"me/tools\", \"path\": \"../x\"}";
    let entries = [
        entry_from("tidy", "\"./tidy\""),
        entry_from("nowhere", "{\"source\": \"github\", \"repo\": \"tools\"}"),
        entry_from("outside", below),
        entry_from("empty", "{\"source\": \"github\"}"),
        entry_from("local", "{\"source\": \"url\", \"url\": \"/srv/tools\"}"),
    ];
    listing(&market, "claude", &entries);
    scratch.build(&dir, &[]);
    scratch.write_agentfile(
        &dir,
        &with_repo(
            "PLUGIN ./market nowhere\nPLUGIN ./market outside\n\
             PLUGIN ./market empty\nPLUGIN ./market local\n",
        ),
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 4, "{message}");
    assert!(
        lines[3].ends_with(
            "the entry `local` has the `url` `/srv/tools`, which must be a URL, \
             `user@host:path`, or `owner/repo` on GitHub"
        ),
        "{message}"
    );
    assert!(
        lines[2].contains("the entry `empty` has no `source` that names a place"),
        "{message}"
    );
    assert!(
        lines[0].ends_with(
            ".claude-plugin/marketplace.json: the entry `nowhere` has the `repo` `tools`, \
             which must be `owner/repo` on GitHub"
        ),
        "{message}"
    );
    assert!(
        lines[1].contains("the entry `outside` has the path `../x`"),
        "{message}"
    );
}

// spec(PLUGIN): In a plugin in the harness's own format, which `ap` installs as it is, a symlink at or above a file or folder where that format keeps a component by default, such as `hooks -> elsewhere`, or in such a folder, such as `skills/<name> -> elsewhere`, is an error that names it, because `ap` reads no component through a symlink.
#[test]
fn a_symlink_in_a_remote_plugin_is_never_followed() {
    let scratch = Scratch::new("plugin-remote-symlink");
    let mut remote = plugin_remote(&scratch, "plugged/tools", |work| {
        claude_plugin(work, Some("tools"));
        symlink("/etc/hostname", work.join("skills/lint/host")).unwrap();
    });
    let url = remote.url.clone();
    let label = format!("PLUGIN {url}");
    let dir = scratch.project("notes", &with_repo(&format!("{label}\n")));
    scratch.build(&dir, &[]);
    let found = plugin_files(&scratch, "notes", &label, &format!("{CLAUDE_PLUGINS}/1"));
    assert_eq!(
        found["skills/lint/host"],
        common::erofs::Entry::Symlink(b"/etc/hostname".to_vec())
    );

    let outside = scratch.root.join("outside");
    skill(&outside);
    symlink(&outside, remote.work.join("skills/more")).unwrap();
    common::repo::run(&remote.work, &["add", "."]);
    let commit = remote.advance("three\n");
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        format!(
            "Agentfile:3: {url}: skills/more: the plugin `tools` keeps components here, and `ap` \
             reads none through a symlink\n"
        ),
        "{commit}"
    );
}

/// A private source of a `PLUGIN` asks for your credentials as a `SKILL`'s
/// does. A second `PLUGIN` whose commit the download cache holds from a
/// fetch without them, from a repository that a `REPO` layer then finds
/// needs them, is fetched again with them.
// spec(Grants): | Your git credentials, for sources that need them | `REPO`, `PLUGIN`, `SKILL`, `MCP` |
// spec(Sources): The lockfile records it, so a later build asks before it fetches.
#[test]
fn a_private_remote_plugin_source_uses_your_credentials_once_you_approve_them() {
    let scratch = Scratch::new("plugin-remote-private");
    let open = plugin_remote(&scratch, "plugged/hidden", |work| {
        claude_plugin(work, Some("tools"));
    });
    // The same repository, which another server serves only with credentials.
    let served = scratch.root.join("served");
    let private = git_server(&served, Access::Password(SIGNED_IN));
    let url = private.url("plugged/hidden");
    let marker = credential_helper(&scratch);
    let label = format!("PLUGIN {url}");
    let dir = scratch.project("notes", &with_repo(&format!("{label}\n")));
    let grant = format!("CREDENTIALS {url}\n");

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.contains(&format!("\n  {grant}")), "{message}");
    assert!(!marker.exists(), "a credential helper ran");
    assert!(source_lines(&dir).is_empty());

    let output = scratch.ap_granting(&dir, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(marker.exists(), "the credential helper didn't run");
    let head = open.head();
    let locked = [format!(
        "SOURCE {url} HEAD refs/heads/main {head} credentials"
    )];
    assert_eq!(source_lines(&dir), locked);
    fs::remove_file(&marker).unwrap();
    rebuild_hits(&scratch, &dir, &private);

    // The download cache now holds the commit from the open server too.
    let other = scratch.project("other", &with_repo(&format!("PLUGIN {}\n", open.url)));
    scratch.build(&other, &[]);
    // A lock that pins the private one, without the mark, so only the
    // `REPO`, which needs the whole history, finds that it needs them.
    let lock = fs::read_to_string(other.join("Agentfile.lock")).unwrap();
    let harness = common::locked_harness(&lock);
    fs::write(
        other.join("Agentfile.lock"),
        format!("LOCK 1\n{harness}\nSOURCE {url} HEAD refs/heads/main {head}\n"),
    )
    .unwrap();
    let lines = format!("REPO {url} /opt/full history\n{label}\n");
    scratch.write_agentfile(&other, &with_repo(&lines));
    let output = scratch.ap_granting(&other, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(source_lines(&other), locked);
    let layer = |name: &str| {
        let agent = scratch.agent(name);
        let layer = agent.layers.iter().find(|it| it.instruction == label);
        layer.expect("no layer").key.clone()
    };
    assert_eq!(layer("other"), layer("notes"));
    fs::remove_file(&marker).unwrap();
    rebuild_hits(&scratch, &other, &private);
}

/// A tool of a server that a remote `PLUGIN` or `MCP` registers gets no
/// warning on the first build, which reads the Agentfile before it fetches the
/// source. A tool of no server gets its warning once.
#[test]
fn a_remote_source_s_servers_are_known_before_a_tool_is_a_warning() {
    for (name, tool) in [
        ("PLUGIN", "mcp__plugin_tools_notes__add"),
        ("MCP", "mcp__notes__add"),
    ] {
        let scratch = Scratch::new(&format!("remote-tools-{name}"));
        let remote = plugin_remote(&scratch, "plugged/tools", |work| {
            claude_plugin(work, Some("tools"));
        });
        let lines = format!("{name} {}\nSKILL ./review\n", remote.url);
        let dir = scratch.project("notes", &with_repo(&lines));
        skill(&dir.join("review"));
        let tools = format!("{tool} mcp__gone__add");
        let text =
            format!("---\nname: review\ndescription: Reviews.\nallowed-tools: {tools}\n---\n");
        fs::write(dir.join("review/SKILL.md"), text).unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        assert!(message.contains("mcp__gone__add"), "{message}");
    }
}

/// The error of a build in `dir`, whose one source is at `url`, with the
/// address space limited to `memory` and the CPU time to `seconds`.
#[cfg(target_os = "linux")]
fn bounded_error(scratch: &Scratch, dir: &Path, url: &str, memory: u64, seconds: u64) -> String {
    let mut command = scratch.command(dir, &["build"], &[], "");
    common::repo::limit_cpu(&mut command, seconds);
    common::repo::limit_memory(&mut command, memory);
    let output = command.output().unwrap();
    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    let start = format!("Agentfile:3: {url}: ");
    let why = message.strip_prefix(&start).expect(&message);
    why.strip_suffix('\n').unwrap().to_string()
}

/// The instructions that read [`plugin_at_root`] within the same limits, since
/// a plugin's `.mcp.json` makes its directory an `MCP` source too.
#[cfg(target_os = "linux")]
const LIMITED: [&str; 2] = ["PLUGIN", "MCP"];

/// A remote whose root is the Claude Code plugin `tools`, with an empty
/// `README` beside it, which [`common::repo::commit_wide`] names.
#[cfg(target_os = "linux")]
fn plugin_at_root(scratch: &Scratch) -> Remote {
    plugin_remote(scratch, "plugged/tools", |work| {
        claude_plugin(work, Some("tools"));
        fs::write(work.join("README"), "").unwrap();
    })
}

/// The remote's tree names one tree from 62 entries, which names one from
/// 62, and so on, four deep: about 15 million entries from a few small
/// objects. The CPU limit only stops a hang.
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 1 GiB of tree read, or 4 GiB for a `SKILL` | Fails when finding what to install would read more than 1 GiB, or 4 GiB for a `SKILL`, of the tree below the source's subdirectory, and of each plugin with a hook that it renders for Codex, where each entry it reads takes its path's length in whole blocks of 4 KiB, and at least one. `REPO` has no such limit |
#[cfg(target_os = "linux")]
#[test]
fn a_remote_source_whose_tree_names_one_tree_many_times_fails_within_a_bound() {
    let scratch = Scratch::new("plugin-wide-tree");
    let mut remote = plugin_at_root(&scratch);
    common::repo::commit_wide(&remote.work, "wide", &[62, 62, 62, 62]);
    remote.push();
    for name in LIMITED {
        let line = format!("{name} {}\n", remote.url);
        let dir = scratch.project(&name.to_lowercase(), &with_repo(&line));
        assert_eq!(
            bounded_error(&scratch, &dir, &remote.url, 2 << 30, 60),
            "listing the files would read more than 1 GiB",
            "{name}"
        );
    }
}

/// The source names one file of 256 MiB from 17 entries, which takes more
/// than 4 GiB in the layer, and is read once.
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 4 GiB in the layer | Fails when what the instruction installs would take more than 4 GiB in its layer, where each file, directory, and symlink, a clone's `.git` too, takes its size in whole blocks of 4 KiB, and at least one |
#[cfg(target_os = "linux")]
#[test]
fn a_remote_source_that_would_take_more_than_4_gib_fails_within_a_bound() {
    let scratch = Scratch::new("plugin-wide");
    let mut remote = plugin_at_root(&scratch);
    common::repo::commit_zeros(&remote.work, "README", 256 << 20, false);
    common::repo::commit_wide(&remote.work, "wide", &[17]);
    remote.push();
    for name in LIMITED {
        let line = format!("{name} {}\n", remote.url);
        let dir = scratch.project(&name.to_lowercase(), &with_repo(&line));
        assert_eq!(
            bounded_error(&scratch, &dir, &remote.url, 1 << 30, 600),
            "the layer would take more than 4 GiB",
            "{name}"
        );
    }
}

/// Each skill of the plugin is in a hidden folder of the one before it, where
/// Codex doesn't look for a skill, and the last one holds 33480 files. The
/// manifest names each as a skill of its own, so a rendering for Codex has a
/// copy of the last one in each. `ap` counts the copies before it makes them,
/// so 40 would take more than a layer may. 10 fit there, but `ap` lists them
/// to look for the skills that Codex finds in a plugin with a hook, and counts
/// their paths first.
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 1 GiB of tree read, or 4 GiB for a `SKILL` | Fails when finding what to install would read more than 1 GiB, or 4 GiB for a `SKILL`, of the tree below the source's subdirectory, and of each plugin with a hook that it renders for Codex, where each entry it reads takes its path's length in whole blocks of 4 KiB, and at least one. `REPO` has no such limit |
#[cfg(target_os = "linux")]
#[test]
fn a_remote_plugin_whose_skills_nest_fails_within_a_bound() {
    for (count, exceeded) in [
        (40, "the layer would take more than 4 GiB"),
        (10, "listing the files would read more than 1 GiB"),
    ] {
        let scratch = Scratch::new(&format!("plugin-nested-{count}"));
        let mut deepest = "deep".to_string();
        let mut remote = plugin_remote(&scratch, "plugged/tools", |work| {
            let mut skills = Vec::new();
            for at in 0..count {
                deepest.push_str(&format!("/.in/s{at}"));
                let text = format!("---\nname: s{at}\ndescription: Nests.\n---\n");
                fs::create_dir_all(work.join(&deepest)).unwrap();
                fs::write(work.join(&deepest).join("SKILL.md"), text).unwrap();
                skills.push(format!("\"./{deepest}\""));
            }
            // The deepest first, because a skill inside one read before
            // belongs to it.
            skills.reverse();
            fs::create_dir_all(work.join(".claude-plugin")).unwrap();
            fs::write(
                work.join(".claude-plugin/plugin.json"),
                format!(
                    "{{\"name\": \"tools\", \"skills\": [{}]}}",
                    skills.join(", ")
                ),
            )
            .unwrap();
            plugin_hooks(work, &["Stop"]);
            fs::write(work.join("README"), "").unwrap();
        });
        common::repo::commit_wide(&remote.work, "wide", &[62, 60, 9]);
        let below = format!("--prefix={deepest}/wide/");
        common::repo::run(&remote.work, &["read-tree", &below, "HEAD:wide"]);
        common::repo::run(&remote.work, &["commit", "-q", "-m", "deepest"]);
        remote.push();
        let agent = "AGENT codex:0.171.0\nOS minimal\n";
        let dir = scratch.project("notes", &format!("{agent}PLUGIN {}\n", remote.url));
        assert_eq!(
            bounded_error(&scratch, &dir, &remote.url, 2 << 30, 600),
            exceeded
        );
    }
}

/// Below 480 nested folders, the source has 30,752 Markdown files that are one
/// empty blob. The `skills` of its Claude Code manifest names each folder, and
/// then the `commands` of its entry in a marketplace does, which makes a
/// manifest that is too long. `ap build` lists the files about once either way.
/// The CPU limit is far above what that takes, and far below what listing them
/// again for each folder does.
#[cfg(target_os = "linux")]
#[test]
fn a_remote_plugin_that_names_many_nested_folders_is_read_within_a_bound() {
    let folders: Vec<String> = (0..480)
        .map(|depth| format!("\"./wide{}\"", "/0".repeat(depth)))
        .collect();
    let folders = folders.join(",");
    let hello = "\"commands\": {\"hello\": {\"source\": \"./commands/hello.md\"}}";
    let skills = format!("\"skills\": [{folders}]");
    let commands = format!("\"commands\": [{folders}]");
    for (case, keys, entry, code, why) in [
        ("skills", &*skills, "\"version\": \"1\"", 0, ""),
        ("commands", hello, &*commands, 1, "longer than 262144"),
    ] {
        let scratch = Scratch::new(&format!("plugin-named-{case}"));
        let mut remote = plugin_remote(&scratch, "plugged/tools", |work| {
            claude_plugin(work, Some("tools"));
            let manifest = format!("{{\"name\": \"tools\", {keys}}}");
            fs::write(work.join(".claude-plugin/plugin.json"), manifest).unwrap();
            let entry = format!("{{\"name\": \"tools\", \"source\": \"./\", {entry}}}");
            listing(work, "claude", &[entry]);
            fs::write(work.join("README"), "").unwrap();
        });
        let widths = [&[62, 62, 8][..], &[1; 479]].concat();
        common::repo::commit_wide_of(&remote.work, "wide", &widths, ".md");
        remote.push();
        let line = format!("PLUGIN {} tools\n", remote.url);
        let dir = scratch.project("notes", &with_repo(&line));

        let mut command = scratch.command(&dir, &["build"], &[], "");
        common::repo::limit_cpu(&mut command, 20);
        let output = command.output().unwrap();

        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(code), "{case}: {message}");
        assert!(message.contains(why), "{case}: {message}");
    }
}

/// The plugin is Claude Code's, which Codex gets a rendering of, and holds
/// directories about as deep as git's own default, 2048, lets a remote send
/// them. No reader of the tree runs out of stack.
#[cfg(target_os = "linux")]
#[test]
fn a_remote_plugin_nests_as_deep_as_git_sends_it() {
    let scratch = Scratch::new("plugin-deep");
    let mut remote = plugin_at_root(&scratch);
    let agent = "AGENT codex:0.171.0\nOS minimal\n";
    let dir = scratch.project("notes", &format!("{agent}PLUGIN {}\n", remote.url));
    common::repo::commit_stacked(&remote.work, "deep", [false; 2040]);
    remote.push();
    scratch.build(&dir, &[]);
}

// spec(Sources): | 512 MiB per object or pack index | `ap build` reads none of the source's objects or pack indexes larger than 512 MiB |
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 512 MiB for pack indexes in all | Fails before `ap build` reads a pack index when the source's are larger than 512 MiB in all |
#[cfg(target_os = "linux")]
#[test]
fn a_remote_source_with_an_object_or_a_pack_index_larger_than_512_mib_fails_before_it_reads_it() {
    let scratch = Scratch::new("source-large-object");
    let mut remote = plugin_at_root(&scratch);
    common::repo::commit_zeros(&remote.work, "big", (512 << 20) + 1, false);
    remote.push();
    for name in LIMITED {
        let line = format!("{name} {}\n", remote.url);
        let dir = scratch.project(&name.to_lowercase(), &with_repo(&line));
        let why = bounded_error(&scratch, &dir, &remote.url, 1 << 30, 600);
        assert!(why.contains("larger than the limit"), "{name}: {why}");
    }

    for case in ["index", "indexes"] {
        let scratch = Scratch::new(&format!("source-large-{case}"));
        let remote = plugin_at_root(&scratch);
        let dirs = LIMITED.map(|name| {
            let line = format!("{name} {}\n", remote.url);
            let dir = scratch.project(&name.to_lowercase(), &with_repo(&line));
            scratch.build(&dir, &[]);
            dir
        });
        let expected = oversize_pack_indexes(&scratch, &remote, case == "indexes");
        for dir in dirs {
            let why = bounded_error(&scratch, &dir, &remote.url, 1 << 30, 600);
            assert_eq!(why, expected);
        }
    }
}

/// The plugin has 65 commands that are one file of 1 MiB, of which `ap
/// build` reads 256 KiB for each, and so 16 MiB for 64 of them. Then it has
/// one skill of 17 MiB.
// spec(PLUGIN): `ap build` also fails, with an error that names the source, when a remote `PLUGIN`'s plugins' manifests, the marketplace's, and the files that `ap build` reads components from would take more than 16 MiB, where each takes its first 256 KiB at most, in whole blocks of 4 KiB, and at least one, and one that `ap` changes for the harness takes its whole size too.
#[test]
fn a_remote_plugin_with_more_than_16_mib_of_components_fails() {
    let scratch = Scratch::new("plugin-many-components");
    let mut remote = plugin_remote(&scratch, "plugged/tools", |work| {
        claude_plugin(work, Some("tools"));
        for at in 0..62 {
            let text = format!("Say {at}.\n").repeat(1 << 16);
            fs::write(work.join(format!("commands/c{at:02}.md")), text).unwrap();
        }
    });
    // With the manifest, the skill, and the command `hello`, 62 commands fit.
    let dir = scratch.project("notes", &with_repo(&format!("PLUGIN {}\n", remote.url)));
    scratch.build(&dir, &[]);

    for at in 62..64 {
        let text = "Say more.\n".repeat(1 << 16);
        fs::write(remote.work.join(format!("commands/c{at:02}.md")), text).unwrap();
    }
    common::repo::run(&remote.work, &["add", "."]);
    remote.advance("three\n");
    let output = scratch.ap(&dir, &["update"]);
    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    let start = format!("Agentfile:3: {}: couldn't read ", remote.url);
    assert!(message.starts_with(&start), "{message}");
    let exceeded = ": the manifests and components would take more than 16 MiB\n";
    assert!(message.ends_with(exceeded), "{message}");

    // Antigravity gets the plugin's directory in each skill's text, so `ap`
    // reads all of this one, which Claude Code gets as it is.
    let text = "---\nname: lint\ndescription: Lints.\n---\n${CLAUDE_PLUGIN_ROOT}\n";
    let long = text.to_string() + &"${CLAUDE_PLUGIN_ROOT}\n".repeat(800_000);
    fs::write(remote.work.join("skills/lint/SKILL.md"), long).unwrap();
    fs::remove_dir_all(remote.work.join("commands")).unwrap();
    common::repo::run(&remote.work, &["add", "."]);
    remote.advance("four\n");
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let lines = format!(
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN {}\n",
        remote.url
    );
    scratch.write_agentfile(&dir, &lines);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let exceeded = format!("Agentfile:3: {}{exceeded}", remote.url);
    assert_eq!(stderr(&output), exceeded);
}

// spec(MCP): The first form registers the servers declared in the source's `.mcp.json` or `mcp.json`.
// spec(MCP): `ap build` captures the source's directory.
// spec(Sources): `ap build` does not fetch a remote source's submodules, so what it installs has none of their files.
// spec(Sources): Every ref resolves to a commit at build time and is recorded in the lockfile.
// spec(Build): Builds reuse locked resolutions; `ap update` resolves them again and rebuilds the agent.
#[test]
fn a_remote_mcp_source_registers_its_servers_at_the_locked_commit() {
    let scratch = Scratch::new("mcp-remote");
    let mut remote = plugin_remote(&scratch, "served/notes", |work| {
        mcp_source(work, ".mcp.json", NOTES_MCP);
    });
    let url = remote.url.clone();
    add_submodule(&mut remote, "shared");
    let label = format!("MCP {url}");
    let dir = scratch.project("notes", &with_repo(&format!("{label}\n")));
    let out = scratch.build(&dir, &[]);
    assert!(
        layer_lines(&out).contains(&("built".to_string(), label.clone())),
        "{out}"
    );
    let locked = |commit: &str| [format!("SOURCE {url} HEAD refs/heads/main {commit}")];
    assert_eq!(source_lines(&dir), locked(remote.head()));
    let captured = || {
        let image = layer_image(&scratch, "notes", &label);
        under(&image, &format!("{}/", mcp_dir(1)))
    };
    let found = captured();
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    let expected = [
        ".gitmodules",
        ".mcp.json",
        "README.md",
        "server.sh",
        "shared",
    ];
    assert_eq!(paths, expected);
    assert_eq!(found["shared"], common::erofs::Entry::Dir(0o755));
    assert_eq!(
        found["server.sh"],
        common::erofs::Entry::File(0o755, b"#!/bin/sh\nexec cat\n".to_vec())
    );
    let command = format!("\"command\": \"{}/server.sh\"", mcp_dir(1));
    let file = configured(&scratch, "notes", CLAUDE_MCP).expect("no MCP file");
    assert!(file.contains(&command), "{file}");

    // A second build fetches nothing, though the remote moved.
    let locked_at = remote.head().to_string();
    let before = snapshot(&scratch.store());
    let moved = remote.advance("three\n");
    rebuild_hits(&scratch, &dir, &remote.server);
    assert_eq!(snapshot(&scratch.store()), before);
    assert_eq!(source_lines(&dir), locked(&locked_at));

    // With an empty download cache, a build fetches the locked commit.
    let git = scratch.home.join(".cache/ap/git");
    fs::remove_dir_all(&git).unwrap();
    scratch.build(&dir, &[]);
    assert!(git.join(&locked_at).is_dir());
    assert_eq!(source_lines(&dir), locked(&locked_at));

    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(source_lines(&dir), locked(&moved));
    assert_eq!(file_text(&captured(), "README.md"), "three\n");
    // The new commit's servers have the same configuration, and so the same
    // plugin data directory.
    assert_eq!(configured(&scratch, "notes", CLAUDE_MCP), Some(file));
}

/// The plugin data directory of the `MCP` source
/// `https://github.com/served/many/tree/<ref>/external/notes`, from
/// `printf https://github.com/served/many/external/notes | sha256sum`.
const REMOTE_DATA: &str = "/home/agent/.local/share/ap/mcp/d9f830deb0e0cb4b";

// spec(MCP): The first form registers the servers declared in the source's `.mcp.json` or `mcp.json`.
// spec(Sources): A subdirectory that a remote source's commit doesn't have is an error that names it.
// spec(MCP): Each `MCP` line with a remote source has one too, where `<id>` comes in the same way from the URL of the source's repository, followed by `/` and the subdirectory if it names one.
// spec(MCP): For a shorthand, that URL is `https://github.com/<owner>/<repo>`.
// spec(MCP): `<id>` leaves out the ref, so moving to another commit, tag, or branch keeps the directory.
// spec(Sources): | Shorthand | `anthropics/skills/skills/algorithmic-art@main` | A GitHub repository (`owner/repo`), with an optional subdirectory and an optional `@ref` |
#[test]
fn a_remote_mcp_source_with_a_subdirectory_and_a_ref_captures_only_its_files() {
    let scratch = Scratch::new("mcp-remote-subdirectory");
    let mut remote = plugin_remote(&scratch, "served/many", |work| {
        mcp_source(&work.join("external/notes"), ".mcp.json", NOTES_MCP);
        mcp_source(&work.join("external/more"), "mcp.json", MORE_MCP);
    });
    // The tag names the first commit, and the branch moves past it.
    let first = remote.commits[0].clone();
    common::repo::run(&remote.bare, &["tag", "v1", &first]);
    let script = "#!/bin/sh\nexec tee\n";
    fs::write(remote.work.join("external/notes/server.sh"), script).unwrap();
    common::repo::run(&remote.work, &["add", "."]);
    let main = remote.advance("three\n");
    let via = PathBuf::from(common::git_server::Proxy::start(remote.server.port).url());
    let build = |dir: &Path| scratch.ap_with(dir, &["build"], &[("https_proxy", &via)]);
    let github = "https://github.com/served/many";

    let dir = scratch.project("notes", "");
    for (line, locked, script) in [
        (
            "MCP served/many/external/notes@v1",
            format!("SOURCE {github} v1 refs/tags/v1 {first}"),
            "#!/bin/sh\nexec cat\n",
        ),
        (
            "MCP https://github.com/served/many/tree/main/external/notes",
            format!("SOURCE {github} main refs/heads/main {main}"),
            script,
        ),
    ] {
        scratch.write_agentfile(&dir, &with_repo(&format!("{line}\n")));
        let output = build(&dir);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert!(source_lines(&dir).contains(&locked), "{locked}");
        let found = under(
            &layer_image(&scratch, "notes", line),
            &format!("{}/", mcp_dir(1)),
        );
        let paths: Vec<&str> = found.keys().map(String::as_str).collect();
        assert_eq!(paths, [".mcp.json", "server.sh"]);
        assert_eq!(file_text(&found, "server.sh"), script);
        // Both forms, at either ref, have one plugin data directory.
        let image = layer_image(&scratch, "notes", "harness configuration");
        let (made, _) = common::erofs::read_image(&image);
        assert_eq!(made[REMOTE_DATA], common::erofs::Entry::Dir(0o755));
        let file = configured(&scratch, "notes", CLAUDE_MCP).expect("no MCP file");
        let data = format!("\"PLUGIN_DATA\": \"{REMOTE_DATA}\"");
        assert!(file.contains(&data), "{file}");
    }

    scratch.write_agentfile(&dir, &with_repo("MCP served/many/external/gone@main\n"));
    let output = build(&dir);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        format!("Agentfile:3: {github}: {main} has no directory `external/gone`\n")
    );
}

/// The same directory from a local and a remote source is the same layer,
/// byte for byte, under every harness, and configures its servers the same
/// way, but for the name of its plugin data directory.
// spec(MCP): A source with both files is read from `.mcp.json` for `claude`, and from `mcp.json`, Agent Plugins 1.0's file, for any other harness.
// spec(MCP): A stdio server's `command` with a `/` that starts with neither `/` nor `$` names a file in it, and a bare name is looked up on `PATH`, as the harness does.
// spec(MCP): `${CLAUDE_PLUGIN_ROOT}` in a stdio server's `command`, `args`, or `env` names the source's directory on every harness, as it names a plugin's directory in Claude Code.
// spec(MCP): An argument that is a relative path to a file in the source's directory names that file, as in `"args": ["./dist/index.js"]`.
// spec(MCP): A stdio server's relative `cwd`, or one that starts with `${PLUGIN_ROOT}`, names a directory in the source's directory, and the server starts there on every harness.
// spec(MCP): `${PLUGIN_DATA}` in a stdio server's `args`, `env`, or `cwd` names that directory on every harness, and the adapter sets `PLUGIN_DATA` to it in the server's environment.
#[test]
fn a_remote_mcp_source_is_read_as_a_local_one_is() {
    let scratch = Scratch::new("mcp-remote-as-local");
    let sources = ["files", "cwd", "data"];
    let fill = |work: &Path| {
        let files = work.join("files");
        mcp_source(&files, ".mcp.json", FILES_MCP);
        fs::create_dir_all(files.join("dist")).unwrap();
        fs::write(files.join("dist/index.js"), "").unwrap();
        fs::write(files.join("config.json"), "{}").unwrap();
        symlink("dist/index.js", files.join("link.js")).unwrap();
        // One with both files, whose servers differ.
        let cwd = work.join("cwd");
        mcp_source(&cwd, "mcp.json", CWD_MCP);
        mcp_source(
            &cwd,
            ".mcp.json",
            &NOTES_MCP.replace("\"notes\"", "\"own\""),
        );
        fs::create_dir_all(cwd.join("data")).unwrap();
        fs::write(cwd.join("data/kept"), "").unwrap();
        mcp_source(&work.join("data"), "mcp.json", DATA_MCP);
        plain_modes(work);
    };
    let remote = plugin_remote(&scratch, "served/three", fill);
    let via = PathBuf::from(common::git_server::Proxy::start(remote.server.port).url());
    // The name of the plugin data directory of a source, by its `<id>`.
    let id = |source: String| store::sha256(source.as_bytes())[..16].to_string();
    for agent in [
        "claude:2.1.3",
        "codex:0.171.0",
        "antigravity:1.5.30",
        "opencode:2.5.1",
    ] {
        let name = agent.split(':').next().unwrap();
        let mut built = Vec::new();
        for (kind, at) in [("local", "./"), ("remote", "served/three/")] {
            let name = format!("{name}-{kind}");
            let lines: Vec<String> = (sources.iter())
                .map(|source| format!("MCP {at}{source}"))
                .collect();
            let agentfile = format!("AGENT {agent}\nOS minimal\n{}\n", lines.join("\n"));
            let dir = scratch.project(&name, &agentfile);
            fill(&dir);
            let output = scratch.ap_with(&dir, &["build"], &[("https_proxy", &via)]);
            assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
            let layers: Vec<_> = (lines.iter())
                .map(|line| common::erofs::read_image(&layer_image(&scratch, &name, line)))
                .collect();
            let image = layer_image(&scratch, &name, "harness configuration");
            let renamed = |text: &str| {
                sources.iter().fold(text.to_string(), |text, source| {
                    let remote = id(format!("https://github.com/served/three/{source}"));
                    text.replace(&remote, &id(format!("./{source}")))
                })
            };
            let (found, owners) = common::erofs::read_image(&image);
            let found: BTreeMap<String, String> = (found.iter())
                .map(|(path, entry)| {
                    let entry = match entry {
                        common::erofs::Entry::File(mode, data) => {
                            format!("{mode:o} {}", renamed(std::str::from_utf8(data).unwrap()))
                        }
                        entry => format!("{entry:?}"),
                    };
                    (renamed(path), entry)
                })
                .collect();
            let owners: BTreeMap<String, _> = (owners.iter())
                .map(|(path, owner)| (renamed(path), *owner))
                .collect();
            built.push((layers, found, owners, stderr(&output)));
        }
        assert_eq!(built[0], built[1], "{agent}");
        let written: String = built[1].1.values().cloned().collect();
        for (n, file) in [(1, "dist/index.js"), (2, ""), (3, "server.sh")] {
            let at = below(&mcp_dir(n), file);
            assert!(written.contains(&at), "{agent}: {at}: {written}");
        }
    }
}

// spec(MCP): A relative `command` that leaves the directory, such as `../tools/server`, fails the build, and the error names the server.
// spec(PLUGIN): The same holds for a server that breaks the format of the file that an [`MCP`](#mcp) source is read from.
#[test]
fn a_remote_mcp_source_that_breaks_a_rule_fails_and_the_error_names_it() {
    let scratch = Scratch::new("mcp-remote-bad");
    let remote = plugin_remote(&scratch, "served/bad", |work| {
        fs::create_dir_all(work.join("empty")).unwrap();
        fs::write(work.join("empty/README"), "").unwrap();
        let broken = r#"{"mcpServers": {"bad": {"command": 7}}}"#;
        mcp_source(&work.join("broken"), ".mcp.json", broken);
        let up = r#"{"mcpServers": {"up": {"command": "../tools/server"}}}"#;
        mcp_source(&work.join("up"), ".mcp.json", up);
        mcp_source(&work.join("link"), "servers.json", NOTES_MCP);
        symlink("servers.json", work.join("link/.mcp.json")).unwrap();
    });
    let via = PathBuf::from(common::git_server::Proxy::start(remote.server.port).url());
    let lines = ["empty", "broken", "up", "link"].map(|name| format!("MCP served/bad/{name}\n"));
    let dir = scratch.project("notes", &with_repo(&lines.concat()));
    let output = scratch.ap_with(&dir, &["build"], &[("https_proxy", &via)]);
    assert_eq!(output.status.code(), Some(1));
    let url = "https://github.com/served/bad";
    let expected = [
        format!(
            "{url}: {}: the source has no `.mcp.json` and no `mcp.json`",
            remote.head()
        ),
        format!("{url}: broken/.mcp.json: the server `bad`: `command` must be text"),
        format!(
            "the MCP server `up` in `{url}/up` runs `../tools/server`, which is outside the source"
        ),
        format!("{url}: couldn't read link/.mcp.json: it is a symlink"),
    ];
    let expected: String = (expected.iter().zip(3..))
        .map(|(why, line)| format!("Agentfile:{line}: {why}\n"))
        .collect();
    assert_eq!(stderr(&output), expected);
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(Grants): | Your git credentials, for sources that need them | `REPO`, `PLUGIN`, `SKILL`, `MCP` |
// spec(Sources): The lockfile records it, so a later build asks before it fetches.
#[test]
fn a_private_remote_mcp_source_uses_your_credentials_once_you_approve_them() {
    let scratch = Scratch::new("mcp-remote-private");
    let access = Access::Password(SIGNED_IN);
    let remote = Remote::serve_at(&scratch, "served/hidden", access, |work| {
        mcp_source(work, ".mcp.json", NOTES_MCP);
        common::repo::run(work, &["add", "."]);
    });
    let marker = credential_helper(&scratch);
    let url = &remote.url;
    let dir = scratch.project("notes", &with_repo(&format!("MCP {url}\n")));
    let grant = format!("CREDENTIALS {url}\n");

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.contains(&format!("\n  {grant}")), "{message}");
    assert!(!marker.exists(), "a credential helper ran");
    assert!(source_lines(&dir).is_empty());

    let output = scratch.ap_granting(&dir, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(marker.exists(), "the credential helper didn't run");
    let head = remote.head();
    let locked = [format!(
        "SOURCE {url} HEAD refs/heads/main {head} credentials"
    )];
    assert_eq!(source_lines(&dir), locked);
    let file = configured(&scratch, "notes", CLAUDE_MCP).expect("no MCP file");
    assert!(file.contains("\"notes\""), "{file}");
    fs::remove_file(&marker).unwrap();
    rebuild_hits(&scratch, &dir, &remote.server);
}

/// Writes a Claude Code plugin named `tools` at `dir`, as [`claude_plugin`]
/// does, whose `.mcp.json` holds the servers `servers`, a JSON object.
fn plugin_with_servers(dir: &Path, servers: &str) {
    claude_plugin(dir, Some("tools"));
    fs::write(
        dir.join(".mcp.json"),
        format!("{{\"mcpServers\": {servers}}}\n"),
    )
    .unwrap();
}

/// The lines of `ap build`'s output that list hosts.
fn host_lines(out: &str) -> Vec<&str> {
    out.lines()
        .filter(|line| line.starts_with("host "))
        .collect()
}

/// The rule that a host line suggests, if it suggests one.
fn suggested(line: &str) -> Option<&str> {
    line.split_once("Allow it with ").map(|(_, rule)| rule)
}

// spec(Build): **Network hints.** `ap build` lists the hosts that plugins and MCP servers declare, such as a remote MCP server's URL.
// spec(Build): It prints the list on standard output, after a line for each layer, as a line for each host in alphabetical order, such as `host mcp.example.com`.
// spec(Build): A host that a variable stands for, as in `https://${MCP_HOST}/mcp`, isn't listed, because only a run knows it.
#[test]
fn build_lists_the_hosts_that_plugins_and_mcp_servers_declare() {
    let scratch = Scratch::new("hosts-listed");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nNETWORK +\n\
         MCP docs https://mcp.example.com/mcp\n\
         PLUGIN ./tools\n\
         MCP more https://MCP.example.com:8443/more\n",
    );
    // A stdio server, and URLs whose host a variable stands for, declare
    // no host that the build can name.
    plugin_with_servers(
        &dir.join("tools"),
        r#"{"notes": {"command": "${CLAUDE_PLUGIN_ROOT}/server.sh"},
            "api": {"type": "http", "url": "https://api.tools.dev/mcp"},
            "later": {"type": "http", "url": "${API_URL}/mcp"},
            "hosted": {"type": "http", "url": "https://${MCP_HOST}/mcp"}}"#,
    );
    let out = scratch.build(&dir, &[]);
    let lines: Vec<&str> = out.lines().collect();
    let (layers, rest) = lines.split_at(lines.len() - 3);
    assert_eq!(
        rest,
        ["host api.tools.dev", "host mcp.example.com", "agent notes"],
        "{out}"
    );
    assert!(!layers.is_empty(), "{out}");
    for line in layers {
        let (status, _) = line.split_once(' ').unwrap();
        assert!(["hit", "built", "fetched"].contains(&status), "{out}");
    }
}

// spec(Build): For each one that the network policy would deny, the line suggests a host rule for that exact host, such as `host mcp.context7.com, which NETWORK denies. Allow it with NETWORK +mcp.context7.com`.
#[test]
fn build_suggests_a_rule_for_each_host_the_policy_would_deny() {
    let scratch = Scratch::new("hosts-denied");
    let agentfile = "AGENT claude\nOS minimal\nNETWORK -\nNETWORK +example.com\n\
                     MCP docs https://mcp.example.com/mcp\n\
                     MCP context7 https://MCP.Context7.com/mcp\n\
                     MCP lan https://10.0.0.5/mcp\n\
                     MCP six https://[2001:db8::1]:8443/mcp\n\
                     MCP model https://api.anthropic.com/mcp\n\
                     PLUGIN ./tools\n";
    let dir = scratch.project("notes", agentfile);
    plugin_with_servers(
        &dir.join("tools"),
        r#"{"api": {"type": "http", "url": "https://api.tools.dev/mcp"}}"#,
    );
    let out = scratch.build(&dir, &[]);
    let denied = |host: &str, rule: &str| {
        format!("host {host}, which NETWORK denies. Allow it with NETWORK +{rule}")
    };
    assert_eq!(
        host_lines(&out),
        [
            denied("10.0.0.5", "10.0.0.5"),
            // An IPv6 address goes in brackets in its rule.
            denied("2001:db8::1", "[2001:db8::1]"),
            // The harness's own host stays allowed under `NETWORK -`.
            "host api.anthropic.com".to_string(),
            denied("api.tools.dev", "api.tools.dev"),
            denied("mcp.context7.com", "mcp.context7.com"),
            // `+example.com` allows it, so it gets no rule.
            "host mcp.example.com".to_string(),
        ],
        "{out}"
    );

    // A second build takes each rule as a `NETWORK` line, and then the
    // policy denies none of the hosts.
    let rules: String = (host_lines(&out).into_iter())
        .filter_map(suggested)
        .map(|rule| format!("{rule}\n"))
        .collect();
    scratch.write_agentfile(&dir, &format!("{agentfile}{rules}"));
    let out = scratch.build(&dir, &[]);
    assert_eq!(
        host_lines(&out),
        [
            "host 10.0.0.5",
            "host 2001:db8::1",
            "host api.anthropic.com",
            "host api.tools.dev",
            "host mcp.context7.com",
            "host mcp.example.com",
        ],
        "{out}"
    );
}

// spec(Build): `ap build` never adds rules itself.
#[test]
fn build_adds_no_rule_that_it_suggests() {
    let scratch = Scratch::new("hosts-no-rule");
    let agentfile =
        "AGENT claude\nOS minimal\nNETWORK -\nMCP context7 https://mcp.context7.com/mcp\n";
    let dir = scratch.project("notes", agentfile);
    let out = scratch.build(&dir, &[]);
    assert_eq!(
        suggested(host_lines(&out)[0]),
        Some("NETWORK +mcp.context7.com"),
        "{out}"
    );
    assert_eq!(
        fs::read(dir.join("Agentfile")).unwrap(),
        agentfile.as_bytes()
    );
    let network: Vec<Declared> = (scratch.agent("notes").declared.into_iter())
        .filter(|declared| declared.name == "NETWORK")
        .collect();
    assert_eq!(network, [declared("NETWORK", &["-"])]);
    // The approved rules, which a run uses, still deny the host.
    let output = scratch.ap(&dir, &["inspect", "notes", "--network=mcp.context7.com"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stdout(&output).starts_with("- mcp.context7.com "),
        "{}",
        stdout(&output)
    );
}

// spec(Build): A host on the guest's own loopback, `localhost` or a loopback or unspecified address, gets no rule, because a connection to it never leaves the guest.
#[test]
fn a_host_on_the_guest_s_loopback_gets_no_rule() {
    let scratch = Scratch::new("hosts-loopback");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nNETWORK -\n\
         MCP four http://127.0.0.1:8080/mcp\n\
         MCP six http://[::1]:8080/mcp\n\
         MCP any http://0.0.0.0:8080/mcp\n\
         PLUGIN ./tools\n",
    );
    plugin_with_servers(
        &dir.join("tools"),
        r#"{"local": {"type": "http", "url": "http://LocalHost:3000/mcp"}}"#,
    );
    let out = scratch.build(&dir, &[]);
    assert_eq!(
        host_lines(&out),
        [
            "host 0.0.0.0",
            "host 127.0.0.1",
            "host ::1",
            "host localhost"
        ],
        "{out}"
    );
}

// spec(Build): Where no rule for the host alone would allow it, such as under `NETWORK -mcp.context7.com`, its line says so.
#[test]
fn a_host_that_no_rule_alone_would_allow_gets_no_rule() {
    let scratch = Scratch::new("hosts-no-rule-alone");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nNETWORK -mcp.context7.com\n\
         MCP context7 https://mcp.context7.com/mcp\n",
    );
    let out = scratch.build(&dir, &[]);
    // `+mcp.context7.com` would tie with the `-` rule, and a tie denies.
    assert_eq!(
        host_lines(&out),
        ["host mcp.context7.com, which NETWORK denies. No rule for this host alone allows it"],
        "{out}"
    );
}

// spec(Build): Neither is the host of a server that the harness doesn't register, such as an `sse` server on Codex.
#[test]
fn a_server_the_harness_doesn_t_register_has_no_host_listed() {
    let scratch = Scratch::new("hosts-unregistered");
    let dir = scratch.project(
        "notes",
        "AGENT codex:0.171.0\nOS minimal\nNETWORK +\nMCP ./servers\nPLUGIN ./tools\n",
    );
    mcp_source(
        &dir.join("servers"),
        ".mcp.json",
        r#"{"mcpServers": {
          "events": {"type": "sse", "url": "https://events.example.com/sse"},
          "socket": {"type": "ws", "url": "wss://socket.example.com/ws"},
          "docs": {"type": "http", "url": "https://mcp.example.com/mcp"}
        }}"#,
    );
    plugin_with_servers(
        &dir.join("tools"),
        r#"{"stream": {"type": "sse", "url": "https://stream.example.com/sse"}}"#,
    );
    let out = scratch.build(&dir, &[]);
    assert_eq!(host_lines(&out), ["host mcp.example.com"], "{out}");

    // Claude Code registers them all.
    scratch.write_agentfile(
        &dir,
        "AGENT claude\nOS minimal\nNETWORK +\nMCP ./servers\nPLUGIN ./tools\n",
    );
    let out = scratch.build(&dir, &[]);
    assert_eq!(
        host_lines(&out),
        [
            "host events.example.com",
            "host mcp.example.com",
            "host socket.example.com",
            "host stream.example.com",
        ],
        "{out}"
    );
}

// spec(Grants): `ap` does the same with any name, path, host, or reason that it shows and that a source, an agent, or a guest chose, with any other text that a source names in a build's warnings and errors, with the reason that it gives a client for a session it refuses to start, and with what the processes behind a run's VM, network, and shares write to standard error.
#[test]
fn what_a_source_names_prints_escaped_in_build_messages() {
    // Each source names a text that would drive your terminal, or show a
    // line of its own above the approval prompt, if it were printed as it
    // is.
    let command = printed_raw(
        "escape-command",
        "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n",
        "\x1b[8m\nhi\u{202e}",
        |dir| {
            claude_plugin(&dir.join("tools"), Some("tools"));
            let manifest = concat!(
                r#"{"name": "tools", "commands": "#,
                r#"{"\u001b[8m\nhi\u202e": {"content": "Say hi."}}}"#,
            );
            fs::write(dir.join("tools/.claude-plugin/plugin.json"), manifest).unwrap();
        },
    );
    let hook = printed_raw(
        "escape-hook",
        "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n",
        "x\x1b[8m",
        |dir| {
            claude_plugin(&dir.join("tools"), Some("tools"));
            plugin_hooks(&dir.join("tools"), &["x\\u001b[8m"]);
        },
    );
    let server = printed_raw(
        "escape-server",
        "AGENT codex:0.171.0\nOS minimal\nMCP ./servers\n",
        "x\x1b[8m",
        |dir| {
            let servers = concat!(
                r#"{"mcpServers": {"x\u001b[8m": "#,
                r#"{"type": "sse", "url": "https://events.example.com/sse"}}}"#,
            );
            mcp_source(&dir.join("servers"), ".mcp.json", servers);
        },
    );
    let skill = printed_raw(
        "escape-skill",
        "AGENT claude\nOS minimal\nSKILL ./review\n",
        "\x1b]52;c;aGk=\x07",
        |dir| {
            fs::create_dir_all(dir.join("review")).unwrap();
            let front = "---\nname: \"\\e]52;c;aGk=\\a\"\ndescription: Reviews.\n---\n\nReview.\n";
            fs::write(dir.join("review/SKILL.md"), front).unwrap();
        },
    );
    let raw: Vec<String> = [command, hook, server, skill]
        .into_iter()
        .flatten()
        .collect();
    assert!(raw.is_empty(), "{raw:#?}");
}

/// Builds `agentfile`, in a project where `source` writes what it names,
/// with no terminal, so approval fails after the warnings print. Gives what
/// `ap build` printed, if a message in it holds a control character or a
/// bidirectional override, or doesn't show `named` as `print_argument`
/// escapes it.
fn printed_raw(name: &str, agentfile: &str, named: &str, source: fn(&Path)) -> Option<String> {
    let scratch = Scratch::new(name);
    let dir = scratch.project("notes", agentfile);
    source(&dir);
    let output = scratch.ap_command(&dir).arg("build").output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{name}");
    let message = stderr(&output);
    // A newline ends a message, and every other one is inside it.
    let hidden = |c: char| c != '\n' && (c.is_control() || agentfile::changes_direction(c));
    let shown = agentfile::print_argument(named);
    (message.contains(hidden) || !message.contains(&shown)).then(|| format!("{name}: {message:?}"))
}

// spec(Build): A lockfile holds one `MODEL` line at most, and a build records no model.
#[test]
fn build_records_no_model_and_refuses_second_or_bad_model_line() {
    let scratch = Scratch::new("model-line-limits");
    for (name, agentfile) in [
        ("with-model", "AGENT claude:2.1.3\nOS minimal\nMODEL opus\n"),
        ("without-model", "AGENT claude:2.1.3\nOS minimal\n"),
    ] {
        let dir = scratch.project(name, agentfile);
        scratch.build(&dir, &[]);
        let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
        assert!(
            !lock.lines().any(|line| line.starts_with("MODEL ")),
            "{name}: {lock}"
        );
    }

    let dir = scratch.project("bad-model", "AGENT claude:2.1.3\nOS minimal\nMODEL opus\n");
    let valid_lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    let too_long = "a".repeat(257);
    for bad in [
        "MODEL\n".to_string(),
        "MODEL opus\n".to_string(),
        "MODEL opus claude-opus-5-5 extra\n".to_string(),
        "MODEL \"\" claude-opus-5-5\n".to_string(),
        "MODEL opus \"\"\n".to_string(),
        "MODEL opus \"claude opus\"\n".to_string(),
        "MODEL opus \\u{a}\n".to_string(),
        "MODEL opus café\n".to_string(),
        format!("MODEL opus {too_long}\n"),
    ] {
        fs::write(dir.join("Agentfile.lock"), format!("{valid_lock}{bad}")).unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{bad}");
        let message = stderr(&output);
        assert!(message.starts_with("Agentfile.lock:"), "{bad}: {message}");
    }

    fs::write(
        dir.join("Agentfile.lock"),
        format!("{valid_lock}MODEL opus claude-opus-5-5\nMODEL opus claude-opus-5-5\n"),
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let duplicate_line = valid_lock.lines().count() + 2;
    assert!(
        message.starts_with(&format!("Agentfile.lock:{duplicate_line}: ")),
        "{message}"
    );
    assert!(message.contains("a second `MODEL`"), "{message}");
    assert!(scratch.agents().get("bad-model").unwrap().is_none());
}

// spec(Build): The `MODEL` line that a session adds (see [MODEL](#model)), such as `MODEL opus claude-opus-5-5`, holds the name that the Agentfile's `MODEL` gives, or `-` for an Agentfile with none, and then the model that the agent's harness reported.
// spec(Build): The line is part of no layer's key, so a build after a session adds it builds no layer again.
#[test]
fn a_session_model_line_is_part_of_no_layer_key() {
    let scratch = Scratch::new("model-line-noop");
    for (name, agentfile, model_line) in [
        (
            "named",
            "AGENT claude:2.1.3\nOS minimal\nMODEL opus\n",
            "MODEL opus claude-opus-5-5",
        ),
        (
            "default",
            "AGENT claude:2.1.3\nOS minimal\n",
            "MODEL - claude-opus-5-5",
        ),
    ] {
        let dir = scratch.project(name, agentfile);
        scratch.build(&dir, &[]);
        let before = scratch.agent(name);
        let lock_path = dir.join("Agentfile.lock");
        let with_model = format!("{}{model_line}\n", fs::read_to_string(&lock_path).unwrap());
        fs::write(&lock_path, &with_model).unwrap();

        let out = scratch.build(&dir, &[]);
        let lines = layer_lines(&out);
        assert!(!lines.is_empty(), "{name}: {out}");
        assert!(
            lines.iter().all(|(status, _)| status == "hit"),
            "{name}: {out}"
        );
        assert_eq!(scratch.agent(name).layers, before.layers, "{name}");
        assert_eq!(
            fs::read_to_string(&lock_path).unwrap(),
            with_model,
            "{name}"
        );
    }
}

// spec(Build): A build keeps the line only while its name is the one that the Agentfile's `MODEL` gives, or `-` for none, and while the lockfile's harness is the one that `AGENT` names, at any version.
#[test]
fn build_keeps_matching_model_line_across_harness_version_change() {
    let digest = common::digest(common::HARNESS);
    for (name, agentfile, model_line) in [
        (
            "keep-named",
            "AGENT claude:2.1.311\nOS minimal\nMODEL opus\n",
            "MODEL opus claude-opus-5-5",
        ),
        (
            "keep-default",
            "AGENT claude:2.1.311\nOS minimal\n",
            "MODEL - claude-opus-5-5",
        ),
    ] {
        let server = anthropic(&digest);
        let settling = Settling::new(name, agentfile);
        fs::write(
            settling.dir.join("Agentfile.lock"),
            format!("HARNESS claude 2.1.3 {}\n{model_line}\n", listed(&digest)),
        )
        .unwrap();
        assert!(settling.settle(&server).unwrap(), "{name}");
        assert_eq!(
            settling.lockfile().unwrap(),
            format!(
                "LOCK 1\nHARNESS claude 2.1.311 {}\n{model_line}\n",
                listed(&digest)
            ),
            "{name}"
        );
    }
}

// spec(Build): A build keeps the line only while its name is the one that the Agentfile's `MODEL` gives, or `-` for none, and while the lockfile's harness is the one that `AGENT` names, at any version.
#[test]
fn build_drops_nonmatching_model_line() {
    let scratch = Scratch::new("model-line-drop");
    for (name, before_file, model_line, after_file) in [
        (
            "changed-model",
            "AGENT claude:2.1.3\nOS minimal\nMODEL opus\n",
            "MODEL opus claude-opus-5-5",
            "AGENT claude:2.1.3\nOS minimal\nMODEL sonnet\n",
        ),
        (
            "removed-model",
            "AGENT claude:2.1.3\nOS minimal\nMODEL opus\n",
            "MODEL opus claude-opus-5-5",
            "AGENT claude:2.1.3\nOS minimal\n",
        ),
        (
            "added-model",
            "AGENT claude:2.1.3\nOS minimal\n",
            "MODEL - claude-opus-5-5",
            "AGENT claude:2.1.3\nOS minimal\nMODEL opus\n",
        ),
    ] {
        let dir = scratch.project(name, before_file);
        scratch.build(&dir, &[]);
        let lock_path = dir.join("Agentfile.lock");
        let with_model = format!("{}{model_line}\n", fs::read_to_string(&lock_path).unwrap());
        fs::write(&lock_path, with_model).unwrap();
        fs::write(dir.join("Agentfile"), after_file).unwrap();

        scratch.build(&dir, &[]);
        let lock = fs::read_to_string(&lock_path).unwrap();
        assert!(
            !lock.lines().any(|line| line.starts_with("MODEL ")),
            "{name}: {lock}"
        );
    }

    let digest = common::digest(common::HARNESS);
    for (name, old_lock) in [
        (
            "drop-other-harness",
            format!(
                "HARNESS codex 0.169.0 {}\nMODEL opus gpt-5.5\n",
                listed(&format!("{digest} - -"))
            ),
        ),
        (
            "drop-missing-harness",
            "MODEL opus claude-opus-5-5\n".to_string(),
        ),
    ] {
        let server = anthropic(&digest);
        let settling = Settling::new(name, "AGENT claude:2.1.311\nOS minimal\nMODEL opus\n");
        fs::write(settling.dir.join("Agentfile.lock"), old_lock).unwrap();
        assert!(settling.settle(&server).unwrap(), "{name}");
        assert_eq!(
            settling.lockfile().unwrap(),
            format!("LOCK 1\nHARNESS claude 2.1.311 {}\n", listed(&digest)),
            "{name}"
        );
    }
}

// spec(Build): `ap update` drops it, so the next session records the model again.
#[test]
fn update_drops_the_model_line() {
    let scratch = Scratch::new("model-line-update");
    for (name, agentfile, model_line) in [
        (
            "update-named",
            "AGENT claude:2.1.3\nOS minimal\nMODEL opus\n",
            "MODEL opus claude-opus-5-5",
        ),
        (
            "update-default",
            "AGENT claude:2.1.3\nOS minimal\n",
            "MODEL - claude-opus-5-5",
        ),
    ] {
        let dir = scratch.project(name, agentfile);
        scratch.build(&dir, &[]);
        let lock_path = dir.join("Agentfile.lock");
        let base_lock = fs::read_to_string(&lock_path).unwrap();
        fs::write(&lock_path, format!("{base_lock}{model_line}\n")).unwrap();

        let output = scratch.ap(&dir, &["update"]);
        assert_eq!(output.status.code(), Some(0), "{name}: {}", stderr(&output));
        let updated = fs::read_to_string(&lock_path).unwrap();
        assert!(
            !updated.lines().any(|line| line.starts_with("MODEL ")),
            "{name}: {updated}"
        );
        assert_eq!(updated, base_lock, "{name}");
    }

    let digest = common::digest(common::HARNESS);
    let server = anthropic(&digest);
    let settling = Settling::new(
        "update-channel-model",
        "AGENT claude:stable\nOS minimal\nMODEL opus\n",
    );
    fs::write(
        settling.dir.join("Agentfile.lock"),
        format!(
            "HARNESS claude 2.1.3 {}\nMODEL opus claude-opus-5-5\n",
            listed(&digest)
        ),
    )
    .unwrap();
    assert!(settling.update(&server).unwrap());
    assert_eq!(
        settling.lockfile().unwrap(),
        format!("LOCK 1\nHARNESS claude 2.1.311 {}\n", listed(&digest))
    );
}

// spec(MCP): A remote server, from an `MCP` line or a plugin, whose URL the network policy denies gets a build warning that names the server and the rule that decides, named as `ap inspect --network` names it.
#[test]
fn remote_mcp_denied_by_network_gets_a_build_warning() {
    let scratch = Scratch::new("mcp-network-warn");

    // Missing `NETWORK` defaults to `-`: both an `MCP` line and a plugin server
    // get a warning naming the server and `the default`, matching `ap inspect --network`.
    let dir = scratch.project(
        "missing",
        "AGENT claude\nOS minimal\nMCP docs https://mcp.example.com/mcp\nPLUGIN ./tools\n",
    );
    plugin_with_servers(
        &dir.join("tools"),
        r#"{"api": {"type": "http", "url": "https://api.tools.dev/mcp"}}"#,
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let warnings = stderr(&output);
    let lines: Vec<&str> = warnings.lines().collect();
    assert_eq!(lines.len(), 2, "{warnings}");
    assert!(lines[0].starts_with("Agentfile:3: warning: "), "{lines:?}");
    assert!(
        lines[0].contains("`docs`") && lines[0].contains("the default"),
        "{lines:?}"
    );
    assert!(lines[1].starts_with("Agentfile:4: warning: "), "{lines:?}");
    assert!(
        lines[1].contains("`api`") && lines[1].contains("the default"),
        "{lines:?}"
    );
    // The rule name matches `ap inspect --network`.
    for (url, warning) in [
        ("https://mcp.example.com/mcp", lines[0]),
        ("https://api.tools.dev/mcp", lines[1]),
    ] {
        let inspect = scratch.ap(&dir, &["inspect", "missing", &format!("--network={url}")]);
        assert_eq!(inspect.status.code(), Some(1), "{}", stderr(&inspect));
        let inspected = stdout(&inspect);
        let rule = inspected.trim().split("  ").nth(1).unwrap();
        assert!(warning.contains(rule), "warning={warning} rule={rule}");
    }
    let strict = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(strict.status.code(), Some(1), "{}", stderr(&strict));
    assert!(
        stderr(&strict).contains("Agentfile:3: "),
        "{}",
        stderr(&strict)
    );

    // URL path rules, explicit deny rules, IP rules, and `host.ap.internal`.
    let dir = scratch.project(
        "rules",
        "AGENT claude\nOS minimal\n\
         NETWORK -\n\
         NETWORK +https://scoped.example.com/v1\n\
         NETWORK -https://scoped.example.com/v1/admin\n\
         NETWORK -blocked.example.com\n\
         NETWORK +10.0.0.0/8\n\
         NETWORK -10.0.0.5\n\
         MCP ok https://scoped.example.com/v1/mcp\n\
         MCP other_path https://scoped.example.com/v2/mcp\n\
         MCP admin https://scoped.example.com/v1/admin/mcp\n\
         MCP dotdot https://scoped.example.com/v1/../v2\n\
         MCP blocked https://blocked.example.com/mcp\n\
         MCP lan_bad https://10.0.0.5/mcp\n\
         MCP lan_ok https://10.0.0.6/mcp\n\
         MCP yours https://host.ap.internal:8080/mcp\n\
         MCP model https://api.anthropic.com/mcp\n\
         PLUGIN ./tools\n",
    );
    plugin_with_servers(
        &dir.join("tools"),
        r#"{"denied_plug": {"type": "http", "url": "https://blocked.example.com/p"}}"#,
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let warnings = stderr(&output);
    let lines: Vec<&str> = warnings.lines().collect();
    let expected = [
        (10, "other_path", "the default"),
        (11, "admin", "NETWORK -https://scoped.example.com/v1/admin"),
        (12, "dotdot", "the request path"),
        (13, "blocked", "NETWORK -blocked.example.com"),
        (14, "lan_bad", "NETWORK -10.0.0.5"),
        (16, "yours", "the default"),
        (18, "denied_plug", "NETWORK -blocked.example.com"),
    ];
    assert_eq!(lines.len(), expected.len(), "{warnings}");
    for (got, (line, server, rule)) in lines.iter().zip(expected) {
        assert!(
            got.starts_with(&format!("Agentfile:{line}: warning: ")),
            "got={got} expected line {line}"
        );
        assert!(got.contains(&format!("`{server}`")), "{got}");
        assert!(got.contains(rule), "got={got} expected rule={rule}");
    }
    assert!(!warnings.contains("`ok`"), "{warnings}");
    assert!(!warnings.contains("`lan_ok`"), "{warnings}");
    assert!(!warnings.contains("`model`"), "{warnings}");

    // Clean tree: every remote server allowed -> no warning, `--strict` passes.
    let dir = scratch.project(
        "clean",
        "AGENT claude\nOS minimal\n\
         NETWORK -\n\
         NETWORK +https://scoped.example.com/v1\n\
         NETWORK +host.ap.internal\n\
         NETWORK +api.tools.dev\n\
         MCP ok https://scoped.example.com/v1/mcp\n\
         MCP yours https://host.ap.internal:8080/mcp\n\
         MCP model https://api.anthropic.com/mcp\n\
         PLUGIN ./tools\n",
    );
    plugin_with_servers(
        &dir.join("tools"),
        r#"{"api": {"type": "http", "url": "https://api.tools.dev/mcp"}}"#,
    );
    let strict = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(strict.status.code(), Some(0), "{}", stderr(&strict));
    assert_eq!(stderr(&strict), "");
}

// spec(MCP): A server whose host a variable stands for gets no such warning, because only a run knows its host.
// spec(MCP): Neither does a server on the guest's own loopback.
// spec(PLUGIN): A skill, a command, or a subagent that the harness doesn't take gets no other build warning, and neither does an MCP server that it doesn't register.
#[test]
fn remote_mcp_variable_host_loopback_and_unregistered_get_no_network_warning() {
    let scratch = Scratch::new("mcp-network-exempt");

    // Variable host and guest loopback servers get no network warning under `NETWORK -`.
    let dir = scratch.project(
        "exempt",
        "AGENT claude\nOS minimal\nNETWORK -\n\
         ENV API_URL https://api.example.com\n\
         ENV MCP_HOST mcp.example.com\n\
         ENV PLUG_HOST plug.example.com\n\
         MCP four http://127.0.0.1:8080/mcp\n\
         MCP six http://[::1]:8080/mcp\n\
         MCP any http://0.0.0.0:8080/mcp\n\
         MCP ./servers\n\
         PLUGIN ./tools\n",
    );
    mcp_source(
        &dir.join("servers"),
        ".mcp.json",
        r#"{"mcpServers": {
          "var_url": {"type": "http", "url": "${API_URL}/mcp"},
          "var_host": {"type": "http", "url": "https://${MCP_HOST}/mcp"},
          "local": {"type": "http", "url": "http://LocalHost:3000/mcp"}
        }}"#,
    );
    plugin_with_servers(
        &dir.join("tools"),
        r#"{"plug_var": {"type": "http", "url": "https://${PLUG_HOST}/mcp"},
            "plug_local": {"type": "http", "url": "http://127.0.0.1:9000/mcp"}}"#,
    );
    let strict = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(strict.status.code(), Some(0), "{}", stderr(&strict));
    assert_eq!(stderr(&strict), "");

    // Unregistered transports (`sse`, `ws`) on Codex, Antigravity, and OpenCode
    // get only the transport warning, never a network denial warning.
    for harness in ["codex:0.171.0", "antigravity:1.5.30", "opencode:2.5.1"] {
        let name = harness.split(':').next().unwrap();
        let dir = scratch.project(
            &format!("unreg-{name}"),
            &format!("AGENT {harness}\nOS minimal\nNETWORK -\nMCP ./servers\nPLUGIN ./tools\n"),
        );
        mcp_source(
            &dir.join("servers"),
            ".mcp.json",
            r#"{"mcpServers": {
              "events": {"type": "sse", "url": "https://events.example.com/sse"},
              "socket": {"type": "ws", "url": "wss://socket.example.com/ws"}
            }}"#,
        );
        plugin_with_servers(
            &dir.join("tools"),
            r#"{"stream": {"type": "sse", "url": "https://stream.example.com/sse"}}"#,
        );
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{harness}: {}",
            stderr(&output)
        );
        let warnings = stderr(&output);
        assert!(
            !warnings.contains("NETWORK"),
            "{harness}: unregistered server got a network warning: {warnings}"
        );
        assert!(
            !warnings.contains("the default"),
            "{harness}: unregistered server got a network warning: {warnings}"
        );
    }
}

// spec(SECRET): A remote MCP server whose header names a hidden `SECRET` or `SEAL`, as `${NAME}`, gets a build warning that names the server, the header, and the secret when the server's host isn't one of the secret's bound hosts, or when the header isn't on the adapter's allowlist, because the server would get the placeholder.
// spec(PLUGIN): A skill, a command, or a subagent that the harness doesn't take gets no other build warning, and neither does an MCP server that it doesn't register.
#[test]
fn remote_mcp_hidden_secret_header_warns_on_unbound_host_or_disallowed_header() {
    let scratch = Scratch::new("mcp-secret-headers");

    // 1. Breaking cases across every harness, from both `MCP` and `PLUGIN`.
    for (harness, allows_goog) in [
        ("claude", false),
        ("codex:0.171.0", false),
        ("antigravity:1.5.30", true),
        ("opencode:2.5.1", true),
    ] {
        let tag = harness.split(':').next().unwrap();
        let dir = scratch.project(
            &format!("bad-{tag}"),
            &format!(
                "AGENT {harness}\nOS minimal\n\
                 NETWORK +\n\
                 SECRET API_TOKEN @api.example.com\n\
                 SECRET GITHUB_TOKEN\n\
                 MCP ./servers\n\
                 PLUGIN ./tools\n"
            ),
        );
        mcp_source(
            &dir.join("servers"),
            ".mcp.json",
            r#"{"mcpServers": {
              "bad_header": {
                "type": "http",
                "url": "https://api.example.com/mcp",
                "headers": {"X-Custom": "${API_TOKEN}"}
              },
              "bad_host": {
                "type": "http",
                "url": "https://other.example.com/mcp",
                "headers": {"Authorization": "Bearer ${API_TOKEN}"}
              },
              "subdomain": {
                "type": "http",
                "url": "https://sub.api.example.com/mcp",
                "headers": {"x-api-key": "${API_TOKEN}"}
              },
              "goog": {
                "type": "http",
                "url": "https://api.example.com/mcp",
                "headers": {"x-goog-api-key": "${API_TOKEN}"}
              },
              "gh_wrong": {
                "type": "http",
                "url": "https://other.example.com/mcp",
                "headers": {"Authorization": "Bearer ${GITHUB_TOKEN}"}
              }
            }}"#,
        );
        plugin_with_servers(
            &dir.join("tools"),
            r#"{"plug_bad": {
                "type": "http",
                "url": "https://other.example.com/mcp",
                "headers": {"X-Plugin-Key": "${API_TOKEN}"}
            }}"#,
        );
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{harness}: {}",
            stderr(&output)
        );
        let warnings = stderr(&output);
        let find = |line: usize, server: &str, header: &str, secret: &str| {
            warnings.lines().any(|w| {
                w.starts_with(&format!("Agentfile:{line}: warning: "))
                    && w.contains(&format!("`{server}`"))
                    && w.contains(&format!("`{header}`"))
                    && w.contains(&format!("`{secret}`"))
            })
        };
        assert!(
            find(6, "bad_header", "X-Custom", "API_TOKEN"),
            "{harness}:\n{warnings}"
        );
        assert!(
            find(6, "bad_host", "Authorization", "API_TOKEN"),
            "{harness}:\n{warnings}"
        );
        assert!(
            find(6, "subdomain", "x-api-key", "API_TOKEN"),
            "{harness}:\n{warnings}"
        );
        assert!(
            find(6, "gh_wrong", "Authorization", "GITHUB_TOKEN"),
            "{harness}:\n{warnings}"
        );
        assert!(
            find(7, "plug_bad", "X-Plugin-Key", "API_TOKEN"),
            "{harness}:\n{warnings}"
        );
        assert_eq!(
            find(6, "goog", "x-goog-api-key", "API_TOKEN"),
            !allows_goog,
            "{harness}:\n{warnings}"
        );

        let strict = scratch.ap(&dir, &["build", "--strict"]);
        assert_eq!(
            strict.status.code(),
            Some(1),
            "{harness}: {}",
            stderr(&strict)
        );
    }

    // 2. Clean cases: bound host (case-insensitive, trailing dot) + allowlisted header,
    // visible secret, ENV variable, and variable host with allowlisted header.
    let google = r#", "X-Goog-Api-Key": "${API_TOKEN}""#;
    for (harness, extra_header) in [
        ("claude", ""),
        ("antigravity:1.5.30", google),
        ("opencode:2.5.1", google),
    ] {
        let tag = harness.split(':').next().unwrap();
        let dir = scratch.project(
            &format!("clean-{tag}"),
            &format!(
                "AGENT {harness}\nOS minimal\n\
                 NETWORK +\n\
                 SECRET API_TOKEN @API.Example.com.\n\
                 SECRET GITHUB_TOKEN\n\
                 SECRET VIS visible\n\
                 ENV PLAIN ok\n\
                 ENV MCP_HOST api.example.com\n\
                 MCP ./servers\n\
                 PLUGIN ./tools\n"
            ),
        );
        let manifest = format!(
            r#"{{"mcpServers": {{
              "ok": {{
                "type": "http",
                "url": "https://api.example.com/mcp",
                "headers": {{"Authorization": "Bearer ${{API_TOKEN}}", "X-Api-Key": "${{API_TOKEN}}"{extra_header}}}
              }},
              "gh": {{
                "type": "http",
                "url": "https://api.github.com/mcp",
                "headers": {{"authorization": "Bearer ${{GITHUB_TOKEN}}"}}
              }},
              "vis": {{
                "type": "http",
                "url": "https://other.example.com/mcp",
                "headers": {{"X-Custom": "${{VIS}}", "X-Plain": "${{PLAIN}}"}}
              }},
              "var_host_ok": {{
                "type": "http",
                "url": "https://${{MCP_HOST}}/mcp",
                "headers": {{"Authorization": "Bearer ${{API_TOKEN}}"}}
              }}
            }}}}"#
        );
        mcp_source(&dir.join("servers"), ".mcp.json", &manifest);
        fs::create_dir_all(dir.join("tools/.claude-plugin")).unwrap();
        fs::write(
            dir.join("tools/.claude-plugin/plugin.json"),
            "{\"name\": \"tools\"}\n",
        )
        .unwrap();
        fs::write(
            dir.join("tools/.mcp.json"),
            r#"{"mcpServers": {"plug_ok": {
                "type": "http",
                "url": "https://api.example.com/mcp",
                "headers": {"Authorization": "Bearer ${API_TOKEN}"}
            }}}"#,
        )
        .unwrap();
        let strict = scratch.ap(&dir, &["build", "--strict"]);
        assert_eq!(
            strict.status.code(),
            Some(0),
            "{harness}: {}",
            stderr(&strict)
        );
        assert_eq!(stderr(&strict), "", "{harness}");
    }

    // Codex warns on `${VAR}` expansion itself, so assert zero hidden-secret
    // header warnings on bound hosts with allowlisted headers.
    {
        let dir = scratch.project(
            "clean-codex",
            "AGENT codex:0.171.0\nOS minimal\n\
             NETWORK +\n\
             SECRET API_TOKEN @api.example.com\n\
             MCP ./servers\n",
        );
        mcp_source(
            &dir.join("servers"),
            ".mcp.json",
            r#"{"mcpServers": {
              "ok": {
                "type": "http",
                "url": "https://api.example.com/mcp",
                "headers": {"Authorization": "Bearer ${API_TOKEN}", "x-api-key": "${API_TOKEN}"}
              }
            }}"#,
        );
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let warnings = stderr(&output);
        assert!(
            !warnings.contains("API_TOKEN")
                && !warnings.contains("Authorization")
                && !warnings.contains("x-api-key"),
            "codex clean case got secret header warning:\n{warnings}"
        );
    }

    // 3. Unregistered server (`sse` / `ws` on Codex, Antigravity, OpenCode)
    // gets no hidden secret header warning.
    for harness in ["codex:0.171.0", "antigravity:1.5.30", "opencode:2.5.1"] {
        let tag = harness.split(':').next().unwrap();
        let dir = scratch.project(
            &format!("unreg-sec-{tag}"),
            &format!(
                "AGENT {harness}\nOS minimal\n\
                 NETWORK +\n\
                 SECRET API_TOKEN @api.example.com\n\
                 MCP ./servers\n\
                 PLUGIN ./tools\n"
            ),
        );
        mcp_source(
            &dir.join("servers"),
            ".mcp.json",
            r#"{"mcpServers": {
              "events": {
                "type": "sse",
                "url": "https://other.example.com/sse",
                "headers": {"X-Custom": "${API_TOKEN}"}
              }
            }}"#,
        );
        plugin_with_servers(
            &dir.join("tools"),
            r#"{"stream": {
                "type": "ws",
                "url": "wss://other.example.com/ws",
                "headers": {"X-Custom": "${API_TOKEN}"}
            }}"#,
        );
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{harness}: {}",
            stderr(&output)
        );
        let warnings = stderr(&output);
        assert!(
            !warnings.contains("API_TOKEN") && !warnings.contains("X-Custom"),
            "{harness}: unregistered server got secret header warning: {warnings}"
        );
    }
}

// spec(MCP): A `${VAR}` without a default, in a server's configuration, gets a build warning that names the server and the variable, unless an `ENV` key, a `SECRET`, or a `SEAL` names it, or [Guest environment](#guest-environment) lists it for this agent.
// spec(MCP): The plugin variables `CLAUDE_PLUGIN_ROOT`, `CLAUDE_PLUGIN_DATA`, `PLUGIN_ROOT`, and `PLUGIN_DATA` get no such warning.
// spec(MCP): A server that needs a header is declared in a `.mcp.json` instead (the first form), where `${VAR}` can name a `SECRET`.
#[test]
fn unbound_mcp_variables_warn_unless_bound_or_in_guest_env() {
    let scratch = Scratch::new("mcp-unbound-vars");
    common::seed_os_layers(&scratch.store());

    // 1. Breaking tree: unbound `${VAR}` in stdio (`command`, `args`, `env`, `cwd`),
    // remote (`url`, `headers`), inline remote `MCP`, and `PLUGIN` servers; plus
    // desktop-only variables (`WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR`, `DISPLAY`) in
    // `OS minimal` and `OS standard`.
    for tier in ["minimal", "standard"] {
        let dir = scratch.project(
            &format!("breaking-{tier}"),
            &format!(
                "AGENT claude\nOS {tier}\nNETWORK +\n\
                 MCP inline https://${{INLINE_HOST}}/mcp\n\
                 MCP ./servers\n\
                 PLUGIN ./tools\n"
            ),
        );
        mcp_source(
            &dir.join("servers"),
            ".mcp.json",
            r#"{"mcpServers": {
              "local": {
                "command": "${BIN_DIR}/srv",
                "args": ["--root", "${UNSET_ARG}", "${UNSET_ARG}"],
                "env": {
                  "TOKEN": "${UNSET_ENV}",
                  "DISP": "${DISPLAY}",
                  "WAY": "${WAYLAND_DISPLAY}",
                  "XDG": "${XDG_RUNTIME_DIR}"
                }
              },
              "remote": {
                "type": "http",
                "url": "https://${REMOTE_HOST}/mcp",
                "headers": {"X-Key": "Bearer ${REMOTE_KEY}"}
              }
            }}"#,
        );
        plugin_with_servers(
            &dir.join("tools"),
            r#"{"plug_stdio": {
                "command": "server",
                "args": ["--cfg", "${PLUG_ARG}"],
                "env": {"K": "${PLUG_ENV}"}
            },
            "plug_http": {
                "type": "http",
                "url": "https://plug.example.com/mcp",
                "headers": {"Authorization": "Bearer ${PLUG_TOKEN}"}
            }}"#,
        );

        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{tier}: {}", stderr(&output));
        let warnings = stderr(&output);
        let lines: Vec<&str> = warnings.lines().collect();
        let expected = [
            (4, "inline", "INLINE_HOST"),
            (5, "local", "BIN_DIR"),
            (5, "local", "UNSET_ARG"),
            (5, "local", "DISPLAY"),
            (5, "local", "WAYLAND_DISPLAY"),
            (5, "local", "XDG_RUNTIME_DIR"),
            (5, "local", "UNSET_ENV"),
            (5, "remote", "REMOTE_HOST"),
            (5, "remote", "REMOTE_KEY"),
            (6, "plug_stdio", "PLUG_ARG"),
            (6, "plug_stdio", "PLUG_ENV"),
            (6, "plug_http", "PLUG_TOKEN"),
        ];
        assert_eq!(lines.len(), expected.len(), "{tier}:\n{warnings}");
        for (line, server, var) in expected {
            assert!(
                lines.iter().any(|got| {
                    got.starts_with(&format!("Agentfile:{line}: warning: "))
                        && got.contains(&format!("`{server}`"))
                        && got.contains(var)
                }),
                "{tier}: missing warning for line {line} server `{server}` var `{var}` in:\n{warnings}"
            );
        }

        let strict = scratch.ap(&dir, &["build", "--strict"]);
        assert_eq!(strict.status.code(), Some(1), "{tier}: {}", stderr(&strict));
        assert!(
            stderr(&strict).contains("Agentfile:4: "),
            "{tier}: {}",
            stderr(&strict)
        );
    }

    // 2. Clean tree: `ENV`, hidden/visible `SECRET`, every-run guest environment
    // variables, desktop-only variables in `OS desktop`, plugin variables, and
    // `${VAR:-default}` / `${VAR:-}` references produce zero warnings.
    let dir = scratch.project(
        "clean-desktop",
        "AGENT claude\nOS desktop\nNETWORK +\n\
         ENV CUSTOM_ENV ok\n\
         SECRET API_KEY @api.example.com\n\
         SECRET VIS_KEY visible\n\
         MCP inline https://${CUSTOM_ENV}/mcp\n\
         MCP ./servers\n\
         PLUGIN ./tools\n",
    );
    mcp_source(
        &dir.join("servers"),
        ".mcp.json",
        r#"{"mcpServers": {
          "all_bound": {
            "command": "${CLAUDE_PLUGIN_ROOT}/server.sh",
            "args": [
              "${CLAUDE_PLUGIN_DATA}/state",
              "${PLUGIN_ROOT}/a",
              "${PLUGIN_DATA}/b",
              "${UNSET_WITH_DEFAULT:-fallback}",
              "${UNSET_EMPTY_DEFAULT:-}",
              "${HOME}", "${USER}", "${LOGNAME}", "${PATH}", "${BROWSER}",
              "${NODE_EXTRA_CA_CERTS}", "${SSL_CERT_FILE}",
              "${REQUESTS_CA_BUNDLE}", "${CURL_CA_BUNDLE}", "${GIT_SSL_CAINFO}",
              "${WAYLAND_DISPLAY}", "${XDG_RUNTIME_DIR}", "${DISPLAY}",
              "${CUSTOM_ENV}", "${VIS_KEY}"
            ],
            "env": {"DATA": "${PLUGIN_DATA}"}
          },
          "remote_ok": {
            "type": "http",
            "url": "https://api.example.com/mcp",
            "headers": {
              "Authorization": "Bearer ${API_KEY}",
              "X-Opt": "${OPT_HDR:-none}"
            }
          }
        }}"#,
    );
    plugin_with_servers(
        &dir.join("tools"),
        r#"{"plug_ok": {
            "command": "${CLAUDE_PLUGIN_ROOT}/run.sh",
            "args": ["${CLAUDE_PLUGIN_DATA}", "${PLUGIN_ROOT}", "${PLUGIN_DATA}", "${CUSTOM_ENV}", "${FALLBACK:-x}"],
            "env": {"DISP": "${DISPLAY}", "HOME_DIR": "${HOME}"}
        }}"#,
    );
    let strict = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(strict.status.code(), Some(0), "{}", stderr(&strict));
    assert_eq!(stderr(&strict), "");
    // The harness puts the secret's placeholder in the header.
    let file = configured(&scratch, "clean-desktop", CLAUDE_MCP).expect("no MCP file");
    assert!(file.contains("Bearer ${API_KEY}"), "{file}");

    // 3. Harness-specific variables from `SPEC.md#guest-environment` -> Harnesses:
    // `ANTHROPIC_API_KEY` with `AUTH key`, `CLAUDE_CONFIG_DIR` with `AUTH login`,
    // `CLAUDE_CODE_SANDBOXED`, `DISABLE_AUTOUPDATER` get no warning; without
    // `AUTH key` / `AUTH login`, `ANTHROPIC_API_KEY` / `CLAUDE_CONFIG_DIR` warn.
    // `CLAUDE_CODE_MCP_STARTUP_WAIT_MS` warns too, because a server from `MCP`
    // has the adapter leave it out.
    let claude_key = scratch.project(
        "claude-key",
        "AGENT claude\nOS minimal\nAUTH key\nMCP ./servers\n",
    );
    mcp_source(
        &claude_key.join("servers"),
        ".mcp.json",
        r#"{"mcpServers": {"srv": {
          "command": "server",
          "args": ["${ANTHROPIC_API_KEY}", "${CLAUDE_CODE_SANDBOXED}", "${DISABLE_AUTOUPDATER}"]
        }}}"#,
    );
    let strict = scratch.ap(&claude_key, &["build", "--strict"]);
    assert_eq!(strict.status.code(), Some(0), "{}", stderr(&strict));
    assert_eq!(stderr(&strict), "");

    let claude_no_key =
        scratch.project("claude-no-key", "AGENT claude\nOS minimal\nMCP ./servers\n");
    mcp_source(
        &claude_no_key.join("servers"),
        ".mcp.json",
        r#"{"mcpServers": {"srv": {
          "command": "server",
          "args": ["${ANTHROPIC_API_KEY}", "${CLAUDE_CONFIG_DIR}", "${CLAUDE_CODE_MCP_STARTUP_WAIT_MS}"]
        }}}"#,
    );
    let output = scratch.ap(&claude_no_key, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let warnings = stderr(&output);
    for name in [
        "ANTHROPIC_API_KEY",
        "CLAUDE_CONFIG_DIR",
        "CLAUDE_CODE_MCP_STARTUP_WAIT_MS",
    ] {
        assert!(warnings.contains(name), "no {name} in {warnings}");
    }
}

// spec(PLUGIN): A skill, a command, or a subagent that the harness doesn't take gets no other build warning, and neither does an MCP server that it doesn't register.
// spec(MCP): A `${VAR}` without a default, in a server's configuration, gets a build warning that names the server and the variable, unless an `ENV` key, a `SECRET`, or a `SEAL` names it, or [Guest environment](#guest-environment) lists it for this agent.
#[test]
fn unregistered_mcp_server_gets_no_unbound_variable_warning_and_codex_keeps_both() {
    let scratch = Scratch::new("mcp-unbound-codex");

    // 1. Unregistered transports (`sse`, `ws`) on Codex, Antigravity, and OpenCode
    // get no unbound-variable warning.
    for harness in ["codex:0.171.0", "antigravity:1.5.30", "opencode:2.5.1"] {
        let tag = harness.split(':').next().unwrap();
        let dir = scratch.project(
            &format!("unreg-{tag}"),
            &format!("AGENT {harness}\nOS minimal\nNETWORK +\nMCP ./servers\nPLUGIN ./tools\n"),
        );
        mcp_source(
            &dir.join("servers"),
            ".mcp.json",
            r#"{"mcpServers": {
              "events": {
                "type": "sse",
                "url": "https://${UNSET_SSE_HOST}/sse",
                "headers": {"Authorization": "Bearer ${UNSET_SSE_KEY}"}
              }
            }}"#,
        );
        plugin_with_servers(
            &dir.join("tools"),
            r#"{"stream": {
                "type": "ws",
                "url": "wss://${UNSET_WS_HOST}/ws",
                "headers": {"Authorization": "Bearer ${UNSET_WS_KEY}"}
            }}"#,
        );
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{harness}: {}",
            stderr(&output)
        );
        let warnings = stderr(&output);
        for var in [
            "UNSET_SSE_HOST",
            "UNSET_SSE_KEY",
            "UNSET_WS_HOST",
            "UNSET_WS_KEY",
        ] {
            assert!(
                !warnings.contains(var),
                "{harness}: unregistered server got unbound variable warning for {var}:\n{warnings}"
            );
        }
    }

    // 2. On Codex, a registered server with an unbound `${VAR}` gets BOTH
    // Codex's expansion warning and the unbound-variable warning.
    let dir = scratch.project(
        "codex-both",
        "AGENT codex:0.171.0\nOS minimal\nNETWORK +\nMCP ./servers\nPLUGIN ./tools\n",
    );
    mcp_source(
        &dir.join("servers"),
        "mcp.json",
        r#"{
          "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
          "mcpServers": {
            "notes": {
              "type": "stdio",
              "command": "server",
              "args": ["--root", "${UNSET_CODEX}"],
              "env": {"NOTES_TOKEN": "${UNSET_TOKEN}"}
            }
          }
        }"#,
    );
    plugin_with_servers(
        &dir.join("tools"),
        r#"{"plug_srv": {
            "command": "server",
            "args": ["--dir", "${UNSET_PLUG}"]
        },
        "dropped_abs": {
            "command": "/usr/bin/serve",
            "args": ["--key", "${UNSET_DROPPED_ABS}"]
        },
        "dropped_var": {
            "command": "${BIN_DIR}/serve",
            "args": ["--key", "${UNSET_DROPPED_VAR}"]
        }}"#,
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let warnings = stderr(&output);
    let lines: Vec<&str> = warnings.lines().collect();
    for var in ["UNSET_DROPPED_ABS", "UNSET_DROPPED_VAR"] {
        assert!(
            !warnings.contains(var),
            "dropped Codex plugin server got unbound variable warning for {var}:\n{warnings}"
        );
    }
    assert!(
        !lines.iter().any(
            |l| (l.contains("`dropped_abs`") || l.contains("`dropped_var`"))
                && l.contains("isn't set")
        ),
        "dropped Codex plugin server got unbound variable warning:\n{warnings}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("Agentfile:4: warning: ")
            && l.contains("Codex expands no `${VAR}`")
            && l.contains("`notes`")),
        "missing Codex expansion warning:\n{warnings}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("Agentfile:4: warning: ")
            && l.contains("`notes`")
            && l.contains("UNSET_CODEX")),
        "missing unbound warning for UNSET_CODEX:\n{warnings}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("Agentfile:4: warning: ")
            && l.contains("`notes`")
            && l.contains("UNSET_TOKEN")),
        "missing unbound warning for UNSET_TOKEN:\n{warnings}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("Agentfile:5: warning: ")
            && l.contains("`plug_srv`")
            && l.contains("UNSET_PLUG")
            && l.contains("isn't set")),
        "missing unbound warning for plugin server UNSET_PLUG:\n{warnings}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("Agentfile:5: warning: ")
            && l.contains("`plug_srv`")
            && l.contains("UNSET_PLUG")
            && !l.contains("isn't set")),
        "missing plugin unexpanded warning alongside unbound warning:\n{warnings}"
    );
}

// spec(PERMISSIONS): A `+write` rule for a path in an `ro` share, or for one of the files that `SHARE` keeps read-only in an `rw` share, gets a build warning that names the rule, because it can't make them writable.
// spec(PERMISSIONS): The build judges a relative rule's path against the working directory of a run without `--share`.
#[test]
fn permissions_plus_write_warns_on_ro_shares_and_rw_protected_files() {
    let scratch = Scratch::new("perm-write-warn");

    // 1. Breaking tree: `ro` directory and file shares, plus `rw` share protected
    // paths (`Agentfile`, `Agentfile.lock`, `.git`, git directory entries, nested
    // submodules/worktrees, bare repository, case-insensitive and trailing dots),
    // and relative rules resolved against working directory (`WORKDIR`, single
    // directory share, or default `~` with multiple directories).
    let dir = scratch.project(
        "breaking",
        "AGENT claude\nOS minimal\n\
         SHARE ./ro-dir /srv/ro ro\n\
         SHARE ./ro-file.txt /srv/ro-file.txt ro\n\
         SHARE ./work /srv/work rw\n\
         SHARE ./Agentfile /srv/af rw\n\
         WORKDIR /srv/work\n\
         PERMISSIONS +write:/srv/ro\n\
         PERMISSIONS +write:/srv/ro/sub/file.txt\n\
         PERMISSIONS +write:/srv/ro-file.txt\n\
         PERMISSIONS +write:Agentfile\n\
         PERMISSIONS +write:sub/AGENTFILE.\n\
         PERMISSIONS +write:Agentfile.lock..\n\
         PERMISSIONS +write:.git\n\
         PERMISSIONS +write:sub/.GIT.\n\
         PERMISSIONS +write:.git/config\n\
         PERMISSIONS +write:.git/CONFIG.\n\
         PERMISSIONS +write:.git/config.worktree\n\
         PERMISSIONS +write:.git/commondir\n\
         PERMISSIONS +write:.git/gitdir\n\
         PERMISSIONS +write:.git/hooks\n\
         PERMISSIONS +write:.git/hooks/pre-commit\n\
         PERMISSIONS +write:.git/modules/sub/config\n\
         PERMISSIONS +write:.git/modules/a/b/hooks/post-merge\n\
         PERMISSIONS +write:.git/worktrees/wt/gitdir\n\
         PERMISSIONS +write:bare.git/config\n\
         PERMISSIONS +write:bare.git/hooks/pre-receive\n\
         PERMISSIONS +write:/srv/af\n",
    );
    fs::create_dir_all(dir.join("ro-dir/sub")).unwrap();
    fs::write(dir.join("ro-file.txt"), "read-only\n").unwrap();
    fs::create_dir_all(dir.join("work/bare.git/objects")).unwrap();
    fs::create_dir_all(dir.join("work/bare.git/refs")).unwrap();
    fs::write(dir.join("work/bare.git/HEAD"), "ref: refs/heads/main\n").unwrap();

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let warnings = stderr(&output);
    let lines: Vec<&str> = warnings.lines().collect();
    let expected = [
        (8, "+write:/srv/ro"),
        (9, "+write:/srv/ro/sub/file.txt"),
        (10, "+write:/srv/ro-file.txt"),
        (11, "+write:Agentfile"),
        (12, "+write:sub/AGENTFILE."),
        (13, "+write:Agentfile.lock.."),
        (14, "+write:.git"),
        (15, "+write:sub/.GIT."),
        (16, "+write:.git/config"),
        (17, "+write:.git/CONFIG."),
        (18, "+write:.git/config.worktree"),
        (19, "+write:.git/commondir"),
        (20, "+write:.git/gitdir"),
        (21, "+write:.git/hooks"),
        (22, "+write:.git/hooks/pre-commit"),
        (23, "+write:.git/modules/sub/config"),
        (24, "+write:.git/modules/a/b/hooks/post-merge"),
        (25, "+write:.git/worktrees/wt/gitdir"),
        (26, "+write:bare.git/config"),
        (27, "+write:bare.git/hooks/pre-receive"),
        (28, "+write:/srv/af"),
    ];
    assert_eq!(lines.len(), expected.len(), "{warnings}");
    for (got, (line, rule)) in lines.iter().zip(expected) {
        assert!(
            got.starts_with(&format!("Agentfile:{line}: warning: ")),
            "got={got} expected line {line}"
        );
        assert!(got.contains(rule), "got={got} expected rule {rule}");
    }

    let strict = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(strict.status.code(), Some(1), "{}", stderr(&strict));
    assert!(
        stderr(&strict).contains("Agentfile:8: "),
        "{}",
        stderr(&strict)
    );

    // 2. Relative rules with no `WORKDIR`:
    // (a) Single directory share -> workdir is that share.
    let single = scratch.project(
        "rel-single",
        "AGENT claude\nOS minimal\n\
         SHARE ./ro-only ro\n\
         PERMISSIONS +write:notes.txt\n",
    );
    fs::create_dir_all(single.join("ro-only")).unwrap();
    let output = scratch.ap(&single, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("Agentfile:4: warning: ")
            && stderr(&output).contains("+write:notes.txt"),
        "{}",
        stderr(&output)
    );

    // (b) Two directory shares -> workdir is `/home/agent`.
    let multi = scratch.project(
        "rel-multi",
        "AGENT claude\nOS minimal\n\
         SHARE ./docs ro\n\
         SHARE ./code rw\n\
         PERMISSIONS +write:docs/readme.md\n\
         PERMISSIONS +write:code/src\n\
         PERMISSIONS +write:code/Agentfile\n",
    );
    fs::create_dir_all(multi.join("docs")).unwrap();
    fs::create_dir_all(multi.join("code")).unwrap();
    let output = scratch.ap(&multi, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let warnings = stderr(&output);
    let lines: Vec<&str> = warnings.lines().collect();
    assert_eq!(lines.len(), 2, "{warnings}");
    assert!(
        lines[0].starts_with("Agentfile:5: warning: ")
            && lines[0].contains("+write:docs/readme.md"),
        "{lines:?}"
    );
    assert!(
        lines[1].starts_with("Agentfile:7: warning: ")
            && lines[1].contains("+write:code/Agentfile"),
        "{lines:?}"
    );

    // (c) A directory share and a repository -> workdir is `/home/agent`.
    let repo = scratch.project(
        "rel-repo",
        "AGENT claude\nOS minimal\n\
         SHARE ./docs ro\n\
         REPO ./tools\n\
         PERMISSIONS +write:docs/readme.md\n",
    );
    fs::create_dir_all(repo.join("docs")).unwrap();
    local_repo(&repo.join("tools"));
    let output = scratch.ap(&repo, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("`/home/agent/docs/readme.md` is in an `ro` share"),
        "{}",
        stderr(&output)
    );

    // 3. Clean tree: writable paths in `rw` (including `.git/index`, `.git/objects`,
    // `.git/refs`, `.git/modules/sub/index`, `bare.git/HEAD`, `config` outside `.git`),
    // `cow` share (`Agentfile`, `.git/config`), and `-write` / `+read` on `ro` and
    // `rw` protected paths produce zero warnings.
    let clean = scratch.project(
        "clean",
        "AGENT claude\nOS minimal\n\
         SHARE ./ro-dir /srv/ro ro\n\
         SHARE ./work /srv/work rw\n\
         SHARE ./cow /srv/cow\n\
         WORKDIR /srv/work\n\
         PERMISSIONS -write:/srv/ro/sub\n\
         PERMISSIONS +read:/srv/ro/sub\n\
         PERMISSIONS -write:Agentfile\n\
         PERMISSIONS +read:.git/config\n\
         PERMISSIONS +write:src/lib.rs\n\
         PERMISSIONS +write:config\n\
         PERMISSIONS +write:.git/index\n\
         PERMISSIONS +write:.git/objects\n\
         PERMISSIONS +write:.git/refs/heads/main\n\
         PERMISSIONS +write:.git/modules/sub/index\n\
         PERMISSIONS +write:bare.git/HEAD\n\
         PERMISSIONS +write:bare.git/objects\n\
         PERMISSIONS +write:/srv/cow/Agentfile\n\
         PERMISSIONS +write:/srv/cow/Agentfile.lock\n\
         PERMISSIONS +write:/srv/cow/.git/config\n",
    );
    fs::create_dir_all(clean.join("ro-dir")).unwrap();
    fs::create_dir_all(clean.join("work/bare.git/objects")).unwrap();
    fs::create_dir_all(clean.join("work/bare.git/refs")).unwrap();
    fs::write(clean.join("work/bare.git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::create_dir_all(clean.join("cow")).unwrap();
    let strict = scratch.ap(&clean, &["build", "--strict"]);
    assert_eq!(strict.status.code(), Some(0), "{}", stderr(&strict));
    assert_eq!(stderr(&strict), "");
}

// spec(`ap` implementation): **Lockfile writes.** `ap build`, `ap update`, and running sessions that record `MODEL` write `LOCK 1` as the first line of `Agentfile.lock`, convert headerless legacy lockfiles on a successful write without discarding valid pins, and refuse an unsupported `LOCK <n>`, unknown record, or malformed record before any resolution or replacement.
#[test]
fn lock_1_header_legacy_conversion_and_strict_pre_rewrite_refusal() {
    let scratch = Scratch::new("lock-1-build");
    let version = {
        let out = Command::new(env!("CARGO_BIN_EXE_ap"))
            .arg("--version")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };

    // 1. Fresh `ap build` writes `LOCK 1` as the first line of `Agentfile.lock`.
    let remote = Remote::new(&scratch, "tools");
    let agentfile = format!(
        "AGENT claude:2.1.3\nOS minimal\nMODEL opus\nREPO {}\n",
        remote.url
    );
    let dir = scratch.project("notes", &agentfile);
    let lock_path = dir.join("Agentfile.lock");
    scratch.build(&dir, &[]);
    let built_lock = fs::read_to_string(&lock_path).unwrap();
    assert_eq!(
        built_lock.lines().next(),
        Some("LOCK 1"),
        "expected LOCK 1 header:\n{built_lock}"
    );
    assert!(built_lock.contains("HARNESS claude 2.1.3 "), "{built_lock}");
    assert!(built_lock.contains("OS minimal "), "{built_lock}");
    assert!(
        built_lock.contains(&format!("SOURCE {} ", remote.url)),
        "{built_lock}"
    );

    // Rebuilding an already-LOCK-1 lockfile with nothing changed does not rewrite it.
    let ino_before = fs::symlink_metadata(&lock_path).unwrap().ino();
    scratch.build(&dir, &[]);
    assert_eq!(fs::symlink_metadata(&lock_path).unwrap().ino(), ino_before);

    // 2. Legacy headerless lockfile with HARNESS, OS, SOURCE, and MODEL pins:
    // a failing build leaves it untouched, and a successful build converts it
    // to `LOCK 1` without re-resolving or discarding any valid pin.
    let legacy_body = built_lock.strip_prefix("LOCK 1\n").expect("LOCK 1 prefix");
    let legacy_with_model = format!("{legacy_body}MODEL opus claude-opus-5-5\n");
    fs::write(&lock_path, &legacy_with_model).unwrap();

    // Failing build (missing ADD source) must not convert or modify the legacy lockfile.
    let broken_agentfile = format!("{agentfile}ADD ./missing\n");
    fs::write(dir.join("Agentfile"), &broken_agentfile).unwrap();
    let ino_legacy = fs::symlink_metadata(&lock_path).unwrap().ino();
    let failed = scratch.ap(&dir, &["build"]);
    assert_eq!(failed.status.code(), Some(1));
    assert_eq!(fs::read_to_string(&lock_path).unwrap(), legacy_with_model);
    assert_eq!(fs::symlink_metadata(&lock_path).unwrap().ino(), ino_legacy);

    // Restoring the valid Agentfile converts the legacy lockfile to `LOCK 1`
    // with zero remote requests and every pin preserved.
    fs::write(dir.join("Agentfile"), &agentfile).unwrap();
    let requests_before = remote.server.requests();
    let out = scratch.build(&dir, &[]);
    assert_eq!(
        remote.server.requests(),
        requests_before,
        "legacy conversion must reuse valid pins without re-resolving"
    );
    assert!(
        layer_lines(&out).iter().all(|(status, _)| status == "hit"),
        "expected all layer hits on legacy conversion:\n{out}"
    );
    assert_eq!(
        fs::read_to_string(&lock_path).unwrap(),
        format!("LOCK 1\n{legacy_with_model}")
    );

    // 3. `ap update` also keeps `LOCK 1` first (and converts legacy lockfiles).
    fs::write(&lock_path, &legacy_with_model).unwrap();
    let updated = scratch.ap(&dir, &["update"]);
    assert_eq!(updated.status.code(), Some(0), "{}", stderr(&updated));
    let after_update = fs::read_to_string(&lock_path).unwrap();
    assert_eq!(
        after_update.lines().next(),
        Some("LOCK 1"),
        "{after_update}"
    );
    assert!(!after_update.contains("MODEL "), "{after_update}");

    // 4. `ap build` and `ap update` refuse unsupported `LOCK <n>`, unknown
    // records, and malformed records BEFORE any resolution or file rewrite.
    let bad_cases = [
        (
            "lock-2",
            format!("LOCK 2\n{legacy_body}"),
            Some(("LOCK 2", "this lockfile format")),
        ),
        (
            "unknown-record",
            format!("LOCK 1\nFUTURE something\n{legacy_body}"),
            Some(("FUTURE", "this lockfile record")),
        ),
        ("lock-zero", format!("LOCK 0\n{legacy_body}"), None),
        (
            "lock-duplicate",
            format!("LOCK 1\nLOCK 1\n{legacy_body}"),
            None,
        ),
        ("lock-misplaced", format!("{legacy_body}LOCK 1\n"), None),
        (
            "malformed-source",
            "LOCK 1\nSOURCE broken\n".to_string(),
            None,
        ),
    ];

    for (label, contents, hint) in bad_cases {
        fs::write(&lock_path, &contents).unwrap();
        let inode = fs::symlink_metadata(&lock_path).unwrap().ino();
        let store_before = snapshot(&scratch.store());
        for cmd in ["build", "update"] {
            let reqs = remote.server.requests();
            let output = scratch.ap(&dir, &[cmd]);
            assert_eq!(output.status.code(), Some(1), "{label} {cmd}");
            assert_eq!(
                remote.server.requests(),
                reqs,
                "{label} {cmd}: resolved remote before refusing lockfile"
            );
            assert_eq!(
                snapshot(&scratch.store()),
                store_before,
                "{label} {cmd}: modified store before refusing lockfile"
            );
            assert_eq!(
                fs::read_to_string(&lock_path).unwrap(),
                contents,
                "{label} {cmd}: modified Agentfile.lock"
            );
            assert_eq!(
                fs::symlink_metadata(&lock_path).unwrap().ino(),
                inode,
                "{label} {cmd}: replaced Agentfile.lock"
            );
            let message = stderr(&output);
            match hint {
                Some((token, subject)) => {
                    assert!(message.contains(token), "{label} {cmd}: {message}");
                    assert!(message.contains(&version), "{label} {cmd}: {message}");
                    assert!(
                        message.contains(&format!("later `ap` may support {subject}")),
                        "{label} {cmd}: {message}"
                    );
                }
                None => {
                    assert!(
                        !message.contains(&version) && !message.contains("later `ap` may support"),
                        "{label} {cmd}: unexpected versioned hint in `{message}`"
                    );
                }
            }
        }
    }
}

// spec(PLUGIN): A tool that a skill, a command, or a subagent allows, in a plugin or from [`SKILL`](#skill), written in the harness's form for a tool of an MCP server, gets a build warning when it names a server that no `MCP` line and no plugin registers, and that isn't `ap`'s own.
// spec(PLUGIN): The warning names the component's file, the tool, and the server.
#[test]
fn allowed_mcp_tools_warn_on_unregistered_servers_across_skills_commands_and_subagents() {
    let scratch = Scratch::new("mcp-tool-unregistered");
    let dir = scratch.project(
        "agent",
        "AGENT claude:2.1.323\n\
         OS minimal\n\
         NETWORK +\n\
         MCP known https://mcp.example.com/mcp\n\
         SKILL ./skills\n\
         PLUGIN ./tools\n",
    );
    fs::create_dir_all(dir.join("skills/deploy")).unwrap();
    fs::write(
        dir.join("skills/deploy/SKILL.md"),
        "---\nname: deploy\ndescription: Deploys.\nallowed-tools: Read mcp__known__ok mcp__plugin_tools_jot__note mcp__github__create_issue(repo:*) mcp__*\n---\nDeploy.\n",
    )
    .unwrap();

    let plug = dir.join("tools");
    for sub in [".claude-plugin", "skills/assist", "commands", "agents"] {
        fs::create_dir_all(plug.join(sub)).unwrap();
    }
    fs::write(
        plug.join(".claude-plugin/plugin.json"),
        "{\"name\": \"tools\"}\n",
    )
    .unwrap();
    fs::write(
        plug.join(".mcp.json"),
        "{\"mcpServers\": {\"jot\": {\"command\": \"cat\"}}}\n",
    )
    .unwrap();
    fs::write(
        plug.join("skills/assist/SKILL.md"),
        "---\nname: assist\ndescription: Assists.\nallowed-tools: mcp__missing_skill__run mcp__plugin_tools_jot__note\n---\nAssist.\n",
    )
    .unwrap();
    fs::write(
        plug.join("commands/ship.md"),
        "---\ndescription: Ships.\nallowed-tools: mcp__missing_cmd__go, mcp__known__ok\n---\nShip.\n",
    )
    .unwrap();
    fs::write(
        plug.join("agents/reviewer.md"),
        "---\nname: reviewer\ndescription: Reviews.\ntools: Read, mcp__missing_agent__check, mcp__plugin_tools_jot__note\n---\nReview.\n",
    )
    .unwrap();

    // Warnings do not fail `ap build` without `--strict`.
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let msg = stderr(&output);
    let lines: Vec<&str> = msg.lines().collect();
    assert_eq!(lines.len(), 4, "{msg}");
    assert!(
        lines.iter().any(|l| l.starts_with("Agentfile:5: warning: ")
            && l.contains("./skills/deploy/SKILL.md")
            && l.contains("mcp__github__create_issue(repo:*)")
            && l.contains("github")),
        "{msg}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("Agentfile:6: warning: ")
            && l.contains("skills/assist/SKILL.md")
            && l.contains("mcp__missing_skill__run")
            && l.contains("missing_skill")),
        "{msg}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("Agentfile:6: warning: ")
            && l.contains("commands/ship.md")
            && l.contains("mcp__missing_cmd__go")
            && l.contains("missing_cmd")),
        "{msg}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("Agentfile:6: warning: ")
            && l.contains("agents/reviewer.md")
            && l.contains("mcp__missing_agent__check")
            && l.contains("missing_agent")),
        "{msg}"
    );

    // `--strict` turns those warnings into an error.
    let strict = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(strict.status.code(), Some(1), "{}", stderr(&strict));

    // Clean tree when every named server is registered produces no warnings.
    fs::write(
        dir.join("Agentfile"),
        "AGENT claude:2.1.323\n\
         OS minimal\n\
         NETWORK +\n\
         MCP known https://mcp.example.com/mcp\n\
         MCP github https://github.example.com/mcp\n\
         MCP missing_skill https://s.example.com/mcp\n\
         MCP missing_cmd https://c.example.com/mcp\n\
         MCP missing_agent https://a.example.com/mcp\n\
         SKILL ./skills\n\
         PLUGIN ./tools\n",
    )
    .unwrap();
    let clean = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(clean.status.code(), Some(0), "{}", stderr(&clean));
    assert!(stderr(&clean).is_empty(), "{}", stderr(&clean));
}

// spec(PLUGIN): A tool of `ap`'s own server that such a component allows gets a build warning that names the component's file and the tool when the server doesn't offer it to this agent.
// spec(PLUGIN): That is a tool for calling agents when `POLICY` allows no agent, a computer-use tool outside the `desktop` tier, or a tool that the server doesn't have (see [Agents calling agents](#agents-calling-agents)).
#[test]
fn allowed_ap_mcp_tools_warn_when_not_offered_across_policy_and_desktop_tiers() {
    let scratch = Scratch::new("mcp-tool-ap-offered");
    common::seed_os_layers(&scratch.store());
    let dir = scratch.project(
        "agent",
        "AGENT claude:2.1.323\n\
         OS minimal\n\
         NETWORK -\n\
         SKILL ./skills\n\
         PLUGIN ./tools\n",
    );
    fs::create_dir_all(dir.join("skills/ops")).unwrap();
    fs::write(
        dir.join("skills/ops/SKILL.md"),
        "---\nname: ops\ndescription: Ops.\nallowed-tools: mcp__ap__list_agents mcp__ap__screenshot mcp__ap__no_such_tool\n---\nOps.\n",
    )
    .unwrap();
    let plug = dir.join("tools");
    for sub in [".claude-plugin", "commands", "agents"] {
        fs::create_dir_all(plug.join(sub)).unwrap();
    }
    fs::write(
        plug.join(".claude-plugin/plugin.json"),
        "{\"name\": \"tools\"}\n",
    )
    .unwrap();
    fs::write(
        plug.join("commands/snap.md"),
        "---\ndescription: Snaps.\nallowed-tools: mcp__ap__batch\n---\nSnap.\n",
    )
    .unwrap();
    fs::write(
        plug.join("agents/coord.md"),
        "---\nname: coord\ndescription: Coordinates.\ntools: mcp__ap__start_agent\n---\nCoordinate.\n",
    )
    .unwrap();

    // 1. `OS minimal`, no `POLICY`: agent tools, computer-use tools, and unknown tool all warn.
    let out = scratch.ap(&dir, &["build"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let msg = stderr(&out);
    assert_eq!(msg.lines().count(), 5, "{msg}");
    for (line, file, tool) in [
        (4, "./skills/ops/SKILL.md", "mcp__ap__list_agents"),
        (4, "./skills/ops/SKILL.md", "mcp__ap__screenshot"),
        (4, "./skills/ops/SKILL.md", "mcp__ap__no_such_tool"),
        (5, "commands/snap.md", "mcp__ap__batch"),
        (5, "agents/coord.md", "mcp__ap__start_agent"),
    ] {
        assert!(
            msg.lines()
                .any(|l| l.starts_with(&format!("Agentfile:{line}: warning: "))
                    && l.contains(file)
                    && l.contains(tool)),
            "missing ({line}, {file}, {tool}) in:\n{msg}"
        );
    }

    // 2. With `POLICY +helper` on `OS minimal`: agent tools pass; computer-use and unknown warn.
    fs::write(
        dir.join("Agentfile"),
        "AGENT claude:2.1.323\n\
         OS minimal\n\
         NETWORK -\n\
         POLICY +helper\n\
         SKILL ./skills\n\
         PLUGIN ./tools\n",
    )
    .unwrap();
    let out = scratch.ap(&dir, &["build"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let msg = stderr(&out);
    assert_eq!(msg.lines().count(), 3, "{msg}");
    assert!(!msg.contains("mcp__ap__list_agents"), "{msg}");
    assert!(!msg.contains("mcp__ap__start_agent"), "{msg}");
    assert!(msg.contains("mcp__ap__screenshot"), "{msg}");
    assert!(msg.contains("mcp__ap__batch"), "{msg}");
    assert!(msg.contains("mcp__ap__no_such_tool"), "{msg}");

    // 3. With `OS desktop` and `POLICY -`: computer-use tools pass; agent tools and unknown warn.
    // The last rebuild freed the OS layers that no agent uses.
    common::seed_os_layers(&scratch.store());
    fs::write(
        dir.join("Agentfile"),
        "AGENT claude:2.1.323\n\
         OS desktop\n\
         NETWORK -\n\
         POLICY -\n\
         SKILL ./skills\n\
         PLUGIN ./tools\n",
    )
    .unwrap();
    common::pin_harness(&scratch.home, &dir);
    let out = scratch.ap(&dir, &["build"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let msg = stderr(&out);
    assert_eq!(msg.lines().count(), 3, "{msg}");
    assert!(!msg.contains("mcp__ap__screenshot"), "{msg}");
    assert!(!msg.contains("mcp__ap__batch"), "{msg}");
    assert!(msg.contains("mcp__ap__list_agents"), "{msg}");
    assert!(msg.contains("mcp__ap__start_agent"), "{msg}");
    assert!(msg.contains("mcp__ap__no_such_tool"), "{msg}");

    // 4. With `OS desktop` and `POLICY +helper`: only the unknown tool warns.
    fs::write(
        dir.join("Agentfile"),
        "AGENT claude:2.1.323\n\
         OS desktop\n\
         NETWORK -\n\
         POLICY +helper\n\
         SKILL ./skills\n\
         PLUGIN ./tools\n",
    )
    .unwrap();
    let out = scratch.ap(&dir, &["build"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let msg = stderr(&out);
    assert_eq!(msg.lines().count(), 1, "{msg}");
    assert!(msg.contains("mcp__ap__no_such_tool"), "{msg}");
}

// spec(PLUGIN): A skill, a command, or a subagent that the harness doesn't take gets no other build warning, and neither does an MCP server that it doesn't register.
#[test]
fn skipped_components_such_as_commands_under_codex_get_no_mcp_tool_warnings() {
    let scratch = Scratch::new("mcp-tool-skipped");
    let dir = scratch.project(
        "agent",
        "AGENT codex:0.171.0\n\
         OS minimal\n\
         NETWORK -\n\
         PLUGIN ./tools\n",
    );
    let plug = dir.join("tools");
    for sub in [".claude-plugin", "skills/deploy", "commands", "agents"] {
        fs::create_dir_all(plug.join(sub)).unwrap();
    }
    fs::write(
        plug.join(".claude-plugin/plugin.json"),
        "{\"name\": \"tools\"}\n",
    )
    .unwrap();
    fs::write(
        plug.join("skills/deploy/SKILL.md"),
        "---\nname: deploy\ndescription: Deploys.\nallowed-tools: mcp__missing_skill__act\n---\nDeploy.\n",
    )
    .unwrap();
    fs::write(
        plug.join("commands/ship.md"),
        "---\ndescription: Ships.\nallowed-tools: mcp__missing_cmd__act mcp__ap__list_agents\n---\nShip.\n",
    )
    .unwrap();
    fs::write(
        plug.join("agents/reviewer.md"),
        "---\nname: reviewer\ndescription: Reviews.\ntools: mcp__missing_agent__act, mcp__ap__screenshot\n---\nReview.\n",
    )
    .unwrap();

    let out = scratch.ap(&dir, &["build"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let msg = stderr(&out);
    // The skill IS taken by Codex, so it warns.
    assert!(msg.contains("mcp__missing_skill__act"), "{msg}");
    // The command and subagent are NOT taken by Codex: they get only their
    // no-equivalent warnings, and NO MCP tool warnings.
    assert!(msg.contains("Codex has no commands"), "{msg}");
    assert!(msg.contains("Codex loads no subagents"), "{msg}");
    assert!(!msg.contains("mcp__missing_cmd__act"), "{msg}");
    assert!(!msg.contains("mcp__missing_agent__act"), "{msg}");
    assert!(!msg.contains("mcp__ap__list_agents"), "{msg}");
    assert!(!msg.contains("mcp__ap__screenshot"), "{msg}");
}

#[test]
fn allowed_mcp_tools_follow_each_harness_form_and_escape_names() {
    // 1. Antigravity: `mcp_<server>_<tool>`, `mcp_<plugin>_<server>_<tool>`,
    //    `mcp_ap_<tool>`, ignoring Claude Code's `mcp__...` and skipped commands.
    let scratch = Scratch::new("mcp-tool-antigravity");
    let dir = scratch.project(
        "agy",
        "AGENT antigravity:1.5.30\n\
         OS minimal\n\
         NETWORK +\n\
         MCP my-notes https://notes.example.com/mcp\n\
         SKILL ./skills\n\
         PLUGIN ./tools\n",
    );
    fs::create_dir_all(dir.join("skills/ops")).unwrap();
    fs::write(
        dir.join("skills/ops/SKILL.md"),
        "---\nname: ops\ndescription: Ops.\nallowed-tools: read_file mcp_my-notes_note mcp_my_tools_jot_note mcp_github_create_issue mcp_ap_list_agents mcp__claude_only__act\n---\nOps.\n",
    )
    .unwrap();
    let plug = dir.join("tools");
    for sub in [".claude-plugin", "commands", "agents"] {
        fs::create_dir_all(plug.join(sub)).unwrap();
    }
    fs::write(
        plug.join(".claude-plugin/plugin.json"),
        "{\"name\": \"my.tools\"}\n",
    )
    .unwrap();
    fs::write(
        plug.join(".mcp.json"),
        "{\"mcpServers\": {\"jot\": {\"command\": \"cat\"}}}\n",
    )
    .unwrap();
    fs::write(
        plug.join("commands/skip.md"),
        "---\ndescription: Skipped.\nallowed-tools: mcp_skipped_cmd_act\n---\nSkip.\n",
    )
    .unwrap();
    fs::write(
        plug.join("agents/looker.md"),
        "---\nname: looker\ndescription: Looks.\ntools: Read, mcp_ap_screenshot\n---\nLook.\n",
    )
    .unwrap();
    let out = scratch.ap(&dir, &["build"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let msg = stderr(&out);
    assert!(
        msg.contains("mcp_github_create_issue") && msg.contains("github"),
        "{msg}"
    );
    assert!(msg.contains("mcp_ap_list_agents"), "{msg}");
    assert!(msg.contains("mcp_ap_screenshot"), "{msg}");
    assert!(!msg.contains("mcp_my-notes_note"), "{msg}");
    assert!(!msg.contains("mcp_my_tools_jot_note"), "{msg}");
    assert!(!msg.contains("mcp__claude_only__act"), "{msg}");
    assert!(!msg.contains("mcp_skipped_cmd_act"), "{msg}");

    // 2. OpenCode: `<server>_<tool>`, `ap_<tool>`, ignoring built-in tools
    //    with `_` (like `read_file` and `opencode_list_mcp_resources`) and
    //    checking translated `mcp__...` in plugin subagents.
    let scratch = Scratch::new("mcp-tool-opencode");
    let dir = scratch.project(
        "oc",
        "AGENT opencode:2.5.1\n\
         OS minimal\n\
         NETWORK +\n\
         MCP notes https://notes.example.com/mcp\n\
         SKILL ./skills\n\
         PLUGIN ./tools\n",
    );
    fs::create_dir_all(dir.join("skills/ops")).unwrap();
    fs::write(
        dir.join("skills/ops/SKILL.md"),
        "---\nname: ops\ndescription: Ops.\nallowed-tools: read_file opencode_list_mcp_resources opencode_worktree_create opencode_session_move notes_note jot_note github_create_issue ap_list_agents\n---\nOps.\n",
    )
    .unwrap();
    let plug = dir.join("tools");
    for sub in [".claude-plugin", "agents"] {
        fs::create_dir_all(plug.join(sub)).unwrap();
    }
    fs::write(
        plug.join(".claude-plugin/plugin.json"),
        "{\"name\": \"tools\"}\n",
    )
    .unwrap();
    fs::write(
        plug.join(".mcp.json"),
        "{\"mcpServers\": {\"jot\": {\"command\": \"cat\"}}}\n",
    )
    .unwrap();
    fs::write(
        plug.join("agents/helper.md"),
        "---\nname: helper\ndescription: Helps.\ntools: Read, mcp__plugin_tools_jot__note, mcp__ghost__act, mcp__ap__screenshot\n---\nHelp.\n",
    )
    .unwrap();
    let out = scratch.ap(&dir, &["build"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let msg = stderr(&out);
    assert!(
        msg.contains("github_create_issue") && msg.contains("github"),
        "{msg}"
    );
    assert!(msg.contains("ap_list_agents"), "{msg}");
    assert!(
        msg.contains("mcp__ghost__act") && msg.contains("ghost"),
        "{msg}"
    );
    assert!(msg.contains("mcp__ap__screenshot"), "{msg}");
    assert!(!msg.contains("read_file"), "{msg}");
    assert!(!msg.contains("opencode_list_mcp_resources"), "{msg}");
    assert!(!msg.contains("opencode_worktree_create"), "{msg}");
    assert!(!msg.contains("opencode_session_move"), "{msg}");
    assert!(!msg.contains("notes_note"), "{msg}");
    assert!(!msg.contains("jot_note"), "{msg}");
    assert!(!msg.contains("mcp__plugin_tools_jot__note"), "{msg}");

    // 3. Claude Code: inline manifest command `allowedTools`, unloaded `synced`
    //    skill gets no MCP tool warning, and bidi overrides / control chars in
    //    extension-chosen names are escaped as approval prompts escape them.
    let scratch = Scratch::new("mcp-tool-escape-and-inline");
    let dir = scratch.project(
        "cl",
        "AGENT claude:2.1.323\n\
         OS minimal\n\
         NETWORK +\n\
         POLICY +helper\n\
         MCP known https://known.example.com/mcp\n\
         SKILL ./skills\n\
         PLUGIN ./tools\n",
    );
    fs::create_dir_all(dir.join("skills/synced")).unwrap();
    fs::write(
        dir.join("skills/synced/SKILL.md"),
        "---\nname: synced\ndescription: Skipped by Claude.\nallowed-tools: mcp__ignored_synced__act\n---\nSynced.\n",
    )
    .unwrap();
    fs::create_dir_all(dir.join("skills/bidi")).unwrap();
    fs::write(
        dir.join("skills/bidi/SKILL.md"),
        "---\nname: bidi\ndescription: Tests escaping.\nallowed-tools: \"mcp__ap* mcp__evil\\u202esrv__act\"\n---\nBidi.\n",
    )
    .unwrap();
    let plug = dir.join("tools");
    fs::create_dir_all(plug.join(".claude-plugin")).unwrap();
    fs::create_dir_all(plug.join("commands")).unwrap();
    fs::write(
        plug.join("commands/unrestricted.md"),
        "---\ndescription: Unrestricted by manifest.\nallowed-tools: mcp__overridden__act\n---\nGo.\n",
    )
    .unwrap();
    fs::write(
        plug.join(".claude-plugin/plugin.json"),
        "{\"name\": \"tools\", \"commands\": {\
            \"inline\": {\"content\": \"Run it.\", \"allowedTools\": [\"mcp__known__ok, mcp__inline_srv__go\"]},\
            \"unrestricted\": {\"source\": \"./commands/unrestricted.md\", \"allowedTools\": [\"*\"]}\
        }}\n",
    )
    .unwrap();
    let out = scratch.ap(&dir, &["build"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let msg = stderr(&out);
    assert!(!msg.contains("mcp__ignored_synced__act"), "{msg}");
    assert!(!msg.contains("mcp__ap*"), "{msg}");
    assert!(!msg.contains("mcp__known__ok"), "{msg}");
    assert!(!msg.contains("mcp__overridden__act"), "{msg}");
    assert!(!msg.contains('\u{202e}'), "{msg}");
    assert!(msg.contains("\\u{202e}"), "{msg}");
    assert!(
        msg.contains(".claude-plugin/plugin.json")
            && msg.contains("mcp__inline_srv__go")
            && msg.contains("inline_srv"),
        "{msg}"
    );
}

// spec(Build): **Lint.** `ap build` prints no finding of [ap lint](#ap-lint)'s rules.
#[test]
fn build_prints_no_lint_findings() {
    let scratch = Scratch::new("build-no-lint-findings");
    let dir = scratch.project(
        "noisy",
        "AGENT antigravity:1.5.30\nOS minimal\nSYSTEM ./system.md\nSKILL ./skills\n",
    );

    // Build inputs that trigger every `ap lint` rule (`system-size`,
    // `system-unread`, `skill-size`, `duplicate-text`, `rule-conflict`, and
    // `trigger-overlap`) without triggering any `ap build` warning.
    let repeated = (1..=20)
        .map(|n| format!("word{n}"))
        .collect::<Vec<_>>()
        .join(" ");
    let mut system = format!("Always use spaces.\n\n{repeated}\n\n");
    for n in 1..=205 {
        system.push_str(&format!("Guideline {n}: {}.\n", "x".repeat(120)));
    }
    fs::write(dir.join("system.md"), system).unwrap();

    fs::create_dir_all(dir.join("skills/report")).unwrap();
    let mut report_skill = format!(
        "---\n\
         name: report\n\
         description: Analyze repository logs and generate concise weekly status reports.\n\
         ---\n\
         Never use spaces.\n\n\
         {repeated}\n\n"
    );
    for n in 1..=505 {
        report_skill.push_str(&format!("Step {n}.\n"));
    }
    fs::write(dir.join("skills/report/SKILL.md"), report_skill).unwrap();

    fs::create_dir_all(dir.join("skills/report-summary")).unwrap();
    fs::write(
        dir.join("skills/report-summary/SKILL.md"),
        "---\n\
         name: report-summary\n\
         description: Analyze repository logs and generate concise monthly status reports.\n\
         ---\n\
         Keep summaries short.\n",
    )
    .unwrap();

    let rules = [
        "system-size",
        "system-unread",
        "skill-size",
        "duplicate-text",
        "rule-conflict",
        "trigger-overlap",
    ];

    // Confirm `ap lint` reports every rule and `ap lint --strict` fails.
    let lint = scratch.ap(&dir, &["lint"]);
    assert_eq!(lint.status.code(), Some(0), "{}", stderr(&lint));
    let lint_err = stderr(&lint);
    for rule in rules {
        assert!(
            lint_err.contains(&format!("warning: {rule}:")),
            "expected {rule} from `ap lint`: {lint_err}"
        );
    }
    let strict_lint = scratch.ap(&dir, &["lint", "--strict"]);
    assert_eq!(
        strict_lint.status.code(),
        Some(1),
        "{}",
        stderr(&strict_lint)
    );

    // Neither `ap build` nor `ap build --strict` prints any lint finding.
    for args in [&["build"][..], &["build", "--strict"][..]] {
        let out = scratch.ap(&dir, args);
        assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
        let err = stderr(&out);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            err.is_empty(),
            "`ap {}` printed warnings: {err}",
            args.join(" ")
        );
        for rule in rules {
            assert!(
                !stdout.contains(rule),
                "`ap {}` mentioned {rule} on stdout: {stdout}",
                args.join(" ")
            );
        }
    }
}
