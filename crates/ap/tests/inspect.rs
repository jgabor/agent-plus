//! `ap inspect`, from SPEC.md's `ap inspect` section: an agent's layers, in
//! order, each with its digest and the instruction that made it, and the
//! grants you approved for its Agentfile. `ap inspect --grants` prints only
//! the grants, in the text form that `--approve=<file>` reads.
//!
//! Git credentials and the harness's own hosts aren't shown yet, because
//! nothing fetches a source or resolves a harness.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use common::linted::{HIDDEN, printed};
use store::Agents;

/// A test's own directory, with two home directories in it, so that a test
/// can build in a second store.
struct Scratch {
    root: PathBuf,
    home: PathBuf,
    other_home: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("inspect")
            .join(name);
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let other_home = root.join("other-home");
        fs::create_dir_all(&home).unwrap();
        common::seed_os(&home.join(".local/share/ap"));
        fs::create_dir_all(&other_home).unwrap();
        common::seed_os(&other_home.join(".local/share/ap"));
        Scratch {
            root: root.canonicalize().unwrap(),
            home: home.canonicalize().unwrap(),
            other_home: other_home.canonicalize().unwrap(),
        }
    }

    /// Runs `ap` in `dir` with `home` as `HOME`, with nothing else in its
    /// environment and no terminal.
    fn ap_with(&self, home: &Path, dir: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ap"))
            .args(args)
            .current_dir(dir)
            .env_clear()
            .env("HOME", home)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn ap(&self, args: &[&str]) -> Output {
        self.ap_with(&self.home, &self.root, args)
    }

    /// Makes the directory `path` under the root with this Agentfile, and
    /// returns its path.
    fn project(&self, path: &str, agentfile: &str) -> PathBuf {
        let dir = self.root.join(path);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Agentfile"), agentfile).unwrap();
        common::pin_harness(&self.home, &dir);
        common::pin_harness(&self.other_home, &dir);
        dir
    }

    /// Builds `dir` in the store under `home`, approving the grants in
    /// `grants`, and fails the test unless it builds.
    fn build(&self, home: &Path, dir: &Path, grants: &Path) {
        let approve = format!("--approve={}", grants.display());
        let output = self.ap_with(home, dir, &["build", &approve]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    }

    /// The digests of the agent's layers, in order, from its record.
    fn digests(&self, name: &str) -> Vec<String> {
        let store = self.home.join(".local/share/ap");
        let agent = Agents::new(store).get(name).unwrap().unwrap();
        agent.layers.into_iter().map(|layer| layer.digest).collect()
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// An Agentfile with two layers before the harness configuration, and a
/// grant of each kind that `ap build` can build.
const NOTES: &str = "AGENT claude\nOS minimal\n\
                     ADD ./src /work/src\n\
                     ADD ./docs\n\
                     SHARE ../shared /work/shared\n\
                     SHARE ./out /work/out rw\n\
                     ENV NAME $USER\n\
                     SECRET GITHUB_TOKEN @api.github.com\n\
                     AUTH key\n\
                     NETWORK -\n\
                     NETWORK +github.com\n\
                     POLICY -\n\
                     POLICY +reviewer\n\
                     SYSTEM Be brief.\n";

/// Makes the notes project under the root, with what it adds and shares,
/// and returns it with the grants it asks for.
fn notes(scratch: &Scratch) -> (PathBuf, String) {
    let dir = scratch.project("notes", NOTES);
    for path in ["src", "docs", "out"] {
        fs::create_dir_all(dir.join(path)).unwrap();
        fs::write(dir.join(path).join("file"), path).unwrap();
    }
    fs::create_dir_all(scratch.root.join("shared")).unwrap();
    let grants = format!(
        "AGENT claude\n\
         PATH {}/notes/out rw\n\
         PATH {}/shared\n\
         VARIABLE USER\n\
         SECRET GITHUB_TOKEN @api.github.com\n\
         AUTH key\n\
         NETWORK -\n\
         NETWORK +github.com\n\
         POLICY -\n\
         POLICY +reviewer\n",
        scratch.root.display(),
        scratch.root.display()
    );
    (dir, grants)
}

// spec(ap inspect): `ap inspect <agent>` shows an agent's layers and its approved grants: shares, host environment variables, secrets, git credentials, network policy, and the agents it may call.
#[test]
fn inspect_shows_the_layers_in_order_and_the_approved_grants() {
    let scratch = Scratch::new("shows");
    let (dir, grants) = notes(&scratch);
    let file = scratch.root.join("grants");
    fs::write(&file, &grants).unwrap();
    scratch.build(&scratch.home, &dir, &file);

    let output = scratch.ap(&["inspect", "notes"]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
    let digests = scratch.digests("notes");
    assert_eq!(digests.len(), 5);
    let grants: String = grants.lines().map(|line| format!("  {line}\n")).collect();
    assert_eq!(
        stdout(&output),
        format!(
            "layers:\n  \
             {} OS minimal\n  \
             {} AGENT claude:0.0.0\n  \
             {} ADD ./src /work/src\n  \
             {} ADD ./docs\n  \
             {} harness configuration\n\
             grants:\n{grants}",
            digests[0], digests[1], digests[2], digests[3], digests[4]
        )
    );
}

// spec(Grants): `--approve=<file>`, on `ap build` and `ap run`, approves exactly the grants listed in `<file>`, in the format that `ap inspect --grants` prints, and fails if the Agentfile asks for more.
#[test]
fn inspect_grants_prints_what_approves_a_fresh_build() {
    let scratch = Scratch::new("grants");
    let (dir, grants) = notes(&scratch);
    let file = scratch.root.join("grants");
    fs::write(&file, &grants).unwrap();
    scratch.build(&scratch.home, &dir, &file);

    let output = scratch.ap(&["inspect", "--grants", "notes"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
    assert_eq!(stdout(&output), grants);

    // What it prints approves a build of the same Agentfile in another store.
    let printed = scratch.root.join("printed");
    fs::write(&printed, &output.stdout).unwrap();
    scratch.build(&scratch.other_home, &dir, &printed);
    // The flag goes before or after the name.
    let after = scratch.ap(&["inspect", "notes", "--grants"]);
    assert_eq!(stdout(&after), grants);
}

#[test]
fn inspect_grants_escapes_what_it_prints() {
    let scratch = Scratch::new("escapes");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nSHARE ./a\u{202e}b /work/x rw\n",
    );
    fs::create_dir_all(dir.join("a\u{202e}b")).unwrap();
    let file = scratch.root.join("grants");
    fs::write(
        &file,
        format!(
            "AGENT claude\nPATH {}/notes/a\\u{{202e}}b rw\nNETWORK -\nPOLICY -\n",
            scratch.root.display()
        ),
    )
    .unwrap();
    scratch.build(&scratch.home, &dir, &file);

    let output = scratch.ap(&["inspect", "--grants", "notes"]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), fs::read_to_string(&file).unwrap());
}

#[test]
fn inspect_shows_the_approval_of_the_agentfile_the_build_read() {
    let scratch = Scratch::new("symlink");
    let file = scratch.root.join("grants");
    let wide = scratch.project("wide", "AGENT claude\nOS minimal\nNETWORK +\nPOLICY +\n");
    fs::write(&file, "NETWORK +\nPOLICY +\n").unwrap();
    scratch.build(&scratch.home, &wide, &file);
    let real = scratch.project("real", "AGENT claude\nOS minimal\nNETWORK -\nPOLICY -\n");
    fs::rename(real.join("Agentfile"), real.join("prod.agentfile")).unwrap();
    std::os::unix::fs::symlink("prod.agentfile", real.join("Agentfile")).unwrap();
    fs::write(&file, "AGENT claude\nNETWORK -\nPOLICY -\n").unwrap();
    scratch.build(&scratch.home, &real, &file);

    // The link now leads to an Agentfile whose approval is wider, and then
    // nowhere.
    fs::remove_file(real.join("Agentfile")).unwrap();
    std::os::unix::fs::symlink(wide.join("Agentfile"), real.join("Agentfile")).unwrap();
    let output = scratch.ap(&["inspect", "--grants", "real"]);
    assert_eq!(
        stdout(&output),
        "AGENT claude\nNETWORK -\nPOLICY -\n",
        "{}",
        stderr(&output)
    );
    fs::remove_file(real.join("Agentfile")).unwrap();
    let output = scratch.ap(&["inspect", "--grants", "real"]);
    assert_eq!(
        stdout(&output),
        "AGENT claude\nNETWORK -\nPOLICY -\n",
        "{}",
        stderr(&output)
    );
}

// spec(Grants): `ap` does the same with any name, path, host, or reason that it shows and that a source, an agent, or a guest chose, with any other text that a source names in a build's warnings and errors, with the reason that it gives a client for a session it refuses to start, and with what the processes behind a run's VM, network, and shares write to standard error.
#[test]
fn inspect_escapes_the_path_of_an_agentfile_whose_approval_is_damaged() {
    let scratch = Scratch::new("escape-path");
    let (name, shown) = HIDDEN;
    network_agent(&scratch, &format!("{name}/agent"), EXAMPLE);
    for approval in fs::read_dir(scratch.home.join(".local/share/ap/approvals")).unwrap() {
        fs::write(approval.unwrap().path(), "NOPE\n").unwrap();
    }
    let says = format!(
        "ap: the approval for {}/{shown}/agent/Agentfile: line 1 isn't its `AGENTFILE` line",
        scratch.root.display()
    );
    let inspect = |args: &[&str]| scratch.ap(&[&["inspect"], args].concat());
    assert_eq!(printed(&inspect(&["agent"]), 1), [says.as_str()]);
    assert_eq!(
        printed(&inspect(&["agent", "--grants"]), 1),
        [says.as_str()]
    );
    let network = inspect(&["agent", "--network=github.com"]);
    assert_eq!(printed(&network, 125), [says.as_str()]);
}

// spec(Commands): A command fails when the agent or the run that it acts on doesn't exist.
// spec(Commands): One that fails says why on standard error, and exits with status 125 if it is `ap run`, `ap attach`, `ap exec`, `ap acp`, `ap api`, `ap mcp`, `ap boot`, or `ap inspect --network`, and with status 1 if it is any other.
#[test]
fn inspect_an_unknown_agent_exits_1_and_names_it() {
    let scratch = Scratch::new("unknown");
    for args in [
        &["inspect", "missing"][..],
        &["inspect", "--grants", "missing"],
    ] {
        let output = scratch.ap(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert_eq!(stdout(&output), "");
        assert_eq!(stderr(&output), "ap: no agent named missing\n");
    }
    // A name that can't name an agent is escaped, too.
    let output = scratch.ap(&["inspect", "No\u{202e}pe"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stderr(&output), "ap: no agent named No\\u{202e}pe\n");
}

#[test]
fn inspect_takes_one_agent_and_only_grants() {
    let scratch = Scratch::new("arguments");
    for args in [
        &["inspect"][..],
        &["inspect", "--grants"],
        &["inspect", "a", "b"],
        &["inspect", "--grants", "--grants", "a"],
        &["inspect", "--layers", "a"],
    ] {
        let output = scratch.ap(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(
            stderr(&output).contains("ap inspect [--grants | --network=destination] agent\n"),
            "{}",
            stderr(&output)
        );
    }
}

#[test]
fn usage_lists_inspect() {
    let scratch = Scratch::new("usage");
    let output = scratch.ap(&[]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("ap inspect [--grants | --network=destination] agent\n"),
        "{}",
        stderr(&output)
    );
}

/// Builds the agent `name`, a Claude Code agent with these `NETWORK` rules,
/// and approves them.
fn network_agent(scratch: &Scratch, name: &str, rules: &[&str]) {
    let lines: Vec<String> = (rules.iter())
        .map(|rule| format!("NETWORK {rule}"))
        .collect();
    granted_agent(scratch, name, &lines);
}

/// Builds the agent `name`, a Claude Code agent with these lines, each of
/// which is a grant, and approves them.
fn granted_agent(scratch: &Scratch, name: &str, lines: &[impl AsRef<str>]) {
    let lines: String = (lines.iter())
        .map(|line| format!("{}\n", line.as_ref()))
        .collect();
    let dir = scratch.project(
        name,
        &format!("AGENT claude\nOS minimal\n{lines}POLICY -\n"),
    );
    let file = scratch.root.join(format!("{name}.grants"));
    fs::write(&file, format!("AGENT claude\n{lines}POLICY -\n")).unwrap();
    scratch.build(&scratch.home, &dir, &file);
}

/// Asks whether `agent` may reach `destination`, and returns the exit
/// status, standard output, and standard error.
fn ask(scratch: &Scratch, agent: &str, destination: &str) -> (Option<i32>, String, String) {
    let flag = format!("--network={destination}");
    let output = scratch.ap(&["inspect", agent, &flag]);
    (output.status.code(), stdout(&output), stderr(&output))
}

/// Fails unless `agent` answers each destination with the line that
/// follows it, and the status of its sign.
fn answers(scratch: &Scratch, agent: &str, expected: &[(&str, &str)]) {
    for (destination, line) in expected {
        let (status, out, err) = ask(scratch, agent, destination);
        let sign = if line.starts_with('+') { 0 } else { 1 };
        assert_eq!(out, format!("{line}\n"), "{destination}: {err}");
        assert_eq!(status, Some(sign), "{destination}: {err}");
    }
}

/// The rules of the example under NETWORK in SPEC.md.
const EXAMPLE: &[&str] = &[
    "-",
    "+github.com",
    "-gist.github.com",
    "+https://codeberg.org/forgejo/forgejo",
];

// spec(ap inspect): It prints one line: `+` or `-`, the destination as you wrote it, and the rule that decides, named as `ap logs` names it for a network decision.
// spec(ap inspect): It exits 0 for `+` and 1 for `-`.
// spec(ap inspect): It decides from the agent's approved rules and its harness's hosts, as a run with no `--network` flag does.
#[test]
fn inspect_network_answers_with_the_sign_and_the_rule_that_decides() {
    let scratch = Scratch::new("network-example");
    network_agent(&scratch, "example", EXAMPLE);
    answers(
        &scratch,
        "example",
        &[
            (
                "https://github.com/torvalds/linux",
                "+ https://github.com/torvalds/linux  NETWORK +github.com",
            ),
            (
                "https://gist.github.com/x",
                "- https://gist.github.com/x  NETWORK -gist.github.com",
            ),
            (
                "https://codeberg.org/forgejo/forgejo/issues",
                "+ https://codeberg.org/forgejo/forgejo/issues  NETWORK +https://codeberg.org/forgejo/forgejo",
            ),
            (
                "https://codeberg.org/other/repo",
                "- https://codeberg.org/other/repo  the default",
            ),
            (
                "https://api.anthropic.com/v1/messages",
                "+ https://api.anthropic.com/v1/messages  the harness's hosts",
            ),
            (
                "https://api.openai.com/v1/responses",
                "- https://api.openai.com/v1/responses  the default",
            ),
            ("GitHub.com", "+ GitHub.com  NETWORK +github.com"),
        ],
    );
}

/// Without a bare rule, the default is `-`, as SPEC.md's NETWORK says, and
/// `ap inspect` shows it as `NETWORK -`.
#[test]
fn inspect_names_the_default_of_an_agentfile_with_no_bare_rule() {
    let scratch = Scratch::new("network-no-bare");
    let dir = scratch.project("named", "AGENT claude\nOS minimal\nNETWORK +github.com\n");
    let grants = "AGENT claude\nNETWORK -\nNETWORK +github.com\nPOLICY -\n";
    let file = scratch.root.join("named.grants");
    fs::write(&file, grants).unwrap();
    scratch.build(&scratch.home, &dir, &file);
    answers(
        &scratch,
        "named",
        &[
            ("github.com", "+ github.com  NETWORK +github.com"),
            ("example.com", "- example.com  the default"),
            (
                "api.anthropic.com",
                "+ api.anthropic.com  the harness's hosts",
            ),
        ],
    );
    let output = scratch.ap(&["inspect", "named"]);
    let shown: String = grants.lines().map(|line| format!("  {line}\n")).collect();
    assert!(
        stdout(&output).ends_with(&format!("grants:\n{shown}")),
        "{}",
        stdout(&output)
    );
    let output = scratch.ap(&["inspect", "--grants", "named"]);
    assert_eq!(stdout(&output), grants, "{}", stderr(&output));
}

// spec(ap inspect): A destination is written as a `NETWORK` rule writes one, without the sign: a URL, a host, a host with a port, or an address with or without a port.
#[test]
fn inspect_network_reads_each_form_of_destination() {
    let scratch = Scratch::new("network-forms");
    network_agent(
        &scratch,
        "forms",
        &["-", "+github.com", "+1.1.1.1", "+[2606:4700::1111]"],
    );
    answers(
        &scratch,
        "forms",
        &[
            (
                "https://github.com/x",
                "+ https://github.com/x  NETWORK +github.com",
            ),
            (
                "http://github.com",
                "+ http://github.com  NETWORK +github.com",
            ),
            ("github.com", "+ github.com  NETWORK +github.com"),
            ("github.com:22", "+ github.com:22  NETWORK +github.com"),
            ("1.1.1.1", "+ 1.1.1.1  NETWORK +1.1.1.1"),
            ("1.1.1.1:53", "+ 1.1.1.1:53  NETWORK +1.1.1.1"),
            (
                "[2606:4700::1111]",
                "+ [2606:4700::1111]  NETWORK +[2606:4700::1111]",
            ),
            (
                "[2606:4700::1111]:443",
                "+ [2606:4700::1111]:443  NETWORK +[2606:4700::1111]",
            ),
            ("1.0.0.1:53", "- 1.0.0.1:53  the default"),
        ],
    );
}

// spec(Commands): On bad usage, such as an argument that a command doesn't take, `ap` prints its usage, or what is wrong, on standard error, and exits with status 2.
// spec(ap inspect): A destination with a sign is bad usage, and the message says that `ap run --network` is where a rule goes.
#[test]
fn inspect_network_refuses_a_rule_with_its_sign() {
    let scratch = Scratch::new("network-sign");
    network_agent(&scratch, "signed", EXAMPLE);
    for destination in ["+github.com", "-gist.github.com", "+", "-"] {
        let (status, out, err) = ask(&scratch, "signed", destination);
        assert_eq!(status, Some(2), "{destination}: {err}");
        assert_eq!(out, "");
        assert!(err.contains("`ap run --network`"), "{destination}: {err}");
    }
}

// spec(ap inspect): A destination it can't read is bad usage, and so is `--network` with `--grants`.
#[test]
fn inspect_network_refuses_what_it_can_t_read() {
    let scratch = Scratch::new("network-unreadable");
    network_agent(&scratch, "unread", EXAMPLE);
    for destination in [
        "",
        "ftp://github.com/x",
        "https://",
        "https://github.com:0/x",
        "https://1.1.1.1/x",
        "https://github.com/a b",
        "kagi..com",
        "github.com:99999",
        "10.0.0.0/8",
        "[2606:4700::]/32",
        "2606:4700::1",
        "github.com/x",
    ] {
        let (status, out, err) = ask(&scratch, "unread", destination);
        assert_eq!(status, Some(2), "{destination:?}: {err}");
        assert_eq!(out, "", "{destination:?}");
        assert!(err.starts_with("ap: "), "{destination:?}: {err}");
    }
    for args in [
        &["inspect", "--grants", "unread", "--network=github.com"][..],
        &[
            "inspect",
            "unread",
            "--network=github.com",
            "--network=x.com",
        ],
        &["inspect", "unread", "--network"],
    ] {
        let output = scratch.ap(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(stdout(&output), "", "{args:?}");
        assert!(
            stderr(&output).contains("ap inspect [--grants | --network=destination] agent\n"),
            "{}",
            stderr(&output)
        );
    }
}

// spec(ap inspect): It starts no VM, resolves no name, and connects nowhere.
#[test]
fn inspect_network_answers_from_the_rules_alone() {
    let scratch = Scratch::new("network-alone");
    network_agent(&scratch, "alone", &["+", "+host.ap.internal"]);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let host = format!("host.ap.internal:{port}");
    // A run would find `localhost` at your host's loopback, and refuse it.
    answers(
        &scratch,
        "alone",
        &[
            (&host, &format!("+ {host}  NETWORK +host.ap.internal")),
            ("localhost", "+ localhost  the default"),
        ],
    );
    let accepted = listener.accept();
    assert!(
        matches!(&accepted, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "{accepted:?}"
    );
    let runs = scratch.ap(&["ps", "-a"]);
    assert_eq!(stdout(&runs).lines().count(), 1, "{}", stdout(&runs));
}

// spec(ap inspect): A destination without a port meets only the rules for every port.
// spec(ap inspect): A URL without a port has its scheme's port.
#[test]
fn inspect_network_without_a_port_meets_the_rules_for_every_port() {
    let scratch = Scratch::new("network-ports");
    network_agent(
        &scratch,
        "ports",
        &[
            "-",
            "+github.com:22",
            "+example.com",
            "-example.com:443",
            "+1.1.1.1:53",
        ],
    );
    answers(
        &scratch,
        "ports",
        &[
            ("github.com", "- github.com  the default"),
            ("github.com:22", "+ github.com:22  NETWORK +github.com:22"),
            ("example.com", "+ example.com  NETWORK +example.com"),
            (
                "example.com:443",
                "- example.com:443  NETWORK -example.com:443",
            ),
            (
                "https://example.com/",
                "- https://example.com/  NETWORK -example.com:443",
            ),
            (
                "http://example.com/",
                "+ http://example.com/  NETWORK +example.com",
            ),
            (
                "http://example.com:443/",
                "- http://example.com:443/  NETWORK -example.com:443",
            ),
            ("1.1.1.1", "- 1.1.1.1  the default"),
            ("1.1.1.1:53", "+ 1.1.1.1:53  NETWORK +1.1.1.1:53"),
        ],
    );
}

// spec(ap inspect): It decides from the agent's approved rules and its harness's hosts, as a run with no `--network` flag does.
#[test]
fn inspect_network_treats_a_url_path_as_the_proxy_does() {
    let scratch = Scratch::new("network-paths");
    network_agent(
        &scratch,
        "paths",
        &["-", "+https://github.com/jgabor", "+gitlab.com"],
    );
    let path = "the request path";
    answers(
        &scratch,
        "paths",
        &[
            (
                "https://github.com/jgabor/agent-plus",
                "+ https://github.com/jgabor/agent-plus  NETWORK +https://github.com/jgabor",
            ),
            (
                "https://github.com/%6Agabor/x",
                "+ https://github.com/%6Agabor/x  NETWORK +https://github.com/jgabor",
            ),
            (
                "https://github.com/jgabor-evil",
                "- https://github.com/jgabor-evil  the default",
            ),
            (
                "https://github.com/jgabor/../x",
                &format!("- https://github.com/jgabor/../x  {path}"),
            ),
            (
                "https://github.com/jgabor%2Fx",
                &format!("- https://github.com/jgabor%2Fx  {path}"),
            ),
            (
                "https://github.com/jgabor//x",
                &format!("- https://github.com/jgabor//x  {path}"),
            ),
            (
                "https://github.com/jgabor/a;b",
                &format!("- https://github.com/jgabor/a;b  {path}"),
            ),
            (
                "https://github.com/jgabor/x?tab=readme",
                "+ https://github.com/jgabor/x?tab=readme  NETWORK +https://github.com/jgabor",
            ),
            (
                "https://github.com/jgabor/x#readme",
                &format!("- https://github.com/jgabor/x#readme  {path}"),
            ),
            // A host without URL rules has no path to check.
            (
                "https://gitlab.com/a//b",
                "+ https://gitlab.com/a//b  NETWORK +gitlab.com",
            ),
        ],
    );
}

// spec(ap inspect): It decides from the agent's approved rules and its harness's hosts, as a run with no `--network` flag does.
#[test]
fn inspect_network_decides_an_address_by_the_ip_rules_and_loopback() {
    let scratch = Scratch::new("network-addresses");
    network_agent(
        &scratch,
        "addresses",
        &["+", "-10.0.0.0/8", "+10.1.0.0/16", "+127.0.0.1"],
    );
    let loopback = "your host's loopback, which only host.ap.internal reaches";
    answers(
        &scratch,
        "addresses",
        &[
            ("10.1.2.3", "+ 10.1.2.3  NETWORK +10.1.0.0/16"),
            ("10.2.0.1:22", "- 10.2.0.1:22  NETWORK -10.0.0.0/8"),
            (
                "[::ffff:10.2.0.1]",
                "- [::ffff:10.2.0.1]  NETWORK -10.0.0.0/8",
            ),
            ("192.0.2.1", "+ 192.0.2.1  the default"),
            ("127.0.0.1:8080", &format!("- 127.0.0.1:8080  {loopback}")),
            ("[::1]", &format!("- [::1]  {loopback}")),
        ],
    );
}

// spec(ap inspect): For a name, it gives the decision by name.
// spec(ap inspect): When that is `+`, it says on standard error that a run can still deny the connection: when your host's resolver gives the name no address, by an IP rule, your host's loopback, cloud metadata, or a local address, for the address the name resolves to, or by the name check.
#[test]
fn inspect_network_decides_a_name_by_name_and_says_what_a_run_still_checks() {
    let scratch = Scratch::new("network-names");
    network_agent(&scratch, "names", &["+", "-1.1.1.1", "-evil.net"]);
    let (status, out, err) = ask(&scratch, "names", "one.one.one.one");
    assert_eq!(
        (status, out.as_str()),
        (Some(0), "+ one.one.one.one  the default\n")
    );
    assert_eq!(
        err,
        "ap: a run can still deny a connection to one.one.one.one: when your host's resolver gives the name no address, by an IP rule, your host's loopback, cloud metadata, or a local address, for the address it resolves to, or by the name check\n"
    );
    for (destination, line) in [
        ("api.evil.net", "- api.evil.net  NETWORK -evil.net"),
        ("1.1.1.1", "- 1.1.1.1  NETWORK -1.1.1.1"),
        ("1.0.0.1", "+ 1.0.0.1  the default"),
    ] {
        let (status, out, err) = ask(&scratch, "names", destination);
        assert_eq!(out, format!("{line}\n"), "{destination}");
        let sign = if line.starts_with('+') { 0 } else { 1 };
        assert_eq!(status, Some(sign), "{destination}");
        assert_eq!(err, "", "{destination}");
    }
    // An IP rule never decides a name, though it may deny every address.
    network_agent(
        &scratch,
        "walled",
        &["-", "+github.com", "-0.0.0.0/0", "-[::]/0"],
    );
    answers(
        &scratch,
        "walled",
        &[("github.com", "+ github.com  NETWORK +github.com")],
    );
    // Your host's name is decided by name too, before its loopback address
    // meets an IP rule.
    network_agent(
        &scratch,
        "yours",
        &["-", "+https://host.ap.internal/allowed", "-127.0.0.1"],
    );
    network_agent(&scratch, "closed", &["-"]);
    for (agent, destination, line) in [
        (
            "yours",
            "https://host.ap.internal/allowed",
            "+ https://host.ap.internal/allowed  NETWORK +https://host.ap.internal/allowed",
        ),
        (
            "yours",
            "https://host.ap.internal/denied",
            "- https://host.ap.internal/denied  the default",
        ),
        (
            "closed",
            "host.ap.internal",
            "- host.ap.internal  the default",
        ),
        (
            "closed",
            "host.ap.internal:8080",
            "- host.ap.internal:8080  the default",
        ),
    ] {
        answers(&scratch, agent, &[(destination, line)]);
    }
}

/// Fails unless `agent` allows each destination, and its note names the ways
/// a run can still deny any name, then `more`.
fn notes_name(scratch: &Scratch, agent: &str, destinations: &[&str], more: &str) {
    for destination in destinations {
        let (status, _, err) = ask(scratch, agent, destination);
        assert_eq!(status, Some(0), "{destination}: {err}");
        let checks = ": when your host's resolver gives the name no address, by an IP rule, your host's loopback, cloud metadata, or a local address, for the address it resolves to,";
        let (_, named) = err
            .split_once(checks)
            .unwrap_or_else(|| panic!("{destination}: {err}"));
        assert_eq!(named, format!(" {more}\n"), "{destination}");
    }
}

/// The end of the note for a name whose traffic the proxy doesn't read.
const NAME_CHECK: &str = "or by the name check";

// spec(ap inspect): For a host with URL rules, asked about without a URL, it also names a `-` URL rule, the request path, and, for traffic that isn't HTTP, the host's URL rules.
#[test]
fn inspect_network_says_what_a_host_s_url_rules_can_still_deny() {
    let scratch = Scratch::new("network-url-rules");
    let more = "by the name check, by a `-` URL rule or the request path, or by the host's URL rules, for traffic that isn't HTTP";
    // The `-` URL rule also has the proxy decrypt the host, but the host's
    // URL rules are what deny UDP to it.
    let closed = ["-", "+codeberg.org", "-https://codeberg.org/private/"];
    network_agent(&scratch, "closed", &closed);
    let hosts = ["codeberg.org", "codeberg.org:443", "codeberg.org:22"];
    notes_name(&scratch, "closed", &hosts, more);
    // A URL has its request, which the answer decided.
    let url = ["https://codeberg.org/forgejo"];
    notes_name(&scratch, "closed", &url, NAME_CHECK);
    network_agent(&scratch, "open", &["+", "-https://codeberg.org/private/"]);
    notes_name(&scratch, "open", &["codeberg.org"], more);
    notes_name(&scratch, "open", &["github.com"], NAME_CHECK);
}

// spec(ap inspect): For any other host asked about without a URL, it also names the host's decryption when that denies UDP, such as QUIC, on the port you give, or on any port if you give none.
#[test]
fn inspect_network_says_that_a_host_s_decryption_can_still_deny_udp() {
    let scratch = Scratch::new("network-decryption");
    let more = "by the name check, or by the host's decryption, for UDP such as QUIC";
    // A narrower `-` rule under a `+` rule.
    network_agent(&scratch, "narrowed", EXAMPLE);
    notes_name(
        &scratch,
        "narrowed",
        &["github.com", "github.com:443", "github.com:22"],
        more,
    );
    let url = ["https://github.com/x"];
    notes_name(&scratch, "narrowed", &url, NAME_CHECK);
    // A harness host is decrypted only for its key.
    let api = [
        "api.anthropic.com",
        "api.anthropic.com:443",
        "api.anthropic.com:22",
    ];
    notes_name(&scratch, "narrowed", &api, NAME_CHECK);
    granted_agent(&scratch, "keyed", &["AUTH key", "NETWORK -"]);
    notes_name(&scratch, "keyed", &api, more);
    // A hidden secret's bound host, but not a visible one's.
    let secrets = [
        "SECRET HIDDEN @hidden.example.com",
        "SECRET SHOWN @shown.example.com visible",
        "NETWORK -",
        "NETWORK +example.com",
    ];
    granted_agent(&scratch, "secrets", &secrets);
    let hidden = [
        "hidden.example.com",
        "HIDDEN.example.com:443",
        "hidden.example.com:22",
    ];
    notes_name(&scratch, "secrets", &hidden, more);
    notes_name(&scratch, "secrets", &["shown.example.com"], NAME_CHECK);
}

// spec(Commands): A command fails when the agent or the run that it acts on doesn't exist.
// spec(Commands): One that fails says why on standard error, and exits with status 125 if it is `ap run`, `ap attach`, `ap exec`, `ap acp`, `ap api`, `ap mcp`, `ap boot`, or `ap inspect --network`, and with status 1 if it is any other.
// spec(ap inspect): If the agent has no approved grants, it says so on standard error and exits with status 125.
#[test]
fn inspect_network_exits_125_when_it_can_t_answer() {
    let scratch = Scratch::new("network-unknown");
    let (status, out, err) = ask(&scratch, "missing", "github.com");
    assert_eq!((status, out.as_str()), (Some(125), ""));
    assert_eq!(err, "ap: no agent named missing\n");
    network_agent(&scratch, "unapproved", EXAMPLE);
    fs::remove_dir_all(scratch.home.join(".local/share/ap/approvals")).unwrap();
    let (status, out, err) = ask(&scratch, "unapproved", "github.com");
    assert_eq!((status, out.as_str()), (Some(125), ""));
    assert!(err.starts_with("ap: no grants are approved for "), "{err}");
}
