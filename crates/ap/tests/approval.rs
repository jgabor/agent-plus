//! `ap build` asks you to approve an Agentfile's grants, by "How approval
//! works" under SPEC.md's Grants section: on a terminal, without one, and
//! with `--approve=<file>`.

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "the tests that use them need Linux")
)]

mod common;

use std::ffi::CStr;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;
use std::thread;

use store::{Agents, Approvals, Runs};

/// A test's own directory, with a home directory in it.
struct Scratch {
    root: PathBuf,
    home: PathBuf,
}

/// What a run of `ap` on a terminal did.
struct Run {
    code: Option<i32>,
    /// Everything it wrote to the terminal.
    screen: String,
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("approval")
            .join(name);
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        common::seed_os(&home.join(".local/share/ap"));
        Scratch {
            root: root.canonicalize().unwrap(),
            home: home.canonicalize().unwrap(),
        }
    }

    /// Makes the directory `name` with an Agentfile and a file to add, and
    /// returns its path.
    fn project(&self, name: &str, agentfile: &str) -> PathBuf {
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Agentfile"), agentfile).unwrap();
        common::pin_harness(&self.home, &dir);
        fs::write(dir.join("data"), "one").unwrap();
        dir
    }

    fn command(&self, dir: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ap"));
        command
            .args(args)
            .current_dir(dir)
            .env_clear()
            .env("HOME", &self.home);
        command
    }

    /// Runs `ap` in `dir` with no terminal: standard input is empty.
    fn ap(&self, dir: &Path, args: &[&str]) -> Output {
        self.command(dir, args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    /// Runs `ap` in `dir` on a new terminal, after typing `typed` into it.
    fn on_terminal(&self, dir: &Path, args: &[&str], typed: &str) -> Run {
        let (mut master, slave) = terminal();
        let mut command = self.command(dir, args);
        command
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave);
        master.write_all(typed.as_bytes()).unwrap();
        let mut child = command.spawn().unwrap();
        // The child holds the only copies of the terminal's other end now, so
        // reading ends when it exits.
        drop(command);
        let reader = thread::spawn(move || {
            let mut screen = Vec::new();
            let mut buffer = [0; 4096];
            loop {
                match master.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => screen.extend_from_slice(&buffer[..n]),
                    // Linux reports the other end closing as an error.
                    Err(_) => break,
                }
            }
            String::from_utf8_lossy(&screen).replace("\r\n", "\n")
        });
        let status = child.wait().unwrap();
        Run {
            code: status.code(),
            screen: reader.join().unwrap(),
        }
    }

    fn store(&self) -> PathBuf {
        self.home.join(".local/share/ap")
    }

    fn built(&self, name: &str) -> bool {
        Agents::new(self.store()).get(name).unwrap().is_some()
    }

    /// How many layers the store holds.
    fn layers(&self) -> usize {
        fs::read_dir(self.store().join("zstd-layers"))
            .unwrap()
            .count()
    }

    /// How many runs the store records, and how many keep pending changes.
    fn runs(&self) -> (usize, usize) {
        let runs = Runs::new(self.store());
        (
            runs.list().unwrap().runs.len(),
            runs.list_pending().unwrap().len(),
        )
    }

    /// The grants approved for the Agentfile in `dir`, as their text form.
    fn approved(&self, dir: &Path) -> Option<String> {
        let agentfile = dir.join("Agentfile").canonicalize().unwrap();
        let approvals = Approvals::new(self.store());
        approvals
            .get(&agentfile)
            .unwrap()
            .map(|grants| grants.to_string())
    }
}

/// Opens a new pseudo-terminal, and returns both of its ends.
fn terminal() -> (File, File) {
    // `ptsname` returns a static buffer on some hosts, so one test at a time
    // calls it.
    static PTSNAME: Mutex<()> = Mutex::new(());
    // SAFETY: each call is checked, and the descriptor is owned by the
    // returned `File` alone. The name is copied out under the lock.
    unsafe {
        let fd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(fd >= 0, "posix_openpt failed");
        let master = File::from_raw_fd(fd);
        assert_eq!(libc::grantpt(fd), 0, "grantpt failed");
        assert_eq!(libc::unlockpt(fd), 0, "unlockpt failed");
        let name = {
            let _lock = PTSNAME.lock().unwrap();
            let name = libc::ptsname(fd);
            assert!(!name.is_null(), "ptsname failed");
            CStr::from_ptr(name).to_str().unwrap().to_string()
        };
        let slave = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(name)
            .unwrap();
        (master, slave)
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

const NOTES: &str = "AGENT claude\nOS minimal\nADD ./data\nNETWORK -\nNETWORK +github.com\n";

// spec(Grants): On the first `ap build` of an Agentfile, `ap` lists its grants and asks you to approve them.
#[test]
fn yes_on_a_terminal_builds_and_keeps_the_approval() {
    let scratch = Scratch::new("yes");
    let dir = scratch.project("notes", NOTES);
    let run = scratch.on_terminal(&dir, &["build"], "y\n");
    assert_eq!(run.code, Some(0), "{}", run.screen);
    assert!(
        run.screen
            .contains("asks for these grants:\n  AGENT claude\n  NETWORK -\n  NETWORK +github.com\n  POLICY -\n"),
        "{}",
        run.screen
    );
    assert!(
        run.screen.contains("Approve them? [y/N] "),
        "{}",
        run.screen
    );
    assert!(run.screen.contains("agent notes"), "{}", run.screen);
    assert!(scratch.built("notes"));
    assert_eq!(
        scratch.approved(&dir).as_deref(),
        Some("AGENT claude\nNETWORK -\nNETWORK +github.com\nPOLICY -\n")
    );
}

// spec(Grants): On the first `ap build` of an Agentfile, `ap` lists its grants and asks you to approve them.
#[test]
fn no_on_a_terminal_builds_nothing() {
    let scratch = Scratch::new("no");
    let dir = scratch.project("notes", NOTES);
    for typed in ["n\n", "\n", "maybe\n", "\u{4}"] {
        let run = scratch.on_terminal(&dir, &["build"], typed);
        assert_eq!(run.code, Some(1), "{typed:?}: {}", run.screen);
        assert!(
            run.screen.contains("Approve them? [y/N] "),
            "{}",
            run.screen
        );
        assert!(run.screen.contains("nothing was built"), "{}", run.screen);
        assert!(!run.screen.contains("built ADD"), "{}", run.screen);
    }
    assert!(!scratch.built("notes"));
    // The store holds only the OS layer it started with.
    assert_eq!(scratch.layers(), 1);
    assert_eq!(scratch.approved(&dir), None);
}

// spec(Grants): On the first `ap build` of an Agentfile, `ap` lists its grants and asks you to approve them.
#[test]
fn the_first_build_of_the_example_asks_for_its_grants() {
    let scratch = Scratch::new("example");
    let agentfile = common::example(&scratch.root.join("notes"));
    let dir = scratch.project("notes", &agentfile);
    let run = scratch.on_terminal(&dir, &["build"], "n\n");
    assert_eq!(run.code, Some(1), "{}", run.screen);
    // A secret without `visible` is hidden, and `AGENT claude` stands for
    // the hosts that Claude Code needs.
    let expected = format!(
        "asks for these grants:\n  AGENT claude\n  PATH {} rw\n  \
         SECRET GITHUB_PERSONAL_ACCESS_TOKEN @api.githubcopilot.com\n  \
         NETWORK -\n  NETWORK +api.githubcopilot.com\n  \
         NETWORK +github.com\n  \
         NETWORK +https://codeberg.org/forgejo/forgejo\n  \
         NETWORK +kagi.com\n  NETWORK +mcp.context7.com\n  POLICY -\n\
         Approve them? [y/N] ",
        scratch.root.join("output.log").display()
    );
    assert!(run.screen.contains(&expected), "{}", run.screen);
    assert!(run.screen.contains("nothing was built"), "{}", run.screen);
    assert!(!scratch.built("notes"));
}

// spec(Grants): A build that only narrows grants does not ask, and neither does a change that touches no grant, such as a new `PLUGIN`.
#[test]
fn a_later_build_with_the_same_grants_does_not_ask() {
    let scratch = Scratch::new("same");
    let dir = scratch.project("notes", NOTES);
    assert_eq!(scratch.on_terminal(&dir, &["build"], "y\n").code, Some(0));
    // An answer is typed, so a prompt would get `n` and fail the build.
    let run = scratch.on_terminal(&dir, &["build"], "n\n");
    assert_eq!(run.code, Some(0), "{}", run.screen);
    assert!(!run.screen.contains("Approve"), "{}", run.screen);
    fs::write(
        dir.join("Agentfile"),
        "AGENT claude\nOS minimal\nADD ./data\nMODEL opus\nNETWORK -\n",
    )
    .unwrap();
    let run = scratch.on_terminal(&dir, &["build"], "n\n");
    assert_eq!(run.code, Some(0), "{}", run.screen);
    assert!(!run.screen.contains("Approve"), "{}", run.screen);
}

// spec(PORT): `PORT` is not a [grant](#grants), so it needs no approval.
#[test]
fn port_is_no_grant_so_adding_one_does_not_ask() {
    let scratch = Scratch::new("port");
    let dir = scratch.project("notes", NOTES);
    assert_eq!(scratch.on_terminal(&dir, &["build"], "y\n").code, Some(0));
    let approved = scratch.approved(&dir);
    let ports = format!("{NOTES}PORT 5173\nPORT 8080 9000\n");
    fs::write(dir.join("Agentfile"), ports).unwrap();
    // An answer is typed, so a prompt would get `n` and fail the build.
    let run = scratch.on_terminal(&dir, &["build"], "n\n");
    assert_eq!(run.code, Some(0), "{}", run.screen);
    assert!(!run.screen.contains("Approve"), "{}", run.screen);
    assert_eq!(scratch.approved(&dir), approved);
}

// spec(PERMISSIONS): `PERMISSIONS` grants nothing on your host, so it needs no approval.
#[test]
fn permissions_is_no_grant_so_adding_a_rule_does_not_ask() {
    let scratch = Scratch::new("permissions");
    let shared = format!("{NOTES}SHARE ./data /srv/data ro\n");
    let dir = scratch.project("notes", &shared);
    assert_eq!(scratch.on_terminal(&dir, &["build"], "y\n").code, Some(0));
    let approved = scratch.approved(&dir);
    let rules = format!("{shared}PERMISSIONS -read:/srv/data\nPERMISSIONS +write:/srv\n");
    fs::write(dir.join("Agentfile"), rules).unwrap();
    // An answer is typed, so a prompt would get `n` and fail the build.
    let run = scratch.on_terminal(&dir, &["build"], "n\n");
    assert_eq!(run.code, Some(0), "{}", run.screen);
    assert!(!run.screen.contains("Approve"), "{}", run.screen);
    assert_eq!(scratch.approved(&dir), approved);
}

// spec(Grants): A later build that **widens** a grant asks again and shows what changed.
// spec(Grants): It doesn't matter who edited the Agentfile, so a wider grant that arrives through `git pull` or `ap apply` is caught at your next build.
#[test]
fn a_wider_grant_asks_again_and_shows_only_the_change() {
    let scratch = Scratch::new("wider");
    let dir = scratch.project("notes", NOTES);
    assert_eq!(scratch.on_terminal(&dir, &["build"], "y\n").code, Some(0));
    fs::write(
        dir.join("Agentfile"),
        format!("{NOTES}NETWORK +crates.io\n"),
    )
    .unwrap();
    let run = scratch.on_terminal(&dir, &["build"], "n\n");
    assert_eq!(run.code, Some(1), "{}", run.screen);
    assert!(
        run.screen.contains(
            "asks for more than you approved:\n  NETWORK +crates.io\nApprove them? [y/N] "
        ),
        "{}",
        run.screen
    );
    let run = scratch.on_terminal(&dir, &["build"], "yes\n");
    assert_eq!(run.code, Some(0), "{}", run.screen);
    assert!(
        scratch
            .approved(&dir)
            .unwrap()
            .contains("NETWORK +crates.io\n")
    );
}

// spec(Grants): any network change other than adding a `-` rule or removing a `+` rule outside the next two cases, including a change in the harness hosts that stay allowed under `NETWORK -`
// spec(NETWORK): The hosts follow from `AGENT`, so the grants you approve name the harness, not its hosts.
// spec(NETWORK): A build that changes the harness under `NETWORK -` asks again, and names the hosts the new harness adds.
#[test]
fn another_harness_under_network_deny_asks_again_and_lists_its_hosts() {
    let scratch = Scratch::new("harness");
    let dir = scratch.project("notes", NOTES);
    assert_eq!(scratch.on_terminal(&dir, &["build"], "y\n").code, Some(0));
    let codex = NOTES.replace("AGENT claude", "AGENT codex:0.169.0");
    fs::write(dir.join("Agentfile"), &codex).unwrap();
    common::pin_harness(&scratch.home, &dir);
    let run = scratch.on_terminal(&dir, &["build"], "n\n");
    assert_eq!(run.code, Some(1), "{}", run.screen);
    assert!(
        run.screen.contains(
            "asks for more than you approved:\n  AGENT codex, which may reach \
             api.openai.com, auth.openai.com, and chatgpt.com\nApprove them? [y/N] "
        ),
        "{}",
        run.screen
    );
    let run = scratch.on_terminal(&dir, &["build"], "y\n");
    assert_eq!(run.code, Some(0), "{}", run.screen);
    let inspect = scratch.ap(&dir, &["inspect", "--grants", "notes"]);
    assert_eq!(
        stdout(&inspect),
        "AGENT codex\nNETWORK -\nNETWORK +github.com\nPOLICY -\n",
        "{}",
        stderr(&inspect)
    );
}

// spec(NETWORK under OpenCode): Under OpenCode, the harness hosts follow from `AGENT` and from the provider that `MODEL` names, so the grants you approve name the harness and the provider, not their hosts.
// spec(NETWORK under OpenCode): A build that changes `MODEL`'s provider under `NETWORK -` asks again, and names the hosts the new provider adds, as a change of harness does.
// spec(Grants under OpenCode): With `AUTH key` under OpenCode, a `MODEL` whose provider's key is in another variable widens a grant.
#[test]
fn another_provider_under_opencode_asks_again_and_lists_its_hosts_and_key() {
    let scratch = Scratch::new("provider");
    let anthropic = NOTES.replace(
        "AGENT claude",
        "AGENT opencode:2.5.1\nMODEL anthropic/claude-haiku-5-5\nAUTH key",
    );
    let dir = scratch.project("notes", &anthropic);
    let grants = |provider: &str| {
        let inspect = scratch.ap(&dir, &["inspect", "--grants", "notes"]);
        let rest = "AUTH key\nNETWORK -\nNETWORK +github.com\nPOLICY -\n";
        let expected = format!("AGENT opencode {provider}\n{rest}");
        assert_eq!(stdout(&inspect), expected, "{}", stderr(&inspect));
    };
    assert_eq!(scratch.on_terminal(&dir, &["build"], "y\n").code, Some(0));
    grants("anthropic");
    let openai = anthropic.replace("anthropic/claude-haiku-5-5", "openai/gpt-5.5");
    fs::write(dir.join("Agentfile"), openai).unwrap();
    let run = scratch.on_terminal(&dir, &["build"], "n\n");
    assert_eq!(run.code, Some(1), "{}", run.screen);
    assert!(
        run.screen.contains(
            "asks for more than you approved:\n  AGENT opencode openai, which may reach \
             api.openai.com, auth.openai.com, and chatgpt.com\n  \
             AUTH key, which reads OPENAI_API_KEY\nApprove them? [y/N] "
        ),
        "{}",
        run.screen
    );
    let run = scratch.on_terminal(&dir, &["build"], "y\n");
    assert_eq!(run.code, Some(0), "{}", run.screen);
    grants("openai");
}

// spec(NETWORK): It leaves out a host when an approved host rule allows it on every port and no `-` rule, such as one for IP addresses, denies a connection to it, unless it has a URL rule, a narrower `-` rule beneath a `+` rule that covers it, or a secret bound to it, so with `+api.openai.com` approved, a change to `AGENT codex` names only `auth.openai.com` and `chatgpt.com`.
// spec(NETWORK): When the approved rules allow every host that the new harness adds, the build doesn't ask.
#[test]
fn another_harness_leaves_out_the_hosts_that_approved_rules_allow() {
    let scratch = Scratch::new("harness-allowed");
    let claude = NOTES.replace("+github.com", "+api.openai.com");
    let dir = scratch.project("notes", &claude);
    assert_eq!(scratch.on_terminal(&dir, &["build"], "y\n").code, Some(0));
    let codex = claude.replace("AGENT claude", "AGENT codex:0.169.0");
    fs::write(dir.join("Agentfile"), codex).unwrap();
    common::pin_harness(&scratch.home, &dir);
    let run = scratch.on_terminal(&dir, &["build"], "n\n");
    assert_eq!(run.code, Some(1), "{}", run.screen);
    assert!(
        run.screen.contains(
            "asks for more than you approved:\n  AGENT codex, which may reach \
             auth.openai.com and chatgpt.com\nApprove them? [y/N] "
        ),
        "{}",
        run.screen
    );
    // Rules that allow every host codex adds leave nothing to ask, so a
    // build without a terminal goes ahead.
    let open = NOTES.replace("+github.com", "+openai.com\nNETWORK +chatgpt.com");
    let dir = scratch.project("open", &open);
    assert_eq!(scratch.on_terminal(&dir, &["build"], "y\n").code, Some(0));
    let codex = open.replace("AGENT claude", "AGENT codex:0.169.0");
    fs::write(dir.join("Agentfile"), codex).unwrap();
    common::pin_harness(&scratch.home, &dir);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

// spec(Grants): The approval is stored with the Agentfile's canonical path, not with the agent's name, so another directory never inherits it.
#[test]
fn the_same_agentfile_in_another_directory_asks_again() {
    let scratch = Scratch::new("another");
    let dir = scratch.project("notes", NOTES);
    assert_eq!(scratch.on_terminal(&dir, &["build"], "y\n").code, Some(0));
    let copy = scratch.project("copy", NOTES);
    let run = scratch.on_terminal(&copy, &["build", "-t", "notes", "--replace"], "n\n");
    assert_eq!(run.code, Some(1), "{}", run.screen);
    assert!(
        run.screen.contains("asks for these grants:"),
        "{}",
        run.screen
    );
    // A link to the same directory reaches the same Agentfile.
    std::os::unix::fs::symlink(&dir, scratch.root.join("link")).unwrap();
    let link = scratch.root.join("link");
    let run = scratch.on_terminal(&link, &["build"], "n\n");
    assert_eq!(run.code, Some(0), "{}", run.screen);
}

// spec(Grants): Without a terminal, a build or run that needs approval fails, unless the run is a session, which asks its client (see [Questions](#questions)).
#[test]
fn without_a_terminal_a_first_build_fails_and_lists_the_grants() {
    let scratch = Scratch::new("no-terminal");
    let dir = scratch.project("notes", NOTES);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
    assert_eq!(
        stderr(&output),
        "ap: Agentfile asks for these grants:\n  AGENT claude\n  NETWORK -\n  NETWORK +github.com\n  POLICY -\n\
         ap: approve them on a terminal, or with `--approve=<file>`\n"
    );
    assert!(!scratch.built("notes"));
    assert_eq!(scratch.approved(&dir), None);
}

// spec(POLICY): In the [grants](#grants) of an agent, `ap build` lists who the agent may call, even when that is no agent.
#[test]
fn an_agentfile_with_neither_line_asks_as_one_with_network_and_policy_deny() {
    let scratch = Scratch::new("neither");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nADD ./data\n");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        "ap: Agentfile asks for these grants:\n  AGENT claude\n  NETWORK -\n  POLICY -\n\
         ap: approve them on a terminal, or with `--approve=<file>`\n"
    );
    assert_eq!(scratch.on_terminal(&dir, &["build"], "y\n").code, Some(0));
    // Another harness adds its hosts, and each line that opens a default
    // widens, so the build asks again.
    let codex = "AGENT codex:0.169.0\nOS minimal\nADD ./data\n";
    for (lines, asked) in [
        (
            "",
            "AGENT codex, which may reach api.openai.com, auth.openai.com, and chatgpt.com",
        ),
        ("NETWORK +\n", "NETWORK + replaces NETWORK -"),
        ("POLICY +\n", "POLICY + replaces POLICY -"),
    ] {
        let agentfile = if lines.is_empty() {
            codex.to_owned()
        } else {
            format!("AGENT claude\nOS minimal\nADD ./data\n{lines}")
        };
        fs::write(dir.join("Agentfile"), agentfile).unwrap();
        common::pin_harness(&scratch.home, &dir);
        let run = scratch.on_terminal(&dir, &["build"], "n\n");
        assert_eq!(run.code, Some(1), "{asked}: {}", run.screen);
        assert!(
            run.screen.contains(&format!(
                "asks for more than you approved:\n  {asked}\nApprove them? [y/N] "
            )),
            "{}",
            run.screen
        );
    }
    // A `-` rule on its own changes nothing, and nothing warns about it.
    let stranger = scratch.project(
        "stranger",
        "AGENT claude\nOS minimal\nADD ./data\nPOLICY -stranger\n",
    );
    let output = scratch.ap(&stranger, &["build"]);
    assert_eq!(
        stderr(&output),
        "ap: Agentfile asks for these grants:\n  AGENT claude\n  NETWORK -\n  POLICY -\n  \
         POLICY -stranger\nap: approve them on a terminal, or with `--approve=<file>`\n"
    );
}

// spec(Grants): `--approve=<file>`, on `ap build` and `ap run`, approves exactly the grants listed in `<file>`, in the format that `ap inspect --grants` prints, and fails if the Agentfile asks for more.
#[test]
fn approve_with_a_file_builds_or_lists_what_is_more() {
    let scratch = Scratch::new("file");
    let dir = scratch.project("notes", NOTES);
    let file = scratch.root.join("grants");
    let approve = format!("--approve={}", file.display());
    fs::write(&file, "AGENT claude\nNETWORK -\nPOLICY -\n").unwrap();
    let output = scratch.ap(&dir, &["build", &approve]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        format!(
            "ap: Agentfile asks for more than {} approves:\n  NETWORK +github.com\n",
            file.display()
        )
    );
    assert!(!scratch.built("notes"));

    fs::write(
        &file,
        "# CI\nAGENT claude\nNETWORK -\nNETWORK +github.com\nPOLICY -\n",
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build", &approve]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(scratch.built("notes"));
    // The build is approved now, so it needs no file.
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

#[test]
fn a_bad_approve_file_is_an_error() {
    let scratch = Scratch::new("bad-file");
    let dir = scratch.project("notes", NOTES);
    let file = scratch.root.join("grants");
    fs::write(&file, "NETWORK -\nSHARE ./x\nPOLICY +\n").unwrap();
    let output = scratch.ap(&dir, &["build", &format!("--approve={}", file.display())]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        format!("{}:2: unknown grant `SHARE`\n", file.display())
    );
    let output = scratch.ap(&dir, &["build", "--approve=missing"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).starts_with("ap: missing: "),
        "{}",
        stderr(&output)
    );
    for args in [
        &["build", "--approve="][..],
        &["build", "--approve=a", "--approve=b"],
    ] {
        assert_eq!(scratch.ap(&dir, args).status.code(), Some(2), "{args:?}");
    }
}

// spec(Grants): Approval prompts escape control characters and bidirectional overrides in paths, names, and hosts, so a grant shows as it is.
#[test]
fn the_prompt_escapes_what_would_hide() {
    let scratch = Scratch::new("escapes");
    let hidden = scratch.root.join("\u{202e}txt.sh");
    fs::write(&hidden, "two").unwrap();
    scratch.project(
        "n\u{202e}otes",
        "AGENT claude\nOS minimal\nADD \"../\u{202e}txt.sh\" /x\nENV A \"$B\"\nNETWORK -\n",
    );
    let args = ["build", "-t", "notes", "n\u{202e}otes"];
    let run = scratch.on_terminal(&scratch.root, &args, "n\n");
    assert_eq!(run.code, Some(1), "{}", run.screen);
    let shown = format!("  PATH {}/\\u{{202e}}txt.sh\n", scratch.root.display());
    assert!(run.screen.contains(&shown), "{}", run.screen);
    assert!(
        run.screen
            .contains("n\\u{202e}otes/Agentfile asks for these grants:"),
        "{}",
        run.screen
    );
    assert!(!run.screen.contains('\u{202e}'), "{}", run.screen);
}

// spec(Grants): Approval prompts also escape each character that you can't see: whitespace other than a space, the blank braille pattern, and what Unicode calls a format character or default ignorable, such as a zero width space.
#[test]
fn the_prompt_tells_two_paths_apart_by_a_character_you_cant_see() {
    let scratch = Scratch::new("unseen");
    // APFS takes the two names for one, so each is in its own directory.
    for (parent, name) in [("a", "notes.txt"), ("b", "notes\u{200b}.txt")] {
        fs::create_dir(scratch.root.join(parent)).unwrap();
        fs::write(scratch.root.join(parent).join(name), "two").unwrap();
    }
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nADD ../a/notes.txt /x\nADD ../b/notes\u{200b}.txt /y\nNETWORK -\n",
    );
    let run = scratch.on_terminal(&dir, &["build"], "n\n");
    assert_eq!(run.code, Some(1), "{}", run.screen);
    for name in ["a/notes.txt", "b/notes\\u{200b}.txt"] {
        let shown = format!("  PATH {}/{name}\n", scratch.root.display());
        assert!(run.screen.contains(&shown), "{}", run.screen);
    }
    assert!(!run.screen.contains('\u{200b}'), "{}", run.screen);
}

// spec(Grants): The approval is stored with the Agentfile's canonical path, not with the agent's name, so another directory never inherits it.
#[test]
fn a_linked_agentfile_is_approved_by_where_it_really_is() {
    let scratch = Scratch::new("linked");
    let real = scratch.project("real", NOTES);
    let dir = scratch.project("notes", NOTES);
    fs::remove_file(dir.join("Agentfile")).unwrap();
    std::os::unix::fs::symlink(real.join("Agentfile"), dir.join("Agentfile")).unwrap();
    let run = scratch.on_terminal(&dir, &["build"], "y\n");
    assert_eq!(run.code, Some(0), "{}", run.screen);
    assert!(scratch.approved(&real).is_some());
    let approvals = Approvals::new(scratch.store());
    assert_eq!(approvals.get(&dir.join("Agentfile")).unwrap(), None);
}

// spec(Paths): If the Agentfile is a symlink, the build context is the directory of the file it links to, and the agent is named after that directory.
#[test]
fn a_linked_agentfile_builds_from_where_it_really_is() {
    let scratch = Scratch::new("linked-context");
    let agentfile = format!("{NOTES}SYSTEM ./system.md\n");
    let real = scratch.project("real", &agentfile);
    fs::write(real.join("system.md"), "Real.").unwrap();
    assert_eq!(scratch.on_terminal(&real, &["build"], "y\n").code, Some(0));
    let agents = Agents::new(scratch.store());
    let built = agents.get("real").unwrap();
    // Another project links to that Agentfile, and holds its own files.
    let dir = scratch.project("notes", &agentfile);
    fs::remove_file(dir.join("Agentfile")).unwrap();
    std::os::unix::fs::symlink(real.join("Agentfile"), dir.join("Agentfile")).unwrap();
    fs::write(dir.join("data"), "two").unwrap();
    fs::write(dir.join("system.md"), "Notes.").unwrap();

    let run = scratch.on_terminal(&dir, &["build"], "n\n");

    assert_eq!(run.code, Some(0), "{}", run.screen);
    assert!(run.screen.ends_with("agent real\n"), "{}", run.screen);
    assert!(!scratch.built("notes"));
    assert_eq!(agents.get("real").unwrap(), built);
}

// spec(Paths): The build reads and writes the lockfile there, and where its errors and approval prompt name the Agentfile, they show the path of the file it links to.
#[test]
fn a_linked_agentfile_is_named_where_it_really_is() {
    let scratch = Scratch::new("linked-named");
    let real = scratch.project("real", NOTES);
    let dir = scratch.root.join("notes");
    fs::create_dir_all(&dir).unwrap();
    std::os::unix::fs::symlink(real.join("Agentfile"), dir.join("Agentfile")).unwrap();
    // A lockfile without the OS image gets the one `ap` pins, so the build
    // writes it.
    let lockfile = real.join("Agentfile.lock");
    let pinned = fs::read_to_string(&lockfile).unwrap();
    let harness = common::locked_harness(&pinned);
    fs::write(&lockfile, format!("{harness}\n")).unwrap();

    let run = scratch.on_terminal(&dir, &["build"], "y\n");

    assert_eq!(run.code, Some(0), "{}", run.screen);
    let asks = format!("{}/Agentfile asks for these grants:", real.display());
    assert!(run.screen.contains(&asks), "{}", run.screen);
    assert_eq!(fs::read_to_string(&lockfile).unwrap(), pinned);
    assert!(!dir.join("Agentfile.lock").exists());

    // A link in the same directory shows where it leads too.
    let prod = real.join("prod.agentfile");
    fs::write(&prod, format!("{NOTES}BOGUS\n")).unwrap();
    fs::remove_file(real.join("Agentfile")).unwrap();
    std::os::unix::fs::symlink("prod.agentfile", real.join("Agentfile")).unwrap();
    for dir in [&dir, &real] {
        let output = scratch.ap(dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        let line = format!("{}:6: ", prod.display());
        assert!(stderr(&output).starts_with(&line), "{}", stderr(&output));
    }
}

// spec(Paths): A link is an error unless the `Agentfile` in that directory leads to the same file.
#[test]
fn a_link_to_a_file_its_directory_doesnt_build_is_an_error() {
    let scratch = Scratch::new("linked-other");
    let shared = scratch.project("shared", NOTES);
    let other = shared.join("other.agentfile");
    fs::write(&other, NOTES).unwrap();
    let dir = scratch.root.join("notes");
    fs::create_dir_all(&dir).unwrap();
    std::os::unix::fs::symlink(&other, dir.join("Agentfile")).unwrap();

    let run = scratch.on_terminal(&dir, &["build"], "y\n");

    assert_eq!(run.code, Some(1), "{}", run.screen);
    let refused = format!(
        "ap: Agentfile links to {}, but {} has no Agentfile that leads there, so copy it instead",
        other.display(),
        shared.display()
    );
    assert!(run.screen.contains(&refused), "{}", run.screen);
    assert!(!scratch.built("shared"));

    // Once the directory's own Agentfile leads there too, the link builds it.
    fs::remove_file(shared.join("Agentfile")).unwrap();
    std::os::unix::fs::symlink("other.agentfile", shared.join("Agentfile")).unwrap();
    let run = scratch.on_terminal(&dir, &["build"], "y\n");
    assert_eq!(run.code, Some(0), "{}", run.screen);
    assert!(run.screen.ends_with("agent shared\n"), "{}", run.screen);
}

/// An agent that `ap run` checks as far as its shares.
const SHARED: &str = "AGENT claude\nOS minimal\nNETWORK -\nSHARE ./data\n";

/// What a run says once its shares pass their checks, when it reads the
/// stand-in for the `OS minimal` layer.
const PAST_CHECKS: &str = "can't read the layer for OS minimal";

// spec(Grants): If a share now resolves somewhere you haven't approved, for example because `data` became a symlink to `~/.ssh`, the run asks again.
// spec(Grants): | Host paths outside the build context | Text paths, `ADD`, local sources, `SHARE` |
// spec(Grants): Without a terminal, a build or run that needs approval fails, unless the run is a session, which asks its client (see [Questions](#questions)).
// spec(Grants): What you approve then is added to the Agentfile's approval, so the next run doesn't ask.
#[cfg(target_os = "linux")]
#[test]
fn a_share_that_now_resolves_outside_asks_again_at_run() {
    let scratch = Scratch::new("share-moved");
    let dir = scratch.project("notes", SHARED);
    assert_eq!(scratch.on_terminal(&dir, &["build"], "y\n").code, Some(0));
    let run = ["run", "notes", "-p", "hi"];
    let checked = scratch.on_terminal(&dir, &run, "n\n");
    assert_eq!(checked.code, Some(125), "{}", checked.screen);
    assert!(checked.screen.contains(PAST_CHECKS), "{}", checked.screen);
    assert!(!checked.screen.contains("Approve"), "{}", checked.screen);

    // `data` becomes a link to a file outside the build context.
    let secret = scratch.home.join(".ssh/id");
    fs::create_dir_all(secret.parent().unwrap()).unwrap();
    fs::write(&secret, "key").unwrap();
    fs::remove_file(dir.join("data")).unwrap();
    std::os::unix::fs::symlink(&secret, dir.join("data")).unwrap();
    let asked = format!(
        "asks for more than you approved:\n  PATH {}\n",
        secret.display()
    );
    let output = scratch.ap(&dir, &run);
    assert_eq!(output.status.code(), Some(125), "{}", stderr(&output));
    assert!(stderr(&output).contains(&asked), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("ap: approve them on a terminal, or with `--approve=<file>`\n"),
        "{}",
        stderr(&output)
    );
    let refused = scratch.on_terminal(&dir, &run, "n\n");
    assert_eq!(refused.code, Some(125), "{}", refused.screen);
    assert!(refused.screen.contains(&asked), "{}", refused.screen);
    assert!(
        refused.screen.contains("so the run didn't start"),
        "{}",
        refused.screen
    );
    assert!(!refused.screen.contains(PAST_CHECKS), "{}", refused.screen);

    let approved = scratch.on_terminal(&dir, &run, "y\n");
    assert_eq!(approved.code, Some(125), "{}", approved.screen);
    assert!(approved.screen.contains(PAST_CHECKS), "{}", approved.screen);
    let path = format!("PATH {}\n", secret.display());
    assert!(scratch.approved(&dir).unwrap().contains(&path));
    // The approval is kept, so the next run doesn't ask.
    let again = scratch.on_terminal(&dir, &run, "n\n");
    assert!(again.screen.contains(PAST_CHECKS), "{}", again.screen);
    assert!(!again.screen.contains("Approve"), "{}", again.screen);
}

// spec(Grants): | Write access to host files | `SHARE` with `rw` |
#[cfg(target_os = "linux")]
#[test]
fn an_rw_share_that_now_resolves_elsewhere_asks_again_at_run() {
    let scratch = Scratch::new("share-rw");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nNETWORK -\nSHARE ./out rw\n",
    );
    fs::create_dir_all(dir.join("out")).unwrap();
    fs::create_dir_all(dir.join("elsewhere")).unwrap();
    assert_eq!(scratch.on_terminal(&dir, &["build"], "y\n").code, Some(0));
    let run = ["run", "notes", "-p", "hi"];
    let output = scratch.ap(&dir, &run);
    assert!(stderr(&output).contains(PAST_CHECKS), "{}", stderr(&output));

    // Inside the build context, an `rw` share is a grant all the same.
    fs::remove_dir(dir.join("out")).unwrap();
    std::os::unix::fs::symlink(dir.join("elsewhere"), dir.join("out")).unwrap();
    let output = scratch.ap(&dir, &run);
    assert_eq!(output.status.code(), Some(125), "{}", stderr(&output));
    let asked = format!(
        "asks for more than you approved:\n  PATH {} rw\n",
        dir.join("elsewhere").display()
    );
    assert!(stderr(&output).contains(&asked), "{}", stderr(&output));
}

/// An agent whose grants reach past its build context: a file it adds and a
/// directory it shares, both in your home, and a variable it reads from your
/// environment.
const REACHING: &str = "AGENT claude\nOS minimal\nADD ~/notes.txt /srv/notes.txt\n\
                        ENV NOTES ${NOTES:-none}\nSHARE ~/project\nNETWORK -\n";

// spec(Grants): `ap` asks you to approve them before it uses them.
#[cfg(target_os = "linux")]
#[test]
fn a_build_or_run_that_isnt_approved_uses_no_grant() {
    let scratch = Scratch::new("unused");
    fs::write(scratch.home.join("notes.txt"), "notes").unwrap();
    fs::create_dir_all(scratch.home.join("project")).unwrap();
    let dir = scratch.project("notes", REACHING);
    // Each is refused on a terminal, and fails with no terminal to ask on.
    let refuse = |args: &[&str]| {
        let refused = scratch.on_terminal(&dir, args, "n\n");
        assert_ne!(refused.code, Some(0), "{}", refused.screen);
        let asked = "Approve them? [y/N] ";
        assert!(refused.screen.contains(asked), "{}", refused.screen);
        let unasked = scratch.ap(&dir, args);
        assert_ne!(unasked.status.code(), Some(0), "{}", stderr(&unasked));
        let unasked = stderr(&unasked);
        assert!(unasked.contains("approve them on a terminal"), "{unasked}");
    };
    // A build, and a run that builds, add nothing to an image, approve
    // nothing, and record no run.
    for args in [&["build"][..], &["run", dir.to_str().unwrap(), "-p", "hi"]] {
        refuse(args);
        assert!(!scratch.built("notes"));
        assert_eq!(scratch.layers(), 1);
        assert_eq!(scratch.approved(&dir), None);
        assert_eq!(scratch.runs(), (0, 0));
    }

    // Once it is built, its share resolves somewhere you haven't approved,
    // so a run asks again. Refused, it shares nothing.
    assert_eq!(scratch.on_terminal(&dir, &["build"], "y\n").code, Some(0));
    let approved = scratch.approved(&dir);
    let project = scratch.home.join("project");
    fs::remove_dir(&project).unwrap();
    fs::create_dir_all(scratch.home.join(".ssh")).unwrap();
    std::os::unix::fs::symlink(scratch.home.join(".ssh"), &project).unwrap();
    let run = ["run", "notes", "-p", "hi"];
    refuse(&run);
    assert_eq!(scratch.approved(&dir), approved);
    assert_eq!(scratch.runs(), (0, 0));
    // Approved, the run is recorded with its share.
    let approved = scratch.on_terminal(&dir, &run, "y\n");
    assert!(approved.screen.contains(PAST_CHECKS), "{}", approved.screen);
    assert_eq!(scratch.runs(), (1, 1));
}
