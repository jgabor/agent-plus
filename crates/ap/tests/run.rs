//! What `ap run` refuses before its VM starts. Nothing here boots, because
//! the store holds only a stand-in for the `OS minimal` layer, so a run that
//! got past its checks fails when it reads that layer. The boots themselves
//! are in the package `t1`.

#![cfg_attr(
    not(target_os = "linux"),
    expect(
        dead_code,
        unused_imports,
        reason = "the tests that use them need Linux"
    )
)]

mod common;

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;

#[cfg(target_os = "linux")]
use common::linted::HIDDEN;
#[cfg(target_os = "linux")]
use common::starts::stopped;
#[cfg(target_os = "linux")]
use common::{Started, open_once_read, wait_until};
use guest::linux::{open_terminal, take_terminal};
use guest::protocol::Size;

/// The status `ap run` exits with when it fails before the harness starts.
const FAILED: i32 = 125;

/// What a run that got past its checks says, when it reads the stand-in layer.
const PAST_CHECKS: &str = "can't read the layer for OS minimal";

/// An agent that `ap run` can start, apart from the boot.
const RUNNABLE: &str = "AGENT claude:0.0.0\nOS minimal\nNETWORK -\n";

/// A test's own home, with a store that agents get built into.
struct Scratch {
    root: PathBuf,
    home: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("run")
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

    /// Builds the agent `name` from this Agentfile, approving what it asks.
    fn build(&self, name: &str, agentfile: &str) {
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Agentfile"), agentfile).unwrap();
        common::pin_harness(&self.home, &dir);
        self.build_locked(&dir, agentfile);
    }

    /// Builds the agent from this Agentfile in `dir`, with the lockfile
    /// there, approving what it asks.
    fn build_locked(&self, dir: &Path, agentfile: &str) {
        let approved = self.grants(dir, agentfile, "approved-grants");
        let output = self.ap(
            &[
                "build",
                &format!("--approve={}", approved.display()),
                dir.to_str().unwrap(),
            ],
            &[],
        );
        assert_eq!(output.status.code(), Some(0), "{output:?}");
    }

    /// Writes the grants that this Agentfile in `dir` asks for, as its
    /// paths resolve now, to the file `name`, and returns its path.
    fn grants(&self, dir: &Path, agentfile: &str, name: &str) -> PathBuf {
        let instructions = agentfile::parse(agentfile).unwrap();
        let grants = ap::approval::grants(&instructions, |text| {
            ap::paths::HostPath::resolve(text, dir, &self.home)
        })
        .unwrap();
        let file = self.root.join(name);
        fs::write(&file, grants.to_string()).unwrap();
        file
    }

    /// Runs `ap` with only `HOME`, and these variables, in its environment.
    fn ap(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.command(args, env).output().unwrap()
    }

    fn command(&self, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ap"));
        command
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .env("HOME", &self.home)
            .envs(env.iter().copied());
        command
    }

    /// Runs `ap` as [`Scratch::ap`] does, in a new terminal that is its
    /// controlling one. Returns its status, what the terminal showed, and
    /// whether the terminal's modes were the same afterwards.
    fn ap_in_terminal(&self, args: &[&str]) -> (Option<i32>, String, bool) {
        let size = Size {
            rows: 24,
            columns: 80,
        };
        let (controller, terminal) = open_terminal(size).unwrap();
        let before = modes(controller.as_fd());
        let mut command = self.command(args, &[]);
        command
            .stdin(terminal.try_clone().unwrap())
            .stdout(terminal.try_clone().unwrap())
            .stderr(terminal);
        // SAFETY: `take_terminal` only makes system calls.
        unsafe { command.pre_exec(take_terminal) };
        let mut child = command.spawn().unwrap();
        // The terminal ends when the last of `ap`'s processes lets go of it.
        drop(command);
        let shown = thread::spawn(move || read_until_closed(controller));
        let status = child.wait().unwrap().code();
        let (shown, after) = shown.join().unwrap();
        (status, shown, after == before)
    }
}

/// The local modes of the terminal that `side` is either side of.
fn modes(side: BorrowedFd) -> libc::tcflag_t {
    let mut modes = MaybeUninit::uninit();
    // SAFETY: `tcgetattr` fills the whole struct when it returns 0.
    unsafe {
        assert_eq!(libc::tcgetattr(side.as_raw_fd(), modes.as_mut_ptr()), 0);
        modes.assume_init().c_lflag
    }
}

/// Everything shown on the terminal that `controller` controls, until the
/// last program in it lets go, and its local modes just before that.
fn read_until_closed(mut controller: File) -> (String, libc::tcflag_t) {
    let mut shown = Vec::new();
    let mut buffer = [0; 4096];
    let mut last = modes(controller.as_fd());
    while let Ok(count @ 1..) = controller.read(&mut buffer) {
        shown.extend_from_slice(&buffer[..count]);
        last = modes(controller.as_fd());
    }
    (String::from_utf8_lossy(&shown).into_owned(), last)
}

/// Fails unless `output` is a failure before the harness started, whose error
/// has `says`, and which got nowhere near a VM.
fn refused(output: &Output, says: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(FAILED), "{stderr}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(stderr.contains(says), "{stderr}");
    assert!(!stderr.contains(PAST_CHECKS), "{stderr}");
}

/// Fails unless `output` is a failure as [`refused`] takes it, which shows the
/// name [`HIDDEN`] escaped.
#[cfg(target_os = "linux")]
fn refused_escaped(output: &Output, says: &str) {
    refused(output, says);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains(['\x1b', '\u{202e}']), "{stderr:?}");
}

#[test]
fn bad_arguments_print_usage_and_exit_2() {
    let scratch = Scratch::new("usage");
    for args in [
        &["run"][..],
        &["run", "a", "b"],
        &["run", "-p"],
        &["run", "a", "-p", "x", "-p", "y"],
        &["run", "a", "-i", "-i"],
        &["run", "--nope", "a"],
        &["run", "a", "--network", "+"],
        // `-t` names the agent built from a path, and only once.
        &["run", "a", "-t", "b"],
        &["run", "./a", "-t"],
        &["run", "./a", "-t", "b", "-t", "c"],
        // `--approve` names a file, and only once.
        &["run", "a", "--approve="],
        &["run", "a", "--approve"],
        &["run", "a", "--approve=x", "--approve=y"],
    ] {
        let output = scratch.ap(args, &[]);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("usage"),
            "{args:?}"
        );
    }
}

// spec(Run): **Flags.** `ap run` takes `-p`/`--prompt`, `-i`, `-t`, `--share`, `--network`, `--resume`, `--gui`, `--record=<path>`, and `--approve=<file>`.
#[test]
fn run_takes_no_flag_beyond_the_ones_it_lists() {
    let scratch = Scratch::new("listed-flags");
    let usage = |args: &[&str]| scratch.ap(args, &[]).status.code() == Some(2);
    // Each option that the usage shows is taken, spelled as it shows it, and
    // the run fails later, because no agent is there.
    let shown = String::from_utf8(scratch.ap(&[], &[]).stderr).unwrap();
    for option in usage_options(&shown) {
        let taken = [&["run"][..], &option, &["./missing"]].concat();
        assert!(!usage(&taken), "{taken:?}");
    }
    // A flag named for any other instruction is bad usage, in each form
    // that a flag could take a value in.
    for instruction in agentfile::INSTRUCTIONS {
        if matches!(instruction.name, "PROMPT" | "SHARE" | "NETWORK") {
            continue;
        }
        let flag = format!("--{}", instruction.name.to_lowercase());
        let joined = format!("{flag}=x");
        for args in [
            &["run", "a", &flag][..],
            &["run", "a", &flag, "x"],
            &["run", "a", &joined],
        ] {
            assert!(usage(args), "{args:?}");
        }
    }
    // So is every flag of one letter but the three that the Run section
    // lists, with a value or without one.
    for letter in ('a'..='z').chain('A'..='Z') {
        let flag = format!("-{letter}");
        if !["-p", "-i", "-t"].contains(&flag.as_str()) {
            for args in [&["run", "a", &flag][..], &["run", "a", &flag, "x"]] {
                assert!(usage(args), "{args:?}");
            }
        }
    }
}

// spec(Run): **Flags.** `ap run` takes `-p`/`--prompt`, `-i`, `-t`, `--share`, `--network`, `--resume`, `--gui`, `--record=<path>`, and `--approve=<file>`.
#[test]
fn usage_shows_each_flag_that_run_takes() {
    let scratch = Scratch::new("usage-flags");
    let usage = String::from_utf8(scratch.ap(&[], &[]).stderr).unwrap();
    let mut shown: Vec<&str> = (usage_options(&usage).into_iter())
        .map(|option| option[0].split('=').next().unwrap())
        .collect();
    shown.sort_unstable();
    let spec = include_str!("../../../SPEC.md");
    let sentence = spec.split("**Flags.** `ap run` takes ").nth(1).unwrap();
    // No flag has a period, so the first ends the sentence, at a line's end
    // or not.
    let sentence = sentence.split('.').next().unwrap();
    let mut taken: Vec<&str> = (sentence.split('`').skip(1).step_by(2))
        .map(|flag| flag.split('=').next().unwrap())
        .collect();
    taken.sort_unstable();
    assert_eq!(shown, taken, "{usage}");
}

/// Each option in the `ap run` entry of `usage`, once for each of its
/// spellings, with the words that follow the flag: `[-p|--prompt prompt]`
/// gives `-p prompt` and `--prompt prompt`.
fn usage_options(usage: &str) -> Vec<Vec<&str>> {
    let entry = usage.split("ap run ").nth(1).unwrap();
    let entry = entry.split("\n       ap ").next().unwrap();
    let mut options = Vec::new();
    for group in entry.split('[').skip(1) {
        let mut words = group.split(']').next().unwrap().split_whitespace();
        let spellings = words.next().unwrap().split('|');
        let value: Vec<&str> = words.collect();
        options.extend(spellings.map(|flag| [&[flag][..], &value].concat()));
    }
    options
}

// spec(Run): Anything else is an agent name.
// spec(Commands): When the agent or the run that a command acts on doesn't exist, the command says so on standard error.
// spec(Commands): It exits with status 125 if it is `ap run`, `ap attach`, `ap exec`, `ap acp`, `ap mcp`, or `ap inspect --network`, and with status 1 if it is any other.
#[cfg(target_os = "linux")]
#[test]
fn an_argument_that_isnt_a_path_names_a_built_agent() {
    let scratch = Scratch::new("name");
    scratch.build("runnable", RUNNABLE);
    let missing = scratch.ap(&["run", "unbuilt", "-p", "hi"], &[]);
    refused(&missing, "no agent is named unbuilt");
    // `runnable` is a directory here too, but a name never reads as one.
    let built = scratch.ap(&["run", "runnable", "-p", "hi"], &[]);
    assert_eq!(built.status.code(), Some(FAILED), "{built:?}");
    let stderr = String::from_utf8_lossy(&built.stderr);
    assert!(stderr.contains(PAST_CHECKS), "{stderr}");
}

/// The identity of the agent's record in the store, which a build that
/// changes the agent replaces.
#[cfg(target_os = "linux")]
fn record(scratch: &Scratch, name: &str) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let path = scratch.home.join(".local/share/ap/agents").join(name);
    fs::metadata(path).unwrap().ino()
}

// spec(Run): **Name or path.** An argument that starts with `./`, `../`, `/`, or `~/` is a path to a directory with an Agentfile; `ap` rebuilds it if anything changed, then runs it.
// spec(Run): The rebuild prints nothing on standard output.
#[cfg(target_os = "linux")]
#[test]
fn a_path_rebuilds_the_agent_if_anything_changed_then_runs_it() {
    let scratch = Scratch::new("path");
    scratch.build("runnable", RUNNABLE);
    let built = record(&scratch, "runnable");
    // Each names the directory the agent was built from, which is unchanged.
    let absolute = scratch.root.join("runnable");
    for path in [
        "./runnable",
        "../path/runnable",
        absolute.to_str().unwrap(),
        "~/../runnable",
        "~//../runnable",
    ] {
        let output = scratch.ap(&["run", path, "-p", "hi"], &[]);
        past_checks(&output);
        assert!(output.stdout.is_empty(), "{path}: {output:?}");
        assert_eq!(record(&scratch, "runnable"), built, "{path} rebuilt it");
    }

    // A change is built before the run, which then has it: with a
    // `PROMPT`, the run is headless, and needs no terminal.
    refused(
        &scratch.ap(&["run", "./runnable"], &[]),
        "an interactive run needs a terminal on standard input",
    );
    let changed = format!("{RUNNABLE}PROMPT Look around.\n");
    fs::write(absolute.join("Agentfile"), &changed).unwrap();
    let output = scratch.ap(&["run", "./runnable"], &[]);
    past_checks(&output);
    assert!(output.stdout.is_empty(), "{output:?}");
    let rebuilt = record(&scratch, "runnable");
    assert_ne!(rebuilt, built);

    // A rebuild that widens a grant asks, as `ap build` does, and with no
    // terminal to ask on, neither builds nor runs.
    fs::write(
        absolute.join("Agentfile"),
        format!("{changed}ENV GREETING \"hi $WHO\"\n"),
    )
    .unwrap();
    refused(
        &scratch.ap(&["run", "./runnable"], &[("WHO", "you")]),
        "asks for more than you approved:\n  VARIABLE WHO",
    );
    assert_eq!(record(&scratch, "runnable"), rebuilt);

    refused(
        &scratch.ap(&["run", "./missing", "-p", "hi"], &[]),
        "missing isn't a directory",
    );
}

// spec(Run): With a path, `ap run` takes `-t <name>`, like `ap build`.
#[cfg(target_os = "linux")]
#[test]
fn with_a_path_t_names_the_agent() {
    let scratch = Scratch::new("named");
    scratch.build("runnable", RUNNABLE);
    let output = scratch.ap(&["run", "-t", "other", "./runnable", "-p", "hi"], &[]);
    past_checks(&output);
    assert!(output.stdout.is_empty(), "{output:?}");
    // The run is of `other`: its prompt makes it headless, and `runnable`
    // has none, so it needs a terminal.
    let other = record(&scratch, "other");
    let dir = scratch.root.join("runnable");
    fs::write(
        dir.join("Agentfile"),
        format!("{RUNNABLE}PROMPT Look around.\n"),
    )
    .unwrap();
    past_checks(&scratch.ap(&["run", "-t", "other", "./runnable"], &[]));
    assert_ne!(record(&scratch, "other"), other);
    refused(
        &scratch.ap(&["run", "runnable"], &[]),
        "an interactive run needs a terminal on standard input",
    );
    refused(
        &scratch.ap(&["run", "./runnable", "-t", "No", "-p", "hi"], &[]),
        "`No` isn't a name",
    );
}

// spec(Run): **Exit status.** If `ap` fails before the harness starts, for example on a missing secret or a refused approval, it exits with status 125.
// spec(Variables): An unset variable without a default makes the run fail, and the error names the variable.
#[cfg(target_os = "linux")]
#[test]
fn a_run_that_fails_before_the_harness_starts_exits_125() {
    let scratch = Scratch::new("before");
    scratch.build("needs", &format!("{RUNNABLE}ENV GREETING \"hi $WHO\"\n"));
    refused(
        &scratch.ap(&["run", "needs", "-p", "hi"], &[]),
        "`ENV GREETING` reads $WHO, which isn't set",
    );
    // With the variable set, the run gets as far as the boot.
    let set = scratch.ap(&["run", "needs", "-p", "hi"], &[("WHO", "you")]);
    assert!(
        String::from_utf8_lossy(&set.stderr).contains(PAST_CHECKS),
        "{set:?}"
    );
}

// spec(Run): **Size.** The prompt from `-p`, the harness's arguments and environment, and the files that `ap` writes as a run starts take at most 60 KiB together.
// spec(Run): A run that needs more fails with status 125 before it starts, and the error gives the limit, and the size of a prompt from `-p`.
#[cfg(target_os = "linux")]
#[test]
fn a_prompt_too_large_to_send_fails_before_the_run_is_recorded() {
    const LIMIT: usize = 60 * 1024;
    let scratch = Scratch::new("too-large");
    scratch.build("runnable", RUNNABLE);
    scratch.build(
        "greets",
        &format!("{RUNNABLE}PROMPT Look around.\nENV GREETING $GREETING\n"),
    );
    let long = |length: usize| "x".repeat(length);
    let run = |length: usize| scratch.ap(&["run", "runnable", "-p", &long(length)], &[]);
    let limit = format!("at most {LIMIT} fit");

    let output = run(70_000);
    refused(&output, "a prompt of 70000 bytes");
    refused(&output, &limit);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("lost the run"), "{stderr}");
    // The environment can be too large too, with a prompt from `-p` or not.
    let greeting = [("GREETING", &*long(70_000))];
    let output = scratch.ap(&["run", "greets", "-p", "hi"], &greeting);
    refused(&output, "a prompt of 2 bytes");
    refused(&output, &limit);
    let output = scratch.ap(&["run", "greets"], &greeting);
    refused(&output, "ap: the arguments, environment, and files");
    refused(&output, &limit);
    // None of them left a run behind.
    let listed = scratch.ap(&["ps", "-a"], &[]);
    let listed = String::from_utf8(listed.stdout).unwrap();
    assert_eq!(listed.lines().count(), 1, "{listed}");

    // The longest prompt that fits is sent, and one more byte isn't.
    let (_, takes) = stderr.split_once(" take ").unwrap();
    let takes: usize = takes.split(' ').next().unwrap().parse().unwrap();
    let longest = 70_000 - (takes - LIMIT);
    past_checks(&run(longest));
    refused(&run(longest + 1), &limit);
}

// spec(Overview): **Run** instructions are stored in the image as declarations and bound each time the agent starts.
// spec(Overview): Errors that depend on your host at run time, such as a missing secret or an unset variable, fail the run.
#[cfg(target_os = "linux")]
#[test]
fn a_run_binds_its_declarations_again_each_time() {
    let scratch = Scratch::new("bound");
    let notes = scratch.root.join("bound/notes");
    fs::create_dir_all(&notes).unwrap();
    let lines = "NETWORK +api.example.com\nENV GREETING \"hi $WHO\"\n\
                 SECRET API_TOKEN @api.example.com\nSHARE ./notes\n";
    // The build needs no value, and so says nothing about one.
    scratch.build("bound", &format!("{RUNNABLE}{lines}"));
    let built = record(&scratch, "bound");
    let run = |env: &[(&str, &str)]| scratch.ap(&["run", "bound", "-p", "hi"], env);
    let (who, token) = (("WHO", "you"), ("API_TOKEN", "tok-1"));
    // A run that had everything leaves nothing for the next one.
    past_checks(&run(&[who, token]));
    refused(&run(&[token]), "$WHO, which isn't set");
    refused(&run(&[who]), "`SECRET API_TOKEN`");
    fs::remove_dir(&notes).unwrap();
    refused(&run(&[who, token]), "notes");
    fs::create_dir(&notes).unwrap();
    past_checks(&run(&[who, token]));
    assert_eq!(record(&scratch, "bound"), built, "a run built it again");
}

// spec(Run): A run without a prompt opens the harness's interactive interface in your terminal.
// spec(Run): `ap run -i` forces interactive and submits the prompt as the first message.
// spec(Run): **Headless or interactive.** A run is headless when it has a non-empty prompt, either `PROMPT` or `-p`/`--prompt` on the command line.
#[cfg(target_os = "linux")]
#[test]
fn a_run_without_a_prompt_or_with_i_is_interactive_and_needs_a_terminal() {
    let scratch = Scratch::new("interactive");
    scratch.build("open", RUNNABLE);
    scratch.build("prompted", &format!("{RUNNABLE}PROMPT Look around.\n"));
    let interactive: [&[&str]; 5] = [
        &["run", "open"],
        &["run", "open", "-p", ""],
        &["run", "prompted", "-p", ""],
        &["run", "prompted", "-i"],
        &["run", "-i", "open", "-p", "hi"],
    ];
    for args in interactive {
        refused(
            &scratch.ap(args, &[]),
            "an interactive run needs a terminal on standard input",
        );
        // In a terminal, the run gets as far as the boot, and leaves the
        // terminal as it found it.
        let (status, shown, restored) = scratch.ap_in_terminal(args);
        assert_eq!(status, Some(FAILED), "{args:?}: {shown}");
        assert!(shown.contains(PAST_CHECKS), "{args:?}: {shown}");
        assert!(restored, "{args:?} left the terminal changed");
    }
    // A prompt, given or built in, makes a run headless, which needs no
    // terminal.
    for args in [&["run", "open", "-p", "hi"][..], &["run", "prompted"]] {
        let output = scratch.ap(args, &[]);
        assert_eq!(output.status.code(), Some(FAILED), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(PAST_CHECKS), "{args:?}: {stderr}");
    }
}

/// No window opens on macOS yet, and no recording is made there.
#[cfg(not(target_os = "linux"))]
#[test]
fn a_flag_that_isnt_built_yet_is_named() {
    let scratch = Scratch::new("flags");
    scratch.build("runnable", RUNNABLE);
    let output = scratch.ap(&["run", "runnable", "--record=out.webm", "-p", "hi"], &[]);
    refused(&output, "`ap run --record` is not built yet");
    let output = scratch.ap(&["run", "runnable", "--gui", "-p", "hi"], &[]);
    refused(&output, "`ap run --gui` is not built yet");
}

// spec(Grants): `--approve=<file>`, on `ap build` and `ap run`, approves exactly the grants listed in `<file>`, in the format that `ap inspect --grants` prints, and fails if the Agentfile asks for more.
#[cfg(target_os = "linux")]
#[test]
fn approve_with_a_file_approves_a_rebuild_with_no_terminal() {
    let scratch = Scratch::new("approve-rebuild");
    scratch.build("runnable", RUNNABLE);
    let dir = scratch.root.join("runnable");
    let before = scratch.grants(&dir, RUNNABLE, "before");
    let built = record(&scratch, "runnable");
    let changed = format!("{RUNNABLE}ENV GREETING \"hi $WHO\"\n");
    fs::write(dir.join("Agentfile"), &changed).unwrap();
    let after = scratch.grants(&dir, &changed, "after");
    let run = |file: &Path| {
        let approve = format!("--approve={}", file.display());
        scratch.ap(
            &["run", "./runnable", &approve, "-p", "hi"],
            &[("WHO", "you")],
        )
    };

    // A file that lists less than the rebuild asks for builds and runs
    // nothing.
    refused(
        &run(&before),
        &format!(
            "Agentfile asks for more than {} approves:\n  VARIABLE WHO\n",
            before.display()
        ),
    );
    assert_eq!(record(&scratch, "runnable"), built);

    let output = run(&after);
    past_checks(&output);
    assert!(output.stdout.is_empty(), "{output:?}");
    assert_ne!(record(&scratch, "runnable"), built);

    // A run by name, which rebuilds nothing and has no shares, needs a file
    // that lists every grant all the same.
    let by_name = |file: &Path| {
        let approve = format!("--approve={}", file.display());
        scratch.ap(
            &["run", "runnable", &approve, "-p", "hi"],
            &[("WHO", "you")],
        )
    };
    refused(
        &by_name(&before),
        &format!(
            "asks for more than {} approves:\n  VARIABLE WHO\n",
            before.display()
        ),
    );
    past_checks(&by_name(&after));
}

// spec(Grants): `--approve=<file>`, on `ap build` and `ap run`, approves exactly the grants listed in `<file>`, in the format that `ap inspect --grants` prints, and fails if the Agentfile asks for more.
#[cfg(target_os = "linux")]
#[test]
fn approve_with_a_file_approves_a_share_that_resolves_somewhere_new() {
    let scratch = Scratch::new("approve-share");
    let agentfile = format!("{RUNNABLE}NETWORK +github.com\nSHARE ./data\n");
    let dir = scratch.root.join("shared");
    fs::create_dir_all(dir.join("data")).unwrap();
    scratch.build("shared", &agentfile);
    let before = scratch.grants(&dir, &agentfile, "before");
    let approve = |file: &Path| format!("--approve={}", file.display());
    let run = |file: &Path| scratch.ap(&["run", "shared", &approve(file), "-p", "hi"], &[]);
    past_checks(&run(&before));
    // A file approves exactly what it lists, so one that leaves out a grant
    // the agent was built with fails the run.
    let fewer = scratch.root.join("fewer");
    let listed = fs::read_to_string(&before).unwrap();
    fs::write(&fewer, listed.replace("NETWORK +github.com\n", "")).unwrap();
    refused(
        &run(&fewer),
        &format!(
            "asks for more than {} approves:\n  NETWORK +github.com\n",
            fewer.display()
        ),
    );

    // `data` becomes a link to a directory outside the build context.
    let secret = scratch.home.join(".ssh");
    fs::create_dir_all(&secret).unwrap();
    fs::remove_dir(dir.join("data")).unwrap();
    std::os::unix::fs::symlink(&secret, dir.join("data")).unwrap();
    let after = scratch.grants(&dir, &agentfile, "after");
    let asked = format!("PATH {}\n", secret.display());
    assert!(fs::read_to_string(&after).unwrap().contains(&asked));

    refused(
        &run(&before),
        &format!(
            "asks for more than {} approves:\n  {asked}",
            before.display()
        ),
    );
    past_checks(&run(&after));
    // What the file approved is added to the approval, so the next run
    // needs no file.
    past_checks(&scratch.ap(&["run", "shared", "-p", "hi"], &[]));
}

// spec(Run): On a session with no Wayland socket, `--gui` fails with status 125 before the run starts, and says that it needs one.
// spec(Run): With any tier but `desktop`, `--gui` and `--record=<path>` fail with status 125 before the run starts, and name the agent's tier.
#[cfg(target_os = "linux")]
#[test]
fn gui_needs_a_wayland_socket_and_the_desktop_tier() {
    let scratch = Scratch::new("gui");
    scratch.build("runnable", RUNNABLE);
    let args = ["run", "runnable", "--gui", "-p", "hi"];
    let needs = "`ap run --gui` needs a Wayland socket, and this session has none";
    // No variable names a socket.
    refused(&scratch.ap(&args, &[]), needs);
    // The variables name one that is missing.
    let runtime = scratch.root.join("runtime");
    fs::create_dir_all(&runtime).unwrap();
    let session = [
        ("XDG_RUNTIME_DIR", runtime.to_str().unwrap()),
        ("WAYLAND_DISPLAY", "wayland-0"),
    ];
    refused(&scratch.ap(&args, &session), needs);
    // With a socket that takes connections, the tier is what fails. It is
    // bound through a short link, because a socket's address holds about
    // 104 bytes, fewer than a deep checkout's target directory needs.
    let socket = runtime.join("wayland-0");
    let short = Path::new("/tmp").join(format!("ap-run-gui-{}", std::process::id()));
    let _ = fs::remove_file(&short);
    std::os::unix::fs::symlink(&runtime, &short).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(short.join("wayland-0")).unwrap();
    assert!(socket.exists());
    let session = [
        ("XDG_RUNTIME_DIR", short.to_str().unwrap()),
        ("WAYLAND_DISPLAY", "wayland-0"),
    ];
    refused(
        &scratch.ap(&args, &session),
        "`ap run --gui` needs `OS desktop`, and agent runnable has `OS minimal`",
    );
    common::seed_os_layers(&scratch.home.join(".local/share/ap"));
    scratch.build("standard", &RUNNABLE.replace("OS minimal", "OS standard"));
    refused(
        &scratch.ap(&["run", "standard", "--gui", "-p", "hi"], &session),
        "`ap run --gui` needs `OS desktop`, and agent standard has `OS standard`",
    );
    drop(listener);
    fs::remove_file(&short).unwrap();
}

// spec(Run): With any tier but `desktop`, `--gui` and `--record=<path>` fail with status 125 before the run starts, and name the agent's tier.
#[cfg(target_os = "linux")]
#[test]
fn record_needs_the_desktop_tier() {
    let scratch = Scratch::new("record-tier");
    scratch.build("runnable", RUNNABLE);
    refused(
        &scratch.ap(&["run", "runnable", "--record=out.webm", "-p", "hi"], &[]),
        "`ap run --record` needs `OS desktop`, and agent runnable has `OS minimal`",
    );
    common::seed_os_layers(&scratch.home.join(".local/share/ap"));
    scratch.build("standard", &RUNNABLE.replace("OS minimal", "OS standard"));
    refused(
        &scratch.ap(&["run", "standard", "--record=out.webm", "-p", "hi"], &[]),
        "`ap run --record` needs `OS desktop`, and agent standard has `OS standard`",
    );
    assert!(!scratch.root.join("out.webm").exists());
}

// spec(Run): `<path>` resolves against your current directory, with no `~` expansion.
// spec(Run): An empty `<path>`, or a second `--record=<path>`, is bad usage.
// spec(Run): If `<path>` already exists, including as a symlink, or can't be created, `--record=<path>` fails with status 125 before the run starts.
#[cfg(target_os = "linux")]
#[test]
fn record_takes_one_new_path_in_the_current_directory() {
    let scratch = Scratch::new("record-path");
    common::seed_os_layers(&scratch.home.join(".local/share/ap"));
    scratch.build("desktop", &RUNNABLE.replace("OS minimal", "OS desktop"));
    let record = |flags: &[&str]| {
        let args = [&["run", "desktop"][..], flags, &["-p", "hi"]].concat();
        scratch.ap(&args, &[])
    };
    for flags in [&["--record="][..], &["--record=a.webm", "--record=b.webm"]] {
        let output = record(flags);
        assert_eq!(output.status.code(), Some(2), "{flags:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("usage"), "{flags:?}: {stderr}");
    }
    // A new path passes the checks, and the run gets as far as the boot.
    // The desktop never started, so no file is left.
    past_checks(&record(&["--record=new.webm"]));
    assert!(!scratch.root.join("new.webm").exists());

    let exists = |typed: &str| format!("can't record to {typed}, which already exists");
    fs::write(scratch.root.join("taken.webm"), "kept").unwrap();
    refused(&record(&["--record=taken.webm"]), &exists("taken.webm"));
    let kept = fs::read_to_string(scratch.root.join("taken.webm")).unwrap();
    assert_eq!(kept, "kept");
    // A symlink exists, even one whose target doesn't.
    let target = scratch.root.join("nowhere.webm");
    std::os::unix::fs::symlink(&target, scratch.root.join("link.webm")).unwrap();
    refused(&record(&["--record=link.webm"]), &exists("link.webm"));
    assert!(!target.exists());
    // `~` is a directory in the current one, and not your home, where no
    // such file is.
    fs::create_dir(scratch.root.join("~")).unwrap();
    fs::write(scratch.root.join("~/home.webm"), "").unwrap();
    refused(&record(&["--record=~/home.webm"]), &exists("~/home.webm"));
    assert!(!scratch.home.join("home.webm").exists());
    // A file in a missing directory can't be created.
    refused(
        &record(&["--record=missing/out.webm"]),
        "can't record to missing/out.webm: No such file or directory",
    );
}

/// An agent of each tier passes the run's checks and gets as far as the boot,
/// which reads its bottom layer, the stand-in for `OS minimal`.
#[cfg(target_os = "linux")]
#[test]
fn an_agent_of_each_tier_starts_its_run() {
    let scratch = Scratch::new("tiers");
    common::seed_os_layers(&scratch.home.join(".local/share/ap"));
    for (name, os) in [
        ("standard", "OS standard\n"),
        ("desktop", "OS desktop\n"),
        ("default", ""),
    ] {
        scratch.build(name, &RUNNABLE.replace("OS minimal\n", os));
        let output = scratch.ap(&["run", name, "-p", "hi"], &[]);
        assert_eq!(output.status.code(), Some(FAILED), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(PAST_CHECKS), "{name}: {stderr}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn an_agent_with_host_ip_and_url_rules_runs() {
    let scratch = Scratch::new("network");
    for (name, network) in [
        ("open", "NETWORK +\n"),
        ("default", ""),
        (
            "rule",
            "NETWORK -\nNETWORK +example.com\nNETWORK +192.0.2.0/24\n",
        ),
        ("url", "NETWORK -\nNETWORK +https://codeberg.org/forgejo\n"),
    ] {
        scratch.build(name, &format!("AGENT claude:0.0.0\nOS minimal\n{network}"));
        past_checks(&scratch.ap(&["run", name, "-p", "hi"], &[]));
    }
}

// spec(Grants): Options you type on the command line (for example, `ap run --share .`) are already your decision and need no approval.
// spec(NETWORK): **Command line.** `ap run --network=<rule>` adds rules for a single run.
// spec(NETWORK): The checks that `ap build` runs on `NETWORK` and `SECRET` rules run again on the merged rules, and a failure fails the run.
#[cfg(target_os = "linux")]
#[test]
fn a_run_with_network_asks_nothing_and_checks_the_merged_rules() {
    let scratch = Scratch::new("run-network");
    scratch.build("closed", RUNNABLE);
    let before = approvals(&scratch.home);
    // Standard input is no terminal, so a question would fail the run.
    let typed = [
        "--network=+host.ap.internal",
        "--network=+",
        "--network=-example.com",
    ];
    for flag in typed {
        past_checks(&scratch.ap(&["run", "closed", flag, "-p", "hi"], &[]));
    }
    past_checks(&scratch.ap(&["run", "closed", typed[0], typed[2], "-p", "hi"], &[]));
    assert_eq!(approvals(&scratch.home), before);
    refused(
        &scratch.ap(
            &["run", "closed", "--network=+", "--network=-", "-p", "hi"],
            &[],
        ),
        "`--network=-` disagrees with `--network=+`",
    );
    refused(
        &scratch.ap(&["run", "closed", "--network=example.com", "-p", "hi"], &[]),
        "`--network=example.com`: a `NETWORK` rule starts with `+` or `-`",
    );
    past_checks(&scratch.ap(
        &[
            "run",
            "closed",
            "--network=+https://codeberg.org/forgejo",
            "-p",
            "hi",
        ],
        &[],
    ));
}

// spec(NETWORK): The checks that `ap build` runs on `NETWORK` and `SECRET` rules run again on the merged rules, and a failure fails the run.
// spec(NETWORK): **Harness hosts are never decrypted for a rule.** A rule set that would need it, such as a URL rule for a harness host or `-console.anthropic.com` under `+anthropic.com`, is a build error, because those connections can carry your subscription sign-in.
#[cfg(target_os = "linux")]
#[test]
fn a_run_refuses_typed_rules_that_would_decrypt_a_harness_host() {
    let scratch = Scratch::new("run-decrypt");
    scratch.build("closed", RUNNABLE);
    refused(
        &scratch.ap(
            &[
                "run",
                "closed",
                "--network=+https://api.anthropic.com/v1/messages",
                "-p",
                "hi",
            ],
            &[],
        ),
        "`+https://api.anthropic.com/v1/messages` is a URL rule for `api.anthropic.com`",
    );
    refused(
        &scratch.ap(
            &[
                "run",
                "closed",
                "--network=+anthropic.com",
                "--network=-console.anthropic.com",
                "-p",
                "hi",
            ],
            &[],
        ),
        "`-console.anthropic.com` under `+anthropic.com`",
    );
    past_checks(&scratch.ap(
        &[
            "run",
            "closed",
            "--network=+openai.com",
            "--network=-platform.openai.com",
            "-p",
            "hi",
        ],
        &[],
    ));
}

/// `--share` moves the working directory, and a relative rule holds in both
/// places, as T1's checks in `share` see, so such a run goes on.
#[cfg(target_os = "linux")]
#[test]
fn a_run_with_share_takes_a_relative_permissions_rule() {
    let scratch = Scratch::new("permissions-share");
    fs::create_dir_all(scratch.root.join("kept/notes")).unwrap();
    fs::create_dir_all(scratch.root.join("project")).unwrap();
    for rule in ["-read:.env", "-read:~/notes/.env"] {
        let lines = format!("SHARE ./notes ~/notes\nPERMISSIONS {rule}\n");
        scratch.build("kept", &format!("{RUNNABLE}{lines}"));
        past_checks(&scratch.ap(&["run", "kept", "-p", "hi"], &[]));
        past_checks(&scratch.ap(&["run", "kept", "--share", "project", "-p", "hi"], &[]));
    }
}

// spec(PERSIST): Persisted state lives in the store, under the agent's name, together with the sign-in from `AUTH login`.
#[cfg(target_os = "linux")]
#[test]
fn a_run_with_persist_sessions_keeps_them_in_the_store_under_the_agent_s_name() {
    let scratch = Scratch::new("sessions");
    scratch.build("kept", &format!("{RUNNABLE}PERSIST sessions\n"));
    past_checks(&scratch.ap(&["run", "kept", "-p", "hi"], &[]));
    scratch.build(
        "signed",
        &format!("{RUNNABLE}AUTH login\nPERSIST sessions\n"),
    );
    past_checks(&scratch.ap(&["run", "signed", "-p", "hi"], &[]));
    scratch.build("home", &format!("{RUNNABLE}PERSIST home\n"));
    past_checks(&scratch.ap(&["run", "home", "-p", "hi"], &[]));
    let state = scratch.home.join(".local/share/ap/state");
    // Each is yours alone, from the store's own directory for state down.
    let yours_alone = |kept: &Path| {
        assert!(kept.is_dir(), "{kept:?}");
        let mut dir = kept;
        while dir != state.parent().unwrap() {
            let mode = fs::metadata(dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{dir:?}");
            dir = dir.parent().unwrap();
        }
    };
    for kept in [
        "kept/sessions/claude/agent",
        "signed/sessions/claude/agent",
        "signed/login/claude",
        "home/home",
        "home/sessions/claude/agent",
    ] {
        yours_alone(&state.join(kept));
    }
    // The run's own directory beside the sign-in went with the run.
    let runs = fs::read_dir(state.join("signed/runs")).unwrap();
    assert_eq!(runs.count(), 0);

    // Antigravity keeps its sign-in across two directories under
    // `login/antigravity/`. OpenCode keeps its history with its sign-in.
    let opencode = "AGENT opencode:2.5.1\nOS minimal\nNETWORK -\n";
    let antigravity = "AGENT antigravity:1.5.30\nOS minimal\nNETWORK -\n";
    for (name, agent, all) in [
        (
            "agy-signed",
            antigravity,
            &[
                "login/antigravity/config-antigravity",
                "login/antigravity/gemini-antigravity-cli",
                "sessions/antigravity/agent",
            ][..],
        ),
        ("oc-signed", opencode, &["login/opencode"]),
    ] {
        scratch.build(name, &format!("{agent}AUTH login\nPERSIST sessions\n"));
        past_checks(&scratch.ap(&["run", name, "-p", "hi"], &[]));
        for kept in all {
            yours_alone(&state.join(name).join(kept));
        }
        let runs = fs::read_dir(state.join(name).join("runs")).unwrap();
        assert_eq!(runs.count(), 0);
    }
    assert!(!state.join("oc-signed/sessions").exists());
}

// spec(PERSIST): `ap run` removes the files that it doesn't keep when the run ends, and the next run of the agent removes what an ended run left, such as the login files when `ap run` was killed, or any of them when your host crashed.
#[cfg(target_os = "linux")]
#[test]
fn a_run_with_persist_home_removes_the_login_files_a_killed_run_left() {
    let scratch = Scratch::new("home-left");
    scratch.build("home", &format!("{RUNNABLE}PERSIST home\n"));
    past_checks(&scratch.ap(&["run", "home", "-p", "hi"], &[]));
    let home = scratch.home.join(".local/share/ap/state/home/home");
    // What a killed run's server left: the file, and the record of it.
    let left = home.join("tree/upper/.claude/.credentials.json");
    fs::create_dir_all(left.parent().unwrap()).unwrap();
    fs::write(&left, "token\n").unwrap();
    let record = "FILE \"upper/.claude/.credentials.json\" 600\n";
    fs::write(home.join("records"), record).unwrap();
    // `--resume` fails after the run holds the home, and before it starts,
    // so `ap run` has no run to clean up after.
    refused(
        &scratch.ap(&["run", "--resume", "home", "-p", "hi"], &[]),
        "agent home has no session in /home/agent to resume",
    );
    assert!(!left.exists(), "{left:?}");
    let records = fs::read_to_string(home.join("records")).unwrap();
    assert!(
        records.ends_with("DELETE \"upper/.claude/.credentials.json\"\n"),
        "{records}"
    );

    // Antigravity's three login files are removed from a persisted home too.
    scratch.build(
        "agy-home",
        "AGENT antigravity:1.5.30\nOS minimal\nNETWORK -\nPERSIST home\n",
    );
    past_checks(&scratch.ap(&["run", "agy-home", "-p", "hi"], &[]));
    let agy_home = scratch.home.join(".local/share/ap/state/agy-home/home");
    let agy_files = [
        ".gemini/antigravity-cli/antigravity-oauth-token-unified",
        ".gemini/antigravity-cli/antigravity-oauth-token-unified-session",
        ".config/antigravity/credential-user-scope",
    ];
    let mut agy_records = String::new();
    for rel in agy_files {
        let left = agy_home.join("tree/upper").join(rel);
        fs::create_dir_all(left.parent().unwrap()).unwrap();
        fs::write(&left, "token\n").unwrap();
        agy_records.push_str(&format!("FILE \"upper/{rel}\" 600\n"));
    }
    fs::write(agy_home.join("records"), &agy_records).unwrap();
    refused(
        &scratch.ap(&["run", "--resume", "agy-home", "-p", "hi"], &[]),
        "agent agy-home has no session in /home/agent to resume",
    );
    let records = fs::read_to_string(agy_home.join("records")).unwrap();
    for rel in agy_files {
        let left = agy_home.join("tree/upper").join(rel);
        assert!(!left.exists(), "{left:?}");
        assert!(
            records.contains(&format!("DELETE \"upper/{rel}\"\n")),
            "{rel}: {records}"
        );
    }
}

/// Whether each process that `ap` started has ended, apart from the one that
/// cleans up once `ap` has ended too.
#[cfg(target_os = "linux")]
fn only_cleanup_is_left(ap: u32) -> bool {
    let mut processes = fs::read_dir("/proc").unwrap();
    processes.all(|process| {
        let process = process.unwrap().path();
        // One that isn't a process, or has ended meanwhile, has none.
        let stat = fs::read_to_string(process.join("stat")).unwrap_or_default();
        let mut fields = (stat.rsplit_once(") ").unwrap_or_default().1).split(' ');
        let ended = matches!(fields.next(), Some("Z" | "X"));
        let ours = fields.next().is_some_and(|parent| parent == ap.to_string());
        let command = || fs::read(process.join("cmdline")).unwrap_or_default();
        !ours || ended || command().starts_with(ap::runs::CLEANUP.as_bytes())
    })
}

// spec(PERSIST): With `PERSIST home`, the home keeps the sign-in from `AUTH login`, so you sign in again after you add `PERSIST home`, and a run after you remove `PERSIST home` has the sign-in from before.
#[cfg(target_os = "linux")]
#[test]
fn a_run_that_ends_after_a_reset_leaves_the_new_home_s_sign_in() {
    let scratch = Scratch::new("ending");
    let store = scratch.home.join(".local/share/ap");
    let agents = store::Agents::new(&store);
    for (name, reset) in [("same", false), ("new", true)] {
        scratch.build(name, &format!("{RUNNABLE}PERSIST home\n"));
        // The run process opens its layers in order, and can't open either
        // of the first two, whose uncompressed copies are FIFOs, until the
        // test opens that one to write.
        let agent = agents.get(name).unwrap().unwrap();
        let plain = store.join("plain-layers");
        fs::create_dir_all(&plain).unwrap();
        let gates = [0, 1].map(|layer: usize| plain.join(&agent.layers[layer].digest));
        gates.iter().for_each(|gate| common::mkfifo(gate));
        let mut command = scratch.command(&["run", name, "-p", "hi"], &[]);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut ending = Started(Some(command.spawn().unwrap()));
        let id = ending.id();
        let signal = |signal| {
            // SAFETY: this call takes plain integers, and the process is the
            // `ap run` that this test started and hasn't reaped.
            assert_eq!(unsafe { libc::kill(id as i32, signal) }, 0);
        };
        // The run process opens its first layer only once it has the whole
        // request from `ap run`, so it needs nothing more from that to end.
        let first = open_once_read("the run's first layer", &gates[0], || ending.exited());
        drop(first.expect("the run ended before its first layer"));
        // `ap run` holds still while the run process and the share servers
        // end, so it still has all of its own work to do.
        signal(libc::SIGSTOP);
        wait_until("`ap run` to stop", || stopped(id));
        let second = open_once_read("the run's second layer", &gates[1], || {
            only_cleanup_is_left(id)
        });
        drop(second.expect("the run ended before its second layer"));
        wait_until("the run's processes to end", || only_cleanup_is_left(id));
        gates.iter().for_each(|gate| fs::remove_file(gate).unwrap());

        if reset {
            let output = scratch.ap(&["reset", name], &[]);
            assert_eq!(output.status.code(), Some(0), "{output:?}");
            scratch.build(name, &format!("{RUNNABLE}AUTH login\nPERSIST home\n"));
            past_checks(&scratch.ap(&["run", name, "-p", "hi"], &[]));
        }
        // The test stands in for the agent of the last run, which signed in.
        let home = store::state(&store, name).join("home");
        let sign_in = home.join("tree/upper/.claude/.credentials.json");
        fs::create_dir_all(sign_in.parent().unwrap()).unwrap();
        fs::write(&sign_in, "token\n").unwrap();
        let record = "FILE \"upper/.claude/.credentials.json\" 600\n";
        fs::write(home.join("records"), record).unwrap();

        // A run that starts in the new home can wait for you to approve it,
        // and the run that ends doesn't wait for that.
        let starting = reset.then(|| agents.hold_layers(name, &[]).unwrap().unwrap());
        signal(libc::SIGCONT);
        wait_until("`ap run` to end", || ending.exited());
        drop(starting);
        let ended = ending.output();
        assert_eq!(ended.status.code(), Some(FAILED), "{ended:?}");
        assert!(!common::stderr(&ended).contains("sign-in"), "{ended:?}");
        assert_eq!(sign_in.exists(), reset, "{name}");
        let records = fs::read_to_string(home.join("records")).unwrap();
        assert_eq!(records == record, reset, "{name}: {records}");
    }
}

/// A session's ID, as Claude Code names one.
const SESSION: &str = "0b5c3a52-8f4e-4c41-9d1e-6f0a2b7c9e13";

/// Keeps `held` in the file `path` of `history`, an agent's, as a share
/// server does: in its tree, with a record.
fn keep_session(history: &Path, path: &str, held: &[u8]) {
    let file = history.join("tree").join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, held).unwrap();
    let mut records = File::options()
        .create(true)
        .append(true)
        .open(history.join("records"))
        .unwrap();
    for (end, _) in path.match_indices('/') {
        writeln!(records, "DIR \"{}\" 755", &path[..end]).unwrap();
    }
    writeln!(records, "FILE \"{path}\" 644").unwrap();
}

/// Keeps a Claude Code session with the ID [`SESSION`] in `dir` of `history`,
/// where Claude Code has the sessions of one working directory, with a
/// message from you that names `cwd`.
fn claude_session(history: &Path, dir: &str, cwd: &str) {
    let line = format!(
        "{{\"type\":\"user\",\"sessionId\":\"{SESSION}\",\"cwd\":\"{cwd}\",\"message\":{{\"role\":\"user\",\"content\":\"hi\"}}}}\n"
    );
    keep_session(history, &format!("{dir}/{SESSION}.jsonl"), line.as_bytes());
}

// spec(PERSIST): `ap run --resume` needs `PERSIST sessions` or `PERSIST home`.
// spec(PERSIST): It fails if that directory has no session, or if another run of the agent is active in it.
#[cfg(target_os = "linux")]
#[test]
fn ap_run_resume_needs_persisted_sessions_and_a_session_in_the_directory() {
    let scratch = Scratch::new("resume");
    scratch.build("forgets", RUNNABLE);
    refused(
        &scratch.ap(&["run", "--resume", "forgets", "-p", "hi"], &[]),
        "`ap run --resume` needs `PERSIST sessions` or `PERSIST home`",
    );
    // A home keeps the history where `PERSIST sessions` does.
    scratch.build("home", &format!("{RUNNABLE}PERSIST home\n"));
    refused(
        &scratch.ap(&["run", "home", "--resume", "-p", "hi"], &[]),
        "agent home has no session in /home/agent to resume",
    );
    let history = scratch
        .home
        .join(".local/share/ap/state/home/sessions/claude/agent");
    claude_session(&history, "-home-agent", "/home/agent");
    past_checks(&scratch.ap(&["run", "--resume", "home", "-p", "hi"], &[]));

    // Antigravity `--resume` needs a `<uuid>.db` SQLite database in its history.
    scratch.build(
        "agy-kept",
        "AGENT antigravity:1.5.30\nOS minimal\nNETWORK -\nPERSIST sessions\n",
    );
    refused(
        &scratch.ap(&["run", "--resume", "agy-kept", "-p", "hi"], &[]),
        "agent agy-kept has no session in /home/agent to resume",
    );
    let agy_history = scratch
        .home
        .join(".local/share/ap/state/agy-kept/sessions/antigravity/agent");
    keep_session(&agy_history, &format!("{SESSION}.db"), b"SQLite format 3\0");
    past_checks(&scratch.ap(&["run", "--resume", "agy-kept", "-p", "hi"], &[]));

    // OpenCode finds its session in the guest, so `ap` asks for none here.
    let opencode = "AGENT opencode:2.5.1\nOS minimal\nNETWORK -\nAUTH login\n";
    scratch.build("oc", opencode);
    refused(
        &scratch.ap(&["run", "--resume", "oc", "-p", "hi"], &[]),
        "`ap run --resume` needs `PERSIST sessions` or `PERSIST home`",
    );
    for persist in ["sessions", "home"] {
        scratch.build("oc", &format!("{opencode}PERSIST {persist}\n"));
        past_checks(&scratch.ap(&["run", "--resume", "oc", "-p", "hi"], &[]));
    }

    scratch.build("kept", &format!("{RUNNABLE}PERSIST sessions\n"));
    let none = "agent kept has no session in /home/agent to resume";
    refused(
        &scratch.ap(&["run", "--resume", "kept", "-p", "hi"], &[]),
        none,
    );
    // A session in another directory isn't this directory's, even where
    // the harness would keep this one's.
    let history = scratch
        .home
        .join(".local/share/ap/state/kept/sessions/claude/agent");
    claude_session(&history, "-home-agent-project", "/home/agent/project");
    claude_session(&history, "-home-agent", "/home/agent/elsewhere");
    refused(
        &scratch.ap(&["run", "--resume", "kept", "-p", "hi"], &[]),
        none,
    );
    claude_session(&history, "-home-agent", "/home/agent");
    past_checks(&scratch.ap(&["run", "--resume", "kept", "-p", "hi"], &[]));
}

// spec(PERSIST): `ap run --resume <agent>` resumes the harness's latest session for that directory, by session ID, so a headless session counts too.
// spec(PERSIST across harnesses): Under Claude Code and Codex, `ap run --resume` also finds a session that ran in the same host directory when that had another path in the guest, such as before you renamed it and ran `ap build --replace`, and the session goes on at the new path.
#[cfg(target_os = "linux")]
#[test]
fn ap_run_resume_finds_a_session_from_before_its_directory_was_renamed() {
    let scratch = Scratch::new("resume-renamed");
    for (harness, version) in [
        ("claude", "0.0.0"),
        ("codex", "0.172.0"),
        ("antigravity", "1.5.30"),
    ] {
        let agentfile = format!(
            "AGENT {harness}:{version}\nOS minimal\nNETWORK -\nSHARE .\nPERSIST sessions\n"
        );
        let [first, second, third] =
            ["first", "second", "third"].map(|name| scratch.root.join(format!("{harness}-{name}")));
        let build = |dir: &Path| {
            let approved = scratch.grants(dir, &agentfile, "approved-grants");
            let approve = format!("--approve={}", approved.display());
            let dir = dir.to_str().unwrap();
            let built = scratch.ap(&["build", "--replace", "-t", harness, &approve, dir], &[]);
            assert_eq!(built.status.code(), Some(0), "{built:?}");
        };
        fs::create_dir(&first).unwrap();
        fs::write(first.join("Agentfile"), &agentfile).unwrap();
        common::pin_harness(&scratch.home, &first);
        build(&first);
        past_checks(&scratch.ap(&["run", harness, "-p", "hi"], &[]));

        // The directory is renamed twice, and no run starts in between.
        for (from, to) in [(&first, &second), (&second, &third)] {
            fs::rename(from, to).unwrap();
            build(to);
        }

        let store = scratch.home.join(".local/share/ap");
        let history = ap::store::sessions(&store, harness, harness, Some(&third)).unwrap();
        let keep = |cwd: &str| match harness {
            "claude" => claude_session(&history, &cwd.replace('/', "-"), cwd),
            "codex" => {
                let line = format!(
                    "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{SESSION}\",\"cwd\":\"{cwd}\",\"source\":\"exec\"}}}}\n"
                );
                let name = format!("2027/01/15/rollout-2027-01-15T08-00-00-{SESSION}.jsonl");
                keep_session(&history, &name, line.as_bytes());
            }
            _ => keep_session(&history, &format!("{SESSION}.db"), b"SQLite format 3\0"),
        };
        let resume = || scratch.ap(&["run", "--resume", harness, "-p", "hi"], &[]);
        let ran_in = format!("/home/agent/{harness}-first");
        // Antigravity's names no directory.
        if harness != "antigravity" {
            keep(&format!("{ran_in}/beneath"));
            refused(
                &resume(),
                &format!("agent {harness} has no session in /home/agent/{harness}-third to resume"),
            );
        }
        keep(&ran_in);
        past_checks(&resume());
    }
}

/// Puts in `dir` a skill, `review`, and a `.mcp.json` whose one server,
/// `notes`, is a shell script beside it.
fn extensions(dir: &Path) {
    let skill = dir.join("skills/review");
    fs::create_dir_all(&skill).unwrap();
    fs::write(
        skill.join("SKILL.md"),
        "---\nname: review\ndescription: Reviews a change.\n---\nReview it.\n",
    )
    .unwrap();
    let mcp = dir.join("mcp");
    fs::create_dir_all(&mcp).unwrap();
    fs::write(
        mcp.join(".mcp.json"),
        r#"{"mcpServers":{"notes":{"command":"./server.sh"}}}"#,
    )
    .unwrap();
    fs::write(mcp.join("server.sh"), "#!/bin/sh\necho notes\n").unwrap();
    fs::set_permissions(mcp.join("server.sh"), fs::Permissions::from_mode(0o755)).unwrap();
}

/// Puts a repository with one commit in the download cache under `home`, as
/// a build fetches it from `url`, and returns the lockfile line that pins
/// it, so a build fetches nothing.
fn cached_repo(root: &Path, home: &Path, url: &str) -> String {
    let work = root.join("repo-work");
    fs::create_dir_all(&work).unwrap();
    common::repo::run(&work, &["init", "-q"]);
    let commit = common::repo::commit(&work, "README.md", "one\n", "one");
    cached_commit(&work, home, url, &commit)
}

/// Puts `commit` of the repository `work` in the download cache under
/// `home`, as [`cached_repo`] does, and returns the lockfile line that pins
/// it.
fn cached_commit(work: &Path, home: &Path, url: &str, commit: &str) -> String {
    let cache = home.join(".cache/ap/git");
    fs::create_dir_all(&cache).unwrap();
    common::repo::run(
        &cache,
        &[
            "clone",
            "-q",
            "--bare",
            "--no-local",
            work.to_str().unwrap(),
            commit,
        ],
    );
    format!("SOURCE {url} HEAD refs/heads/main {commit}\n")
}

/// The agent `kept`, with `PERSIST home` and a `REPO` at `~/git/tools`, and
/// the repository that its `REPO` clones, at `origin`.
struct KeptRepo {
    scratch: Scratch,
    origin: PathBuf,
}

const TOOLS: &str = "https://localhost:1/tools.git";
/// The repository's path in a home's records and tree.
const UPPER: &str = "upper/git/tools";

impl KeptRepo {
    /// Builds the agent at the origin's first commit, which has a submodule
    /// at `sub`, and ignores each `*.log`. Then runs it, so that its home
    /// knows the commit.
    fn new(name: &str) -> KeptRepo {
        let scratch = Scratch::new(name);
        let origin = scratch.root.join("origin");
        fs::create_dir_all(origin.join("src")).unwrap();
        common::repo::run(&origin, &["init", "-q"]);
        fs::write(origin.join(".gitignore"), "*.log\n").unwrap();
        fs::write(origin.join("src/main.c"), "one\n").unwrap();
        std::os::unix::fs::symlink("src/main.c", origin.join("main")).unwrap();
        common::repo::run(&origin, &["add", "."]);
        let submodule = format!("160000,{},sub", "1".repeat(40));
        common::repo::run(
            &origin,
            &["update-index", "--add", "--cacheinfo", &submodule],
        );
        common::repo::commit(&origin, "README.md", "one\n", "one");
        let kept = KeptRepo { scratch, origin };
        kept.build(true);
        kept.run();
        kept
    }

    /// Builds the agent at the origin's `HEAD`, with its `REPO` or without.
    fn build(&self, repo: bool) {
        let dir = self.scratch.root.join("kept");
        fs::create_dir_all(&dir).unwrap();
        let line = if repo {
            format!("REPO {TOOLS}\n")
        } else {
            String::new()
        };
        let agentfile = format!("{RUNNABLE}{line}PERSIST home\n");
        fs::write(dir.join("Agentfile"), &agentfile).unwrap();
        common::pin_harness(&self.scratch.home, &dir);
        if repo {
            let commit = common::repo::run(&self.origin, &["rev-parse", "HEAD"]);
            let cached = self
                .scratch
                .home
                .join(".cache/ap/git")
                .join(format!("{commit}.git"));
            assert!(!cached.exists(), "each build is at a new commit");
            let source = cached_commit(&self.origin, &self.scratch.home, TOOLS, &commit);
            let mut lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
            lock.push_str(&source);
            fs::write(dir.join("Agentfile.lock"), lock).unwrap();
        }
        self.scratch.build_locked(&dir, &agentfile);
    }

    /// Commits to the origin, and builds the agent at that commit.
    fn rebuild(&self) -> String {
        let count = common::repo::run(&self.origin, &["rev-list", "--count", "HEAD"]);
        let commit = common::repo::commit(&self.origin, "README.md", &count, "next");
        self.build(true);
        commit
    }

    fn run(&self) {
        past_checks(&self.scratch.ap(&["run", "kept", "-p", "hi"], &[]));
    }

    fn reset(&self) {
        let output = self.scratch.ap(&["reset", "kept"], &[]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
    }

    fn store(&self) -> PathBuf {
        self.scratch.home.join(".local/share/ap")
    }

    fn home(&self) -> PathBuf {
        self.store().join("state/kept/home")
    }

    /// Where the store keeps the layer of the agent's `REPO`, if it has one.
    fn layer(&self) -> Option<PathBuf> {
        let agent = store::Agents::new(self.store())
            .get("kept")
            .unwrap()
            .unwrap();
        let mut layers = agent.layers.into_iter();
        let layer = layers.find(|layer| layer.instruction.starts_with("REPO "))?;
        Some(self.store().join("zstd-layers").join(&layer.digest))
    }

    /// Puts what the layer of the agent's `REPO` holds at `to`, which goes
    /// first.
    fn unpack(&self, to: &Path) {
        let _ = fs::remove_dir_all(to);
        let Some(layer) = self.layer() else {
            return;
        };
        let digest = layer.file_name().unwrap().to_str().unwrap();
        let image = store::Layers::new(self.store()).get(digest).unwrap();
        common::erofs::unpack(&image, "/home/agent/git/tools", to);
    }

    /// What the home's records say of each path of the repository: the
    /// record's word, and what follows the path. The path of an attribute
    /// ends in a `:`.
    fn records(&self) -> std::collections::BTreeMap<String, (String, String)> {
        let mut found = std::collections::BTreeMap::new();
        let text = share::records::read(&self.home()).unwrap();
        for line in String::from_utf8(text).unwrap().lines() {
            let (word, rest) = line.split_once(" \"").unwrap();
            let (path, rest) = rest.split_once('"').unwrap();
            let beneath = |other: &String| other.starts_with(&format!("{path}/"));
            match word {
                "MOVE" | "MOVED" => {}
                "DELETE" => {
                    found.retain(|other: &String, _| {
                        other != path && other.trim_end_matches(':') != path && !beneath(other)
                    });
                }
                "XATTR" => {
                    assert_eq!(rest, " \"trusted.overlay.opaque\" \"y\"");
                    found.insert(format!("{path}:"), (word.to_owned(), rest.to_owned()));
                }
                _ => {
                    found.insert(path.to_owned(), (word.to_owned(), rest.trim().to_owned()));
                }
            }
        }
        found.retain(|path, _| path.starts_with(UPPER));
        found
    }

    /// Whether the home's copy shows nothing of any layer.
    fn moved_in(&self) -> bool {
        self.records().contains_key(&format!("{UPPER}:"))
    }

    /// Puts the repository as the next run's agent sees it, the home over
    /// the layer, in a directory, and returns that.
    fn seen(&self) -> PathBuf {
        let to = self.scratch.root.join("seen");
        self.unpack(&to);
        let records = self.records();
        if self.moved_in() {
            let _ = fs::remove_dir_all(&to);
        }
        for (path, (word, rest)) in &records {
            if word == "XATTR" {
                continue;
            }
            let at = to.join(path[UPPER.len()..].trim_start_matches('/'));
            let was = fs::symlink_metadata(&at).ok();
            if was.is_some_and(|was| !(was.is_dir() && word == "DIR")) {
                fs::remove_dir_all(&at)
                    .or_else(|_| fs::remove_file(&at))
                    .unwrap();
            }
            let copy = self.home().join("tree").join(path);
            match word.as_str() {
                "DIR" => {
                    assert!(copy.is_dir(), "{path}");
                    fs::create_dir_all(&at).unwrap();
                }
                "FILE" => {
                    fs::copy(&copy, &at).unwrap();
                    let mode = u32::from_str_radix(rest, 8).unwrap();
                    fs::set_permissions(&at, fs::Permissions::from_mode(mode)).unwrap();
                }
                "SYMLINK" => {
                    assert_eq!(fs::read(&copy).unwrap(), b"");
                    std::os::unix::fs::symlink(rest.trim_matches('"'), &at).unwrap();
                }
                "CHAR" => assert_eq!(rest.split_once(' ').unwrap().1, "0 0"),
                _ => panic!("{word}"),
            }
        }
        to
    }

    /// Runs `change` on the repository as the agent sees it, and then puts
    /// in the home what an overlay's upper layer holds of it: each entry
    /// that differs from the layer, with the directories above it, and a
    /// whiteout for each that is gone.
    fn agent(&self, change: impl FnOnce(&Path)) {
        let moved_in = self.moved_in();
        let to = self.seen();
        change(&to);
        let layer = self.scratch.root.join("layer");
        self.unpack(&layer);
        if moved_in {
            fs::remove_dir_all(&layer).unwrap();
        }
        let tree = self.home().join("tree");
        let _ = fs::remove_dir_all(tree.join(UPPER));
        fs::create_dir_all(tree.join(UPPER)).unwrap();
        let mut lines = format!(
            "DIR \"upper\" 755\nDIR \"upper/git\" 755\nDELETE \"{UPPER}\"\nDIR \"{UPPER}\" 755\n"
        );
        if moved_in {
            lines += &format!("XATTR \"{UPPER}\" \"trusted.overlay.opaque\" \"y\"\n");
        }
        upper_of(&to, &layer, &tree, UPPER, &mut lines);
        self.record(&lines);
        assert_eq!(
            listing(&self.seen()),
            listing(&{
                let copy = self.scratch.root.join("changed");
                let _ = fs::remove_dir_all(&copy);
                fs::rename(&to, &copy).unwrap();
                copy
            })
        );
    }

    /// Writes the agent's file at `path` in the home's tree, with a record
    /// for it and for each directory above it. Unlike `agent`, this reads
    /// nothing back, so the file can be a large sparse one.
    fn write(&self, path: &str, data: &[u8]) -> File {
        let mut lines = String::new();
        for (end, _) in path.match_indices('/') {
            lines += &format!("DIR \"{}\" 755\n", &path[..end]);
        }
        self.record(&(lines + &format!("FILE \"{path}\" 644\n")));
        let to = self.home().join("tree").join(path);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::write(&to, data).unwrap();
        File::options().write(true).open(to).unwrap()
    }

    /// Checks whether the next rebuild `keeps` the agent's copy or moves it
    /// to the new commit.
    fn settles(&self, what: &str, keeps: bool) {
        println!("{what}");
        self.rebuild();
        self.run();
        assert_eq!(self.moved_in(), keeps, "{what}");
        assert_eq!(self.records().is_empty(), !keeps, "{what}");
    }

    /// Starts over with no state, at a new commit.
    fn start_over(&self) {
        self.reset();
        self.rebuild();
        self.run();
    }

    /// Adds `lines` to the home's records.
    fn record(&self, lines: &str) {
        let records = File::options()
            .append(true)
            .open(self.home().join("records"));
        records.unwrap().write_all(lines.as_bytes()).unwrap();
    }

    /// The commit that the agent's `HEAD` names, in a repository with no
    /// damage and nothing changed but what `status` says.
    fn head(&self, status: &str) -> String {
        let seen = self.seen();
        common::repo::run(&seen, &["fsck", "--full"]);
        let found = common::repo::run(&seen, &["status", "--porcelain"]);
        assert_eq!(found, status);
        common::repo::run(&seen, &["rev-parse", "HEAD"])
    }
}

/// Adds what an overlay's upper layer holds, once its merged directory is
/// `merged` over `lower`, to `tree` at `path`, and its records to `lines`.
/// Returns whether anything beneath differs.
fn upper_of(merged: &Path, lower: &Path, tree: &Path, path: &str, lines: &mut String) -> bool {
    let names = |dir: &Path| -> std::collections::BTreeSet<String> {
        let entries = fs::read_dir(dir).into_iter().flatten();
        entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    };
    let mut differs = false;
    for name in &names(merged) | &names(lower) {
        let (merged, lower) = (merged.join(&name), lower.join(&name));
        let path = format!("{path}/{name}");
        let copy = tree.join(&path);
        let was = fs::symlink_metadata(&lower).ok();
        let Ok(is) = fs::symlink_metadata(&merged) else {
            lines.push_str(&format!("CHAR \"{path}\" 0 0 0\n"));
            fs::write(copy, "").unwrap();
            differs = true;
            continue;
        };
        let mode = is.permissions().mode() & 0o777;
        if is.is_dir() {
            assert!(was.as_ref().is_none_or(|was| was.is_dir()), "{path}");
            fs::create_dir(&copy).unwrap();
            let mut inner = String::new();
            if upper_of(&merged, &lower, tree, &path, &mut inner) || was.is_none() {
                lines.push_str(&format!("DIR \"{path}\" {mode:o}\n{inner}"));
                differs = true;
            } else {
                fs::remove_dir(&copy).unwrap();
            }
        } else if is.is_symlink() {
            let target = fs::read_link(&merged).unwrap();
            if fs::read_link(&lower).ok().as_ref() != Some(&target) {
                lines.push_str(&format!("SYMLINK \"{path}\" \"{}\"\n", target.display()));
                fs::write(copy, "").unwrap();
                differs = true;
            }
        } else {
            let same = was.is_some_and(|was| {
                was.is_file()
                    && was.permissions().mode() & 0o777 == mode
                    && fs::read(&lower).unwrap() == fs::read(&merged).unwrap()
            });
            if !same {
                lines.push_str(&format!("FILE \"{path}\" {mode:o}\n"));
                fs::write(copy, fs::read(&merged).unwrap()).unwrap();
                differs = true;
            }
        }
    }
    differs
}

/// Each path beneath `dir`, with its mode, or 0 for a directory, and what it
/// holds.
fn listing(dir: &Path) -> Vec<(PathBuf, u32, Vec<u8>)> {
    let mut found = Vec::new();
    let mut dirs = vec![dir.to_owned()];
    while let Some(next) = dirs.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            let metadata = fs::symlink_metadata(&path).unwrap();
            let held = if metadata.is_dir() {
                dirs.push(path.clone());
                Vec::new()
            } else if metadata.is_symlink() {
                fs::read_link(&path)
                    .unwrap()
                    .as_os_str()
                    .as_bytes()
                    .to_vec()
            } else {
                fs::read(&path).unwrap()
            };
            let mode = match metadata.is_dir() {
                true => 0,
                false => metadata.permissions().mode(),
            };
            found.push((path.strip_prefix(dir).unwrap().to_owned(), mode, held));
        }
    }
    found.sort();
    found
}

// spec(REPO): When a rebuild moves a `REPO` to a new commit, the next run starts from the new commit, unless the agent left work in its copy.
// spec(SHARE): It never runs that repository's hooks or uses its config or attributes, because those can run commands.
// spec(REPO): What git ignores here is what the repository's `.gitignore` and `.git/info/exclude` files name, and a `~/.config/git/ignore` that the agent wrote, because `ap` reads no git config.
#[cfg(target_os = "linux")]
#[test]
fn a_repository_with_no_work_moves_to_the_rebuild_s_commit() {
    let kept = KeptRepo::new("repo-no-work");
    let ran = kept.scratch.root.join("ran");
    let old = kept.layer().unwrap();
    kept.agent(|repo| {
        // Git reads each file again, and writes the index.
        common::repo::run(repo, &["status"]);
        common::repo::run(repo, &["update-index", "--refresh"]);
        // It packs the same commit again, in a pack of its own.
        common::repo::run(repo, &["repack", "-adfq"]);
        common::repo::run(repo, &["pack-refs", "--all"]);
        // Git ignores these, and no commit holds them.
        fs::write(repo.join("build.log"), "log\n").unwrap();
        fs::write(repo.join("src/deep.log"), "log\n").unwrap();
        fs::write(repo.join(".git/info/exclude"), "/target/\n").unwrap();
        fs::create_dir(repo.join("target")).unwrap();
        fs::write(repo.join("target/tool"), "tool\n").unwrap();
        fs::write(repo.join("src/main.c~"), "one\n").unwrap();
        fs::create_dir(repo.join("empty")).unwrap();
        // A git that reads this repository would run these.
        let program = repo.join(".git/hooks/program");
        fs::create_dir_all(program.parent().unwrap()).unwrap();
        fs::write(&program, format!("#!/bin/sh\ntouch {}\n", ran.display())).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let config = format!(
            "[core]\n\tfsmonitor = {0}\n\thooksPath = {1}\n[filter \"run\"]\n\tclean = {0}\n",
            program.display(),
            program.parent().unwrap().display()
        );
        let mut file = File::options()
            .append(true)
            .open(repo.join(".git/config"))
            .unwrap();
        file.write_all(config.as_bytes()).unwrap();
        fs::write(repo.join(".git/info/attributes"), "* filter=run\n").unwrap();
    });
    // The agent's own git ignores this everywhere.
    kept.write("upper/.config/git/ignore", b"*~\n");
    assert!(!kept.records().is_empty());
    let commit = kept.rebuild();
    assert!(old.exists(), "the home still shows the old layer");
    kept.run();
    assert_eq!(kept.records(), Default::default());
    assert!(!kept.home().join("tree").join(UPPER).exists());
    assert_eq!(kept.head(""), commit);
    assert!(!old.exists(), "nothing needs the old layer");
    assert!(kept.layer().unwrap().exists());
    assert!(!ran.exists(), "`ap` ran a program of the agent's");

    // A check that was killed can leave this, which the next run removes.
    let left = kept.store().join("state/kept/quarantine");
    fs::create_dir(&left).unwrap();
    kept.run();
    assert!(!left.exists());

    // With no change of the agent's, the home has nothing to say.
    let commit = kept.rebuild();
    kept.run();
    assert_eq!(kept.head(""), commit);
}

/// One thing an agent did, and what `git status` says of it.
type Work = (&'static str, fn(&Path), &'static str);

/// Checks that each of `works` keeps the agent's copy whole, at the old
/// commit, with nothing of the old layer needed.
fn keeps_the_copy(name: &str, works: &[Work]) {
    let kept = KeptRepo::new(name);
    for (n, (what, work, status)) in works.iter().enumerate() {
        println!("{what}");
        if n > 0 {
            kept.start_over();
        }
        let old = kept.layer().unwrap();
        kept.agent(work);
        let before = listing(&kept.seen());
        assert!(!kept.moved_in());
        kept.rebuild();
        // The run before knew the old layer, so the rebuild frees nothing.
        assert!(old.exists(), "{what}");
        kept.run();
        assert!(kept.moved_in(), "{what}");
        assert!(listing(&kept.seen()) == before, "{what}");
        assert!(!old.exists(), "{what}");
        if *status != "unreadable" {
            kept.head(status);
        }
        // Nothing is left of the check, or of a whiteout.
        let state = kept.store().join("state/kept");
        assert!(!state.join("quarantine").exists(), "{what}");
        let whiteouts = kept.records();
        assert!(whiteouts.values().all(|(word, _)| word != "CHAR"), "{what}");
    }
}

fn in_repo(repo: &Path, args: &[&str]) {
    common::repo::run(repo, args);
}

// spec(REPO): With `PERSIST home`, a persisted repository is replaced or kept whole, never file by file.
// spec(REPO): Work means a moved `HEAD`, new commits, branches, tags, or stashes, or files that differ from `HEAD` and that git doesn't ignore.
// spec(REPO): With work, the agent keeps its copy at the old commit: `ap` moves the old repository into the persisted home, so it no longer depends on the old layer.
// spec(PERSIST): A repository from `REPO` counts as one file here (see [REPO](#repo)).
#[cfg(target_os = "linux")]
#[test]
fn each_kind_of_work_keeps_the_agent_s_repository() {
    keeps_the_copy(
        "repo-work-kinds",
        &[
            (
                "a moved HEAD",
                |repo| in_repo(repo, &["checkout", "-q", "--detach"]),
                "",
            ),
            (
                "a commit that no ref names",
                |repo| in_repo(repo, &["commit-tree", "HEAD^{tree}", "-m", "loose"]),
                "",
            ),
            (
                "a commit on the branch",
                |repo| {
                    common::repo::commit(repo, "new.c", "new\n", "new");
                },
                "",
            ),
            (
                "commits in a new pack",
                |repo| {
                    in_repo(repo, &["commit-tree", "HEAD^{tree}", "-m", "loose"]);
                    in_repo(repo, &["repack", "-aqdk"]);
                },
                "",
            ),
            ("a branch", |repo| in_repo(repo, &["branch", "wip"]), ""),
            ("a tag", |repo| in_repo(repo, &["tag", "v1"]), ""),
            (
                "a stash",
                |repo| {
                    fs::write(repo.join("README.md"), "stashed\n").unwrap();
                    in_repo(repo, &["stash", "-q"]);
                },
                "",
            ),
            (
                "a changed file",
                |repo| fs::write(repo.join("src/main.c"), "two\n").unwrap(),
                "M src/main.c",
            ),
            (
                "a file made executable",
                |repo| {
                    let mode = fs::Permissions::from_mode(0o755);
                    fs::set_permissions(repo.join("src/main.c"), mode).unwrap();
                },
                "M src/main.c",
            ),
            (
                "a deleted file",
                |repo| fs::remove_file(repo.join("src/main.c")).unwrap(),
                "D src/main.c",
            ),
            (
                "an untracked file",
                |repo| fs::write(repo.join("src/new.c"), "new\n").unwrap(),
                "?? src/new.c",
            ),
            (
                "a file that a deeper .gitignore takes back",
                |repo| {
                    fs::create_dir(repo.join("logs")).unwrap();
                    fs::write(repo.join("logs/.gitignore"), "!*.log\n.gitignore\n").unwrap();
                    fs::write(repo.join("logs/run.log"), "log\n").unwrap();
                },
                "?? logs/",
            ),
            (
                "an ignored file that git was told to add",
                |repo| {
                    fs::write(repo.join("kept.log"), "log\n").unwrap();
                    in_repo(repo, &["add", "-f", "kept.log"]);
                },
                "A  kept.log",
            ),
        ],
    );
}

// spec(REPO): Commits that the agent only fetched count as new commits.
// spec(REPO): A repository that `ap` can't read within its limits counts as one with work, and so does one with files in a submodule or with a linked worktree.
// spec(REPO): What git ignores here is what the repository's `.gitignore` and `.git/info/exclude` files name, and a `~/.config/git/ignore` that the agent wrote, because `ap` reads no git config.
#[cfg(target_os = "linux")]
#[test]
fn a_repository_that_may_hold_work_is_kept() {
    keeps_the_copy(
        "repo-work-maybe",
        &[
            (
                "commits it only fetched",
                |repo| {
                    let origin = repo.parent().unwrap().join("origin");
                    in_repo(&origin, &["commit", "-q", "--allow-empty", "-m", "fetched"]);
                    in_repo(repo, &["fetch", "-q", origin.to_str().unwrap(), "HEAD"]);
                },
                "",
            ),
            (
                "a file in a submodule",
                |repo| fs::write(repo.join("sub/file"), "file\n").unwrap(),
                "unreadable",
            ),
            (
                "a linked worktree that git ignores",
                |repo| in_repo(repo, &["worktree", "add", "-q", "--detach", "wt.log"]),
                "",
            ),
            (
                "a submodule in a directory that git ignores",
                |repo| {
                    in_repo(repo, &["init", "-q", "--bare", ".git/modules/sub"]);
                },
                "",
            ),
            (
                "a repository of its own that ignores all it holds",
                |repo| {
                    in_repo(repo, &["init", "-q", "inner"]);
                    fs::write(repo.join("inner/.gitignore"), "*\n").unwrap();
                    fs::write(repo.join("inner/new.c"), "new\n").unwrap();
                },
                "?? inner/",
            ),
            (
                "a file that only git's config says to ignore",
                |repo| {
                    let ignore = repo.join(".git/mine");
                    fs::write(&ignore, "*.o\n").unwrap();
                    let ignore = ignore.to_str().unwrap();
                    in_repo(repo, &["config", "core.excludesFile", ignore]);
                    fs::write(repo.join("new.o"), "new\n").unwrap();
                },
                "",
            ),
            (
                "a branch that names no commit",
                |repo| fs::write(repo.join(".git/refs/heads/wip"), "").unwrap(),
                "unreadable",
            ),
            (
                "a branch whose name isn't UTF-8, in packed-refs",
                |repo| {
                    let head = common::repo::run(repo, &["rev-parse", "HEAD"]);
                    let packed = [head.as_bytes(), b" refs/heads/w\xffp\n"].concat();
                    fs::write(repo.join(".git/packed-refs"), packed).unwrap();
                },
                "unreadable",
            ),
            (
                "a link that can take back what another file ignores",
                |repo| {
                    fs::create_dir_all(repo.join(".git/info")).unwrap();
                    let exclude = repo.join(".git/info/exclude");
                    std::os::unix::fs::symlink("../mine", exclude).unwrap();
                    fs::write(repo.join(".git/mine"), "!*.log\n").unwrap();
                    fs::write(repo.join("new.log"), "log\n").unwrap();
                },
                "",
            ),
            (
                "more patterns than `ap` reads",
                |repo| {
                    let long = "*.o\n".repeat((4 << 20) / 4 + 1);
                    fs::create_dir_all(repo.join(".git/info")).unwrap();
                    fs::write(repo.join(".git/info/exclude"), long).unwrap();
                    fs::write(repo.join("new.log"), "log\n").unwrap();
                },
                "unreadable",
            ),
            (
                "a pattern that never ends",
                |repo| {
                    let pattern = format!("/{}x\n", "**/d/".repeat(40));
                    fs::create_dir_all(repo.join(".git/info")).unwrap();
                    fs::write(repo.join(".git/info/exclude"), pattern).unwrap();
                    let deep = repo.join("d/".repeat(90));
                    fs::create_dir_all(&deep).unwrap();
                    fs::write(deep.join("new.log"), "log\n").unwrap();
                },
                "unreadable",
            ),
            (
                "an index that is no index",
                |repo| fs::write(repo.join(".git/index"), "DIRC").unwrap(),
                "unreadable",
            ),
            (
                "a link in place of HEAD",
                |repo| {
                    fs::remove_file(repo.join(".git/HEAD")).unwrap();
                    std::os::unix::fs::symlink("/etc/hostname", repo.join(".git/HEAD")).unwrap();
                },
                "unreadable",
            ),
            (
                "an object that is no object",
                |repo| {
                    let dir = repo.join(".git/objects/aa");
                    fs::create_dir(&dir).unwrap();
                    fs::write(dir.join("a".repeat(38)), "").unwrap();
                },
                "unreadable",
            ),
        ],
    );
}

/// The agent left no work, and its `HEAD`, index, and exclude file, which are
/// each far smaller than the limit or below it, reach it together.
// spec(REPO): | The agent's files that hold its refs, its index, and its files that say what git ignores, and then the paths in its index, with each path counted in full | 512 MiB for each of the two |
#[cfg(target_os = "linux")]
#[test]
fn an_agent_s_refs_index_and_ignore_files_share_one_limit() {
    const EXCLUDE: &[u8] = b"*.tmp\n";
    let kept = KeptRepo::new("repo-limit-files");
    for past in [0, 1] {
        if past > 0 {
            kept.start_over();
        }
        let layer = kept.scratch.root.join("layer");
        kept.unpack(&layer);
        let head = fs::read(layer.join(".git/HEAD")).unwrap();
        let mut index = fs::read(layer.join(".git/index")).unwrap();
        // The index says the same, with an extension that git skips.
        let len = (512 << 20) - head.len() - EXCLUDE.len() + past;
        index.truncate(index.len() - 20);
        let extension = len - index.len() - 8 - 20;
        index.extend_from_slice(b"ZERO");
        index.extend_from_slice(&u32::try_from(extension).unwrap().to_be_bytes());
        kept.write(&format!("{UPPER}/.git/HEAD"), &head);
        let index = kept.write(&format!("{UPPER}/.git/index"), &index);
        index.set_len(len as u64).unwrap();
        kept.write(&format!("{UPPER}/.git/info/exclude"), EXCLUDE);
        kept.write(&format!("{UPPER}/new.tmp"), b"new\n");
        kept.settles(&format!("{past} bytes past 512 MiB"), past > 0);
    }
}

// spec(REPO): | The files that say what git ignores, the agent's and the `REPO`'s own | 4 MiB in all, and 4,096 bytes for each line |
#[cfg(target_os = "linux")]
#[test]
fn what_git_ignores_is_read_within_its_limits() {
    let kept = KeptRepo::new("repo-limit-ignore");
    // The origin's `.gitignore`, which the agent didn't change, counts too.
    let theirs = fs::read(kept.origin.join(".gitignore")).unwrap();
    let own = b"*~\n";
    for past in [0, 1] {
        let left = (4 << 20) - theirs.len() - own.len() + past;
        let mut exclude = "#\n".repeat(left / 2);
        exclude += &"\n".repeat(left % 2);
        kept.write("upper/.config/git/ignore", own);
        kept.write(&format!("{UPPER}/.git/info/exclude"), exclude.as_bytes());
        kept.write(&format!("{UPPER}/new.log"), b"log\n");
        kept.settles(&format!("{past} bytes past 4 MiB"), past > 0);
        kept.start_over();
    }
    for past in [0, 1] {
        if past > 0 {
            kept.start_over();
        }
        let line = "a".repeat(4096 + past) + "\n";
        kept.write(&format!("{UPPER}/.git/info/exclude"), line.as_bytes());
        kept.write(&format!("{UPPER}/new.log"), b"log\n");
        kept.settles(&format!("a line {past} bytes past 4,096"), past > 0);
    }
}

/// Each path takes a step for each of a million patterns, and one more to
/// compare its one byte, so the limit is between 134 and 135 paths. The
/// repository's two directories are paths too.
// spec(REPO): | The paths that it matches with those lines | 268,435,455 steps in all, where each byte of a line that it compares takes at least one |
#[cfg(target_os = "linux")]
#[test]
fn matching_what_git_ignores_takes_limited_steps() {
    let kept = KeptRepo::new("repo-limit-steps");
    // The last pattern that matches decides, so the first is matched last.
    let exclude = "*.tmp\n".to_owned() + &"q\n".repeat(1_000_000);
    for (paths, keeps) in [(134, false), (135, true)] {
        if keeps {
            kept.start_over();
        }
        kept.write(&format!("{UPPER}/.git/info/exclude"), exclude.as_bytes());
        for n in 0..paths - 2 {
            kept.write(&format!("{UPPER}/{n}.tmp"), b"");
        }
        kept.settles(&format!("{paths} paths"), keeps);
    }
}

/// The agent's git holds an object that no ref names, a byte larger than
/// 512 MiB, and the tree of `HEAD` a path longer than 1,024 bytes, beside a
/// new file that git ignores.
// spec(REPO): An object larger than 512 MiB isn't past a limit here, because `ap` reads only the type of each object that the agent wrote, and neither is a tree of `HEAD` past SHARE's limits, because `ap` doesn't read that tree.
#[cfg(target_os = "linux")]
#[test]
fn a_large_object_or_a_long_path_in_head_is_no_work() {
    let kept = KeptRepo::new("repo-limit-unread");
    let dir = format!("{}/", "d".repeat(200)).repeat(5);
    let long = dir.clone() + &"f".repeat(100);
    assert!(long.len() > 1024);
    common::repo::commit(&kept.origin, &long, "long\n", "long");
    kept.rebuild();
    kept.run();
    kept.agent(|repo| {
        let zeros = repo.parent().unwrap().join("zeros");
        let size = (512 << 20) + 1;
        File::create(&zeros).unwrap().set_len(size).unwrap();
        // Git writes a larger one than this to a pack.
        let loose = format!("core.bigFileThreshold={size}");
        let zeros = zeros.to_str().unwrap();
        in_repo(repo, &["-c", &loose, "hash-object", "-w", zeros]);
    });
    kept.write(&format!("{UPPER}/{dir}new.log"), b"log\n");
    kept.settles("a large object, and a long path", false);
}

// spec(REPO): Once `ap` has moved a repository into the persisted home, it stays the agent's copy through every later rebuild.
// spec(REPO): To move to the new commit, have the agent pull it, or delete all persisted state with `ap reset <agent>`.
#[cfg(target_os = "linux")]
#[test]
fn a_kept_repository_stays_until_the_agent_pulls_or_a_reset() {
    let kept = KeptRepo::new("repo-stays");
    let old = common::repo::run(&kept.origin, &["rev-parse", "HEAD"]);
    kept.agent(|repo| fs::write(repo.join("note"), "note\n").unwrap());
    kept.rebuild();
    kept.run();
    assert_eq!(kept.head("?? note"), old);

    // With its work gone, it still stays.
    kept.agent(|repo| fs::remove_file(repo.join("note")).unwrap());
    let next = kept.rebuild();
    kept.run();
    assert!(kept.moved_in());
    assert_eq!(kept.head(""), old);

    let origin = kept.origin.to_str().unwrap().to_owned();
    kept.agent(|repo| in_repo(repo, &["pull", "-q", "--ff-only", &origin, "HEAD"]));
    kept.run();
    assert_eq!(kept.head(""), next);

    let last = kept.rebuild();
    kept.run();
    assert_eq!(kept.head(""), next);
    kept.reset();
    kept.run();
    assert_eq!(kept.head(""), last);
}

// spec(REPO): A repository that the agent deleted stays deleted.
#[cfg(target_os = "linux")]
#[test]
fn a_repository_that_the_agent_deleted_stays_deleted() {
    let kept = KeptRepo::new("repo-deleted");
    let old = kept.layer().unwrap();
    let copy = kept.home().join("tree").join(UPPER);
    fs::create_dir_all(copy.parent().unwrap()).unwrap();
    fs::write(&copy, "").unwrap();
    kept.record(&format!(
        "DIR \"upper\" 755\nDIR \"upper/git\" 755\nCHAR \"{UPPER}\" 0 0 0\n"
    ));
    let deleted = kept.records();
    kept.rebuild();
    kept.run();
    assert_eq!(kept.records(), deleted);
    assert!(!old.exists());
}

// spec(REPO): When a rebuild removes a `REPO`, its repository leaves the persisted home too, unless the agent left work in it.
// spec(REPO): Files that the agent itself made at a new `REPO`'s path stay in the repository's place.
#[cfg(target_os = "linux")]
#[test]
fn a_rebuild_with_no_repo_removes_a_repository_with_no_work() {
    let kept = KeptRepo::new("repo-removed");
    let old = kept.layer().unwrap();
    kept.agent(|repo| fs::write(repo.join("build.log"), "log\n").unwrap());
    kept.build(false);
    assert!(old.exists());
    kept.run();
    assert_eq!(kept.records(), Default::default());
    assert!(!old.exists());

    // The directory that the agent makes there itself stays whole when the
    // `REPO` is back.
    kept.agent(|dir| {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("README.md"), "mine\n").unwrap();
    });
    let mine = listing(&kept.seen());
    kept.rebuild();
    kept.run();
    assert!(listing(&kept.seen()) == mine);

    kept.reset();
    kept.run();
    let old = kept.layer().unwrap();
    let commit = common::repo::run(&kept.origin, &["rev-parse", "HEAD"]);
    kept.agent(|repo| in_repo(repo, &["branch", "wip"]));
    kept.build(false);
    kept.run();
    assert_eq!(kept.head(""), commit);
    assert!(!old.exists());
}

// spec(Build): `ap rm` and rebuilds free a layer only when no agent or active run still needs it, and no repository an agent kept still depends on it (see [REPO](#repo)).
#[cfg(target_os = "linux")]
#[test]
fn removing_the_agent_frees_the_layer_its_repository_depended_on() {
    let kept = KeptRepo::new("repo-rm");
    let old = kept.layer().unwrap();
    kept.agent(|repo| in_repo(repo, &["branch", "wip"]));
    kept.rebuild();
    let new = kept.layer().unwrap();
    assert!(old.exists() && new.exists());
    let output = kept.scratch.ap(&["rm", "kept"], &[]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(!old.exists() && !new.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn an_agent_with_repo_skill_and_mcp_gets_past_the_checks() {
    let scratch = Scratch::new("extensions");
    let dir = scratch.root.join("extended");
    extensions(&dir);
    // Nothing listens there, so the build has to use what is cached.
    let url = "https://localhost:1/tools.git";
    let source = cached_repo(&scratch.root, &scratch.home, url);
    let agentfile = format!("{RUNNABLE}REPO {url}\nSKILL ./skills/review\nMCP ./mcp\n");
    fs::write(dir.join("Agentfile"), &agentfile).unwrap();
    common::pin_harness(&scratch.home, &dir);
    let mut lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    lock.push_str(&source);
    fs::write(dir.join("Agentfile.lock"), lock).unwrap();
    scratch.build_locked(&dir, &agentfile);
    past_checks(&scratch.ap(&["run", "extended", "-p", "hi"], &[]));
}

// spec(SECRET): **Where the value comes from.** At run time, `ap` reads the value from the host environment variable `<name>`.
// spec(SECRET): If that is unset, it runs the command that `ap secret set <name> --command` kept (see [ap secret](#ap-secret)).
// spec(SECRET): A missing value makes the run fail, and the error names the secret.
// spec(SECRET): `ap run` runs the command with `sh -c` on the host, once per run, before any VM starts.
#[cfg(target_os = "linux")]
#[test]
fn a_secret_s_value_comes_from_its_variable_then_its_command() {
    let scratch = Scratch::new("secret-variable");
    let lines = "NETWORK +api.example.com\nSECRET API_TOKEN @api.example.com\n\
                 SECRET NOTE visible\n";
    scratch.build("secretive", &format!("{RUNNABLE}{lines}"));
    let both = [("API_TOKEN", "tok-1"), ("NOTE", "note-1")];
    past_checks(&scratch.ap(&["run", "secretive", "-p", "hi"], &both));
    for (name, other) in [("API_TOKEN", both[1]), ("NOTE", both[0])] {
        // Without its own variable or a command, nothing else gives a
        // secret its value: another secret's variable, one in another
        // case, or one that only names it.
        for env in [
            vec![other],
            vec![other, (&name.to_ascii_lowercase(), "tok-1")],
            vec![other, (&format!("AP_{name}"), "tok-1")],
        ] {
            let output = scratch.ap(&["run", "secretive", "-p", "hi"], &env);
            refused(&output, &format!("`SECRET {name}`"));
            let said = String::from_utf8_lossy(&output.stderr);
            assert!(
                said.contains(&format!("ap secret set {name} --command")),
                "{said}"
            );
        }
    }
    // The command counts its runs, through the shell's own syntax.
    let counts = "for word in once; do echo \"$word\" >>count; done; echo tok-2";
    secret_set(&scratch, "API_TOKEN", counts);
    // The variable comes first, so the command doesn't run.
    past_checks(&scratch.ap(&["run", "secretive", "-p", "hi"], &both));
    assert!(!scratch.root.join("count").exists());
    // Without the variable, the command runs once, and the run gets as far
    // as the boot.
    past_checks(&scratch.ap(&["run", "secretive", "-p", "hi"], &[both[1]]));
    assert_eq!(
        fs::read_to_string(scratch.root.join("count")).unwrap(),
        "once\n"
    );
    // A secret without a value still fails the run, after the command ran,
    // and before any VM starts.
    fs::remove_file(scratch.root.join("count")).unwrap();
    refused(
        &scratch.ap(&["run", "secretive", "-p", "hi"], &[]),
        "`SECRET NOTE`",
    );
    // Another secret's command is no command for this one.
    secret_set(&scratch, "NOTE_OTHER", "echo note");
    refused(
        &scratch.ap(&["run", "secretive", "-p", "hi"], &[]),
        "`SECRET NOTE`",
    );
    secret_set(&scratch, "NOTE", "echo note");
    past_checks(&scratch.ap(&["run", "secretive", "-p", "hi"], &[]));
}

/// Keeps `command` for the secret `name`, as `ap secret set` does.
fn secret_set(scratch: &Scratch, name: &str, command: &str) {
    let output = scratch.ap(&["secret", "set", name, "--command", command], &[]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
}

// spec(SECRET): Its standard input and standard error stay on the terminal, so a password manager can prompt.
#[cfg(target_os = "linux")]
#[test]
fn a_secret_s_command_reads_and_asks_on_your_terminal() {
    let scratch = Scratch::new("secret-terminal");
    scratch.build(
        "asks",
        &format!("{RUNNABLE}NETWORK +api.example.com\nSECRET API_TOKEN @api.example.com\n"),
    );
    secret_set(
        &scratch,
        "API_TOKEN",
        "echo 'Passphrase:' >&2; read -r typed; echo \"$typed\" >typed; echo tok",
    );
    let mut run = scratch.command(&["run", "asks", "-p", "hi"], &[]);
    let mut run = (run.stdin(Stdio::piped()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    run.stdin.take().unwrap().write_all(b"hunter2\n").unwrap();
    let output = run.wait_with_output().unwrap();
    past_checks(&output);
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Passphrase:"),
        "{output:?}"
    );
    assert_eq!(
        fs::read_to_string(scratch.root.join("typed")).unwrap(),
        "hunter2\n"
    );
}

// spec(SECRET): A command that exits with a failure, or prints nothing, fails the run with 125.
// spec(SECRET): The error names the secret and how the command ended, and never shows what it printed.
#[test]
fn a_secret_s_command_that_fails_or_prints_nothing_fails_the_run() {
    let scratch = Scratch::new("secret-failed");
    scratch.build(
        "failing",
        &format!("{RUNNABLE}NETWORK +api.example.com\nSECRET API_TOKEN @api.example.com\n"),
    );
    for (command, ended) in [
        ("printf printed-value-1; exit 3", "exited with status 3"),
        (
            "printf 'printed-value-1\\n'; kill -9 $$",
            "was killed by signal 9",
        ),
        ("true", "printed nothing"),
        ("printf '\\n\\n'", "printed nothing"),
    ] {
        secret_set(&scratch, "API_TOKEN", command);
        let output = scratch.ap(&["run", "failing", "-p", "hi"], &[]);
        refused(&output, "`SECRET API_TOKEN`");
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(said.contains(ended), "{command}: {said}");
        assert!(!said.contains("printed-value-1"), "{said}");
    }
}

// spec(SECRET): Only `ap secret set` on the host can name a command, never an Agentfile.
#[test]
fn an_agentfile_can_t_name_a_secret_s_command() {
    let scratch = Scratch::new("secret-agentfile");
    for line in [
        "SECRET API_TOKEN @api.example.com --command \"echo ran >ran\"",
        "SECRET API_TOKEN @api.example.com command=\"echo ran >ran\"",
        "SECRET API_TOKEN @api.example.com \"echo ran >ran\"",
    ] {
        let dir = scratch.root.join("commanding");
        fs::create_dir_all(&dir).unwrap();
        let agentfile = format!("{RUNNABLE}NETWORK +api.example.com\n{line}\n");
        fs::write(dir.join("Agentfile"), agentfile).unwrap();
        let output = scratch.ap(
            &["build", "--approve=/dev/null", dir.to_str().unwrap()],
            &[],
        );
        // The line itself is the error, and not the grants that weren't
        // approved.
        let said = String::from_utf8_lossy(&output.stderr);
        assert_ne!(output.status.code(), Some(0), "{line}: {said}");
        assert!(said.contains("Agentfile:5:"), "{line}: {said}");
        assert!(!scratch.root.join("ran").exists(), "{line}");
        assert!(!dir.join("ran").exists(), "{line}");
    }
    // Without a command, the same line builds.
    scratch.build(
        "commanding",
        &format!("{RUNNABLE}NETWORK +api.example.com\nSECRET API_TOKEN @api.example.com\n"),
    );
}

// spec(AUTH across harnesses): With `AUTH key`, on your host, `ap` reads `ANTHROPIC_API_KEY` for Claude Code, `CODEX_API_KEY` for Codex, and `GEMINI_API_KEY` for Antigravity, the way it reads any [secret](#secret).
#[cfg(target_os = "linux")]
#[test]
fn auth_key_and_token_need_their_variable_before_the_vm_starts() {
    let scratch = Scratch::new("auth");
    let codex = RUNNABLE.replace("claude:0.0.0", "codex:0.169.0");
    let opencode = RUNNABLE.replace("claude:0.0.0", "opencode:2.5.1");
    for (name, agentfile, variable) in [
        (
            "keyed",
            format!("{RUNNABLE}AUTH key\n"),
            "ANTHROPIC_API_KEY",
        ),
        (
            "tokened",
            format!("{RUNNABLE}AUTH token\n"),
            "CLAUDE_CODE_OAUTH_TOKEN",
        ),
        ("codex-keyed", format!("{codex}AUTH key\n"), "CODEX_API_KEY"),
        (
            "opencode-keyed",
            format!("{opencode}MODEL openrouter/z-ai/glm-5\nAUTH key\n"),
            "OPENROUTER_API_KEY",
        ),
    ] {
        scratch.build(name, &agentfile);
        let missing = scratch.ap(&["run", name, "-p", "hi"], &[]);
        refused(&missing, &format!("`{variable}`"));
        let stderr = String::from_utf8_lossy(&missing.stderr);
        assert!(!stderr.contains("not built"), "{stderr}");
        // Another harness's variable is no value for this one.
        let other = match variable {
            "CODEX_API_KEY" => "ANTHROPIC_API_KEY",
            _ => "CODEX_API_KEY",
        };
        refused(
            &scratch.ap(&["run", name, "-p", "hi"], &[(other, "sk-1")]),
            &format!("`{variable}`"),
        );
        past_checks(&scratch.ap(&["run", name, "-p", "hi"], &[(variable, "sk-1")]));
    }
}

// spec(SECRET): `AUTH key` and `AUTH token` read their variable in the same way.
#[cfg(target_os = "linux")]
#[test]
fn auth_key_and_token_run_their_variable_s_command() {
    let scratch = Scratch::new("auth-command");
    let codex = RUNNABLE.replace("claude:0.0.0", "codex:0.169.0");
    for (name, agentfile, variable, method) in [
        (
            "keyed",
            format!("{RUNNABLE}AUTH key\n"),
            "ANTHROPIC_API_KEY",
            "key",
        ),
        (
            "tokened",
            format!("{RUNNABLE}AUTH token\n"),
            "CLAUDE_CODE_OAUTH_TOKEN",
            "token",
        ),
        (
            "codex-keyed",
            format!("{codex}AUTH key\n"),
            "CODEX_API_KEY",
            "key",
        ),
    ] {
        scratch.build(name, &agentfile);
        let count = scratch.root.join(format!("{name}.count"));
        let command = format!("echo once >>{}; echo sk-2", count.display());
        secret_set(&scratch, variable, &command);
        // The variable comes first.
        past_checks(&scratch.ap(&["run", name, "-p", "hi"], &[(variable, "sk-1")]));
        assert!(!count.exists(), "{name}");
        past_checks(&scratch.ap(&["run", name, "-p", "hi"], &[]));
        assert_eq!(fs::read_to_string(&count).unwrap(), "once\n", "{name}");
        secret_set(&scratch, variable, "exit 4");
        let output = scratch.ap(&["run", name, "-p", "hi"], &[]);
        refused(&output, &format!("`AUTH {method}`"));
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(said.contains("exited with status 4"), "{said}");
        assert!(
            said.contains(&format!("ap secret show {variable}")),
            "{said}"
        );
    }
}

/// Fails unless `output` is a run that got past its checks, and failed
/// when it read the stand-in layer.
fn past_checks(output: &Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(FAILED), "{stderr}");
    assert!(stderr.contains(PAST_CHECKS), "{stderr}");
}

// spec(SHARE): A missing `<src>` is an error, at build time and at run time.
// spec(Grants): Share sources resolve at run time, so they are checked again at every run.
#[cfg(target_os = "linux")]
#[test]
fn a_missing_share_source_fails_the_build_and_the_run() {
    let scratch = Scratch::new("share-missing");
    let dir = scratch.root.join("missing");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("Agentfile"), format!("{RUNNABLE}SHARE ./app\n")).unwrap();
    common::pin_harness(&scratch.home, &dir);
    let output = scratch.ap(&["build", dir.to_str().unwrap()], &[]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Agentfile:4: "), "{stderr}");
    assert!(stderr.contains("No such file or directory"), "{stderr}");

    fs::create_dir_all(dir.join("app")).unwrap();
    scratch.build("missing", &format!("{RUNNABLE}SHARE ./app\n"));
    past_checks(&scratch.ap(&["run", "missing", "-p", "hi"], &[]));
    fs::remove_dir(dir.join("app")).unwrap();
    let output = scratch.ap(&["run", "missing", "-p", "hi"], &[]);
    refused(&output, "`SHARE ./app`: ");
    refused(&output, "No such file or directory");
}

// spec(SHARE): `ap build` records whether `<src>` is a file or a directory, and a run fails if that changed, because it can change the working directory (see [Run](#run)).
#[cfg(target_os = "linux")]
#[test]
fn a_share_source_that_changed_kind_fails_the_run() {
    let scratch = Scratch::new("share-kind");
    let dir = scratch.root.join("kind");
    fs::create_dir_all(dir.join("app")).unwrap();
    fs::write(dir.join("notes"), "one").unwrap();
    scratch.build(
        "kind",
        &format!("{RUNNABLE}SHARE ./app\nSHARE ./notes ro\n"),
    );
    past_checks(&scratch.ap(&["run", "kind", "-p", "hi"], &[]));

    fs::remove_dir(dir.join("app")).unwrap();
    fs::write(dir.join("app"), "now a file").unwrap();
    refused(
        &scratch.ap(&["run", "kind", "-p", "hi"], &[]),
        "`SHARE ./app`: it was a directory when the agent was built, and is a file now",
    );
    fs::remove_file(dir.join("app")).unwrap();
    fs::create_dir(dir.join("app")).unwrap();
    fs::remove_file(dir.join("notes")).unwrap();
    fs::create_dir(dir.join("notes")).unwrap();
    refused(
        &scratch.ap(&["run", "kind", "-p", "hi"], &[]),
        "`SHARE ./notes`: it was a file when the agent was built, and is a directory now",
    );
}

// spec(Grants): The build context is pinned.
// spec(Grants): `ap build` records its canonical path, and a run with a relative `SHARE` fails if that path no longer canonicalizes to itself, for example because a directory in it became a symlink.
// spec(Paths): A relative path resolves against the directory that contains the Agentfile.
#[cfg(target_os = "linux")]
#[test]
fn a_relative_share_fails_once_the_build_context_is_a_link() {
    let scratch = Scratch::new("share-pinned");
    let notes = scratch.home.join("notes");
    fs::create_dir_all(&notes).unwrap();
    for (name, share) in [("relative", "./app"), ("tilde", "~/notes")] {
        fs::create_dir_all(scratch.root.join(name).join("app")).unwrap();
        scratch.build(name, &format!("{RUNNABLE}SHARE {share}\n"));
        past_checks(&scratch.ap(&["run", name, "-p", "hi"], &[]));
        // The build context moves, and a link takes its place.
        let dir = scratch.root.join(name);
        let moved = scratch.root.join(format!("{name}-moved"));
        fs::rename(&dir, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &dir).unwrap();
    }
    refused(
        &scratch.ap(&["run", "relative", "-p", "hi"], &[]),
        &format!(
            "the agent was built from {}, which is now {}",
            scratch.root.join("relative").display(),
            scratch.root.join("relative-moved").display()
        ),
    );
    // A share that isn't relative doesn't resolve against the build context.
    past_checks(&scratch.ap(&["run", "tilde", "-p", "hi"], &[]));
}

// spec(Grants): `ap build` records its canonical path, and a run with a relative `SHARE` fails if that path no longer canonicalizes to itself, for example because a directory in it became a symlink.
#[cfg(target_os = "linux")]
#[test]
fn a_build_context_replaced_by_a_link_to_home_shares_nothing() {
    let scratch = Scratch::new("share-home");
    scratch.build("context", &format!("{RUNNABLE}SHARE .\n"));
    past_checks(&scratch.ap(&["run", "context", "-p", "hi"], &[]));
    let runs = ::store::Runs::new(scratch.home.join(".local/share/ap"));
    let counts = || {
        (
            runs.list().unwrap().runs.len(),
            runs.list_pending().unwrap().len(),
        )
    };
    // The run is recorded, with the share it kept changes for.
    assert_eq!(counts(), (1, 1));
    // An agent that can write to the directory above the build context
    // replaces it with a link to your home.
    let dir = scratch.root.join("context");
    fs::remove_dir_all(&dir).unwrap();
    std::os::unix::fs::symlink(&scratch.home, &dir).unwrap();
    refused(
        &scratch.ap(&["run", "context", "-p", "hi"], &[]),
        &format!(
            "the agent was built from {}, which is now {}",
            dir.display(),
            scratch.home.display()
        ),
    );
    // No other run is recorded, so nothing was shared.
    assert_eq!(counts(), (1, 1));
}

// spec(Grants): `ap` does the same with any name, path, host, or reason that it shows and that a source, an agent, or a guest chose, with any other text that a source names in a build's warnings and errors, with the reason that it gives a client for a session it refuses to start, and with what the processes behind a run's VM, network, and shares write to standard error.
#[cfg(target_os = "linux")]
#[test]
fn a_run_escapes_the_paths_of_the_agentfile_and_its_directory() {
    let scratch = Scratch::new("escape-path");
    let (name, shown) = HIDDEN;
    let agentfile = format!("{RUNNABLE}SHARE ./app\n");
    let dir = scratch.root.join(name).join("agent");
    let shown = format!("{}/{shown}", scratch.root.display());
    let app = dir.join("app");
    fs::create_dir_all(&app).unwrap();
    scratch.build(&format!("{name}/agent"), &agentfile);
    let run = || scratch.ap(&["run", "agent", "-p", "hi"], &[]);
    past_checks(&run());
    let fails = |says: &str| refused_escaped(&run(), says);

    // The share's source can't be opened, can't be approved, and is gone.
    fs::set_permissions(&app, fs::Permissions::from_mode(0o000)).unwrap();
    let denied = run();
    // The next run of this check has to remove it, even if this one fails.
    fs::set_permissions(&app, fs::Permissions::from_mode(0o755)).unwrap();
    let says = format!("`SHARE ./app`: {shown}/agent/app: Permission denied");
    refused_escaped(&denied, &says);
    fs::remove_dir(&app).unwrap();
    let not_utf8 = dir.join(OsStr::from_bytes(b"\xff"));
    fs::create_dir(&not_utf8).unwrap();
    std::os::unix::fs::symlink(&not_utf8, &app).unwrap();
    fails(&format!("{shown}/agent/\u{fffd} isn't UTF-8"));
    fs::remove_file(&app).unwrap();
    fails(&format!("`SHARE ./app`: {shown}/agent/"));
    fs::create_dir(&app).unwrap();

    // The approval is damaged, before a run checks it and before it keeps
    // what you approved since.
    let damaged = format!("the approval for {shown}/agent/Agentfile: line 1 isn't its ");
    let store = scratch.home.join(".local/share/ap");
    let approvals = ::store::Approvals::new(&store);
    let wider = "PATH /srv rw\nNETWORK -\nPOLICY -\n".parse().unwrap();
    let subject = ::store::Subject::from(&dir.join("Agentfile"));
    let shares = ap::approval::Shares::check(&approvals, subject, wider).unwrap();
    for approval in fs::read_dir(store.join("approvals")).unwrap() {
        fs::write(approval.unwrap().path(), "NOPE\n").unwrap();
    }
    fails(&damaged);
    let kept = shares.keep(&approvals).unwrap_err();
    assert!(kept.starts_with(&damaged), "{kept:?}");

    // The directory is somewhere else, and then gone.
    let moved = scratch.root.join(name).join("moved");
    fs::rename(&dir, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &dir).unwrap();
    fails(&format!(
        "the agent was built from {shown}/agent, which is now {shown}/moved. Build it again"
    ));
    fs::remove_file(&dir).unwrap();
    fails(&format!(
        "the agent was built from {shown}/agent, which can't be found now: "
    ));
}

// spec(Grants): `ap` does the same with any name, path, host, or reason that it shows and that a source, an agent, or a guest chose, with any other text that a source names in a build's warnings and errors, with the reason that it gives a client for a session it refuses to start, and with what the processes behind a run's VM, network, and shares write to standard error.
#[cfg(target_os = "linux")]
#[test]
fn a_run_escapes_the_name_of_its_directory_in_a_guest_path() {
    let scratch = Scratch::new("escape-guest-path");
    let (name, shown) = HIDDEN;
    let dir = scratch.root.join(name);
    let sub = dir.join("sub");
    fs::create_dir_all(&sub).unwrap();
    // `SHARE .` maps to the directory's name in the guest's home.
    let agentfile = "AGENT antigravity:1.5.30\nOS minimal\nNETWORK -\nSHARE .\n\
                     PERSIST sessions\nPERMISSIONS -write:.\n";
    fs::write(dir.join("Agentfile"), agentfile).unwrap();
    common::pin_harness(&scratch.home, &dir);
    let approve = format!(
        "--approve={}",
        scratch.grants(&dir, agentfile, "approved-grants").display()
    );
    let output = scratch.ap(&["build", "-t", "agent", &approve, name], &[]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let run = |more: &[&str]| scratch.ap(&[&["run", "agent", "-p", "hi"], more].concat(), &[]);
    past_checks(&run(&[]));

    // A `-write` rule reaches a directory that the agent can enter, and
    // that `ap` can't list.
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o311)).unwrap();
    let unlisted = run(&[]);
    // A typed share is opened before the rule is read.
    let mut unopened = scratch.command(&["run", "agent", "-p", "hi", "--share", "."], &[]);
    let unopened = unopened.current_dir(&sub).output().unwrap();
    // The next run of this check has to remove it, even if this one fails.
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)).unwrap();
    refused_escaped(
        &unlisted,
        &format!("can't list `/home/agent/{shown}/sub` to look for symlinks: "),
    );

    let root = scratch.root.display();
    refused_escaped(
        &unopened,
        &format!("`--share .`: {root}/{shown}/sub: Permission denied"),
    );
    let overlap = format!(
        "`--share {shown}`: the destination `/home/agent/{shown}` overlaps `/home/agent/{shown}` from line 4"
    );
    refused_escaped(&run(&["--share", name]), &overlap);
    let typed = format!("~/{name}");
    let mut homeless = scratch.command(&["run", &typed, "-p", "hi"], &[]);
    homeless
        .env("HOME", "home")
        .env("XDG_DATA_HOME", scratch.home.join(".local/share"));
    refused_escaped(
        &homeless.output().unwrap(),
        &format!("HOME isn't an absolute path, so there's no ~/{shown}"),
    );

    let none = format!("agent agent has no session in /home/agent/{shown} to resume");
    refused_escaped(&run(&["--resume"]), &none);
    let store = scratch.home.join(".local/share/ap");
    let history = ap::store::sessions(&store, "agent", "antigravity", Some(&dir)).unwrap();
    let lock = File::open(ap::store::state_lock(&history)).unwrap();
    lock.lock_shared().unwrap();
    let active = format!("another run of agent agent is active in /home/agent/{shown}, ");
    refused_escaped(&run(&["--resume"]), &format!("{active}so its session"));
    refused_escaped(&run(&[]), &format!("{active}and only one run"));
}

// spec(Paths): A relative path resolves against the directory that contains the Agentfile.
#[cfg(target_os = "linux")]
#[test]
fn a_relative_share_resolves_against_the_directory_built_from() {
    let scratch = Scratch::new("share-relative");
    let dir = scratch.root.join("built");
    fs::create_dir_all(dir.join("app")).unwrap();
    // Where the runs start holds an `app` too, and a sibling of the build
    // context.
    let elsewhere = scratch.root.join("elsewhere");
    fs::create_dir_all(elsewhere.join("app")).unwrap();
    fs::create_dir_all(scratch.root.join("sibling")).unwrap();
    scratch.build(
        "built",
        &format!("{RUNNABLE}SHARE ./app\nSHARE ../sibling /srv/sibling\n"),
    );
    let agent = ::store::Agents::new(scratch.home.join(".local/share/ap"))
        .get("built")
        .unwrap()
        .unwrap();
    let shares: Vec<&[String]> = (agent.declared.iter())
        .filter(|declared| declared.name == "SHARE")
        .map(|declared| declared.arguments.as_slice())
        .collect();
    assert_eq!(shares, [&["./app"][..], &["../sibling", "/srv/sibling"]]);

    // The run resolves the shares then, wherever it starts from, and one
    // made after the build is found.
    fs::remove_dir(scratch.root.join("sibling")).unwrap();
    fs::create_dir_all(scratch.root.join("sibling")).unwrap();
    let output = (scratch.command(&["run", "built", "-p", "hi"], &[]))
        .current_dir(&elsewhere)
        .output()
        .unwrap();
    past_checks(&output);
    let runs = ::store::Runs::new(scratch.home.join(".local/share/ap"));
    let [run] = &runs.list_pending().unwrap()[..] else {
        panic!("not one run with a pending directory");
    };
    let shares = runs.pending_shares(run).unwrap();
    let roots: Vec<&Path> = shares.iter().map(|share| share.root.as_path()).collect();
    assert_eq!(roots, [dir.join("app"), scratch.root.join("sibling")]);
}

// spec(SHARE): `SHARE` gives the agent a live view of a host file or directory while it runs.
#[cfg(target_os = "linux")]
#[test]
fn a_run_with_ro_and_rw_directory_shares_gets_past_its_checks() {
    let scratch = Scratch::new("share-modes");
    let dir = scratch.root.join("modes");
    fs::create_dir_all(dir.join("notes")).unwrap();
    fs::create_dir_all(dir.join("work")).unwrap();
    scratch.build(
        "modes",
        &format!("{RUNNABLE}SHARE ./notes /srv/notes ro\nSHARE ./work rw\n"),
    );
    past_checks(&scratch.ap(&["run", "modes", "-p", "hi"], &[]));
}

/// Makes this process, and each one it starts, see a kernel without
/// Landlock, whose first call the kernel then doesn't know.
#[cfg(target_os = "linux")]
fn hide_landlock() -> std::io::Result<()> {
    let refused = libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32;
    // SAFETY: these only build instructions.
    let mut filter = unsafe {
        [
            // The call's number, which is the first word that a filter reads.
            libc::BPF_STMT((libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16, 0),
            libc::BPF_JUMP(
                (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
                libc::SYS_landlock_create_ruleset as u32,
                0,
                1,
            ),
            libc::BPF_STMT((libc::BPF_RET | libc::BPF_K) as u16, refused),
            libc::BPF_STMT(
                (libc::BPF_RET | libc::BPF_K) as u16,
                libc::SECCOMP_RET_ALLOW,
            ),
        ]
    };
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: both calls match the kernel's signatures, and `program` and the
    // filter it points to outlive the last one, which copies them.
    let installed = unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
            && libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                &raw const program,
            ) == 0
    };
    match installed {
        true => Ok(()),
        false => Err(std::io::Error::last_os_error()),
    }
}

// spec(Host requirements): On Linux, a run with a share or persisted state needs Linux 5.19 or newer with Landlock on.
// spec(Host requirements): Without it, the run fails before the harness starts, and the error says what it needs.
#[cfg(target_os = "linux")]
#[test]
fn a_run_with_a_share_or_persisted_state_needs_landlock() {
    let scratch = Scratch::new("no-landlock");
    fs::create_dir_all(scratch.root.join("shares/work")).unwrap();
    for (name, instruction, needs) in [
        ("shares", "SHARE ./work\n", true),
        ("persists", "PERSIST sessions\n", true),
        ("neither", "", false),
    ] {
        scratch.build(name, &format!("{RUNNABLE}{instruction}"));
        let mut command = scratch.command(&["run", name, "-p", "hi"], &[]);
        // SAFETY: `hide_landlock` only makes system calls.
        unsafe { command.pre_exec(hide_landlock) };
        let output = command.output().unwrap();
        match needs {
            true => refused(&output, "needs Linux 5.19 or newer with Landlock on"),
            false => past_checks(&output),
        }
    }
}

// Its root is the file, and nothing is pending until the agent writes it.
#[cfg(target_os = "linux")]
#[test]
fn a_run_keeps_a_pending_directory_for_a_shared_file() {
    let scratch = Scratch::new("share-file-pending");
    let dir = scratch.root.join("file");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("notes.txt"), "one").unwrap();
    scratch.build("file", &format!("{RUNNABLE}SHARE ./notes.txt\n"));
    past_checks(&scratch.ap(&["run", "file", "-p", "hi"], &[]));
    let runs = ::store::Runs::new(scratch.home.join(".local/share/ap"));
    let [run] = &runs.list_pending().unwrap()[..] else {
        panic!("not one run with a pending directory");
    };
    let [share] = &runs.pending_shares(run).unwrap()[..] else {
        panic!("not one copy-on-write share");
    };
    assert_eq!(share.root, dir.join("notes.txt"));
    assert_eq!(fs::read(share.dir.join("records")).unwrap(), b"");
    let diff = scratch.ap(&["diff", run], &[]);
    assert_eq!(diff.status.code(), Some(0), "{diff:?}");
    assert!(diff.stdout.is_empty(), "{diff:?}");
}

// spec(SHARE): **Bringing changes back.** Unapplied copy-on-write changes are kept per run, and they survive the end of the run until you apply or discard them.
#[cfg(target_os = "linux")]
#[test]
fn a_run_keeps_a_pending_directory_for_each_copy_on_write_share() {
    let scratch = Scratch::new("share-pending");
    let dir = scratch.root.join("cow");
    fs::create_dir_all(dir.join("app")).unwrap();
    fs::create_dir_all(dir.join("docs")).unwrap();
    scratch.build(
        "cow",
        &format!("{RUNNABLE}SHARE ./app\nSHARE ./docs /docs ro\nSHARE ./docs /srv\n"),
    );
    past_checks(&scratch.ap(&["run", "cow", "-p", "hi"], &[]));
    let runs = ::store::Runs::new(scratch.home.join(".local/share/ap"));
    let [run] = &runs.list_pending().unwrap()[..] else {
        panic!("not one run with a pending directory");
    };
    let shares = runs.pending_shares(run).unwrap();
    let roots: Vec<&Path> = shares.iter().map(|share| share.root.as_path()).collect();
    assert_eq!(roots, [dir.join("app"), dir.join("docs")]);
    // The share server made what it keeps, and nothing is pending yet.
    for share in &shares {
        assert!(share.dir.join("tree").is_dir(), "{}", share.dir.display());
    }
    assert!(!runs.has_pending(run).unwrap());
}

// spec(SHARE): The run fails if the share's destination overlaps another one, if the path isn't a directory, or if its name is missing, as for `/`, or isn't UTF-8.
#[test]
fn a_run_whose_share_destinations_overlap_fails() {
    let scratch = Scratch::new("share-overlap");
    let dir = scratch.root.join("overlap");
    fs::create_dir_all(dir.join("a")).unwrap();
    fs::create_dir_all(dir.join("b")).unwrap();
    scratch.build(
        "overlap",
        &format!("{RUNNABLE}SHARE ./a /data ro\nSHARE ./b /srv ro\n"),
    );
    // A build refuses overlapping destinations, so the record is changed
    // as a share that only the run adds would change it.
    let agents = ::store::Agents::new(scratch.home.join(".local/share/ap"));
    let mut agent = agents.get("overlap").unwrap().unwrap();
    let share = agent
        .declared
        .iter_mut()
        .find(|declared| {
            declared
                .arguments
                .first()
                .is_some_and(|source| source == "./b")
        })
        .unwrap();
    share.arguments[1] = "/data/b".to_owned();
    agents.record(&agent, true).unwrap();
    refused(
        &scratch.ap(&["run", "overlap", "-p", "hi"], &[]),
        "the destination `/data/b` overlaps `/data`",
    );
}

/// Every approval in the store under `home`, by file name.
fn approvals(home: &Path) -> Vec<(String, Vec<u8>)> {
    let dir = home.join(".local/share/ap/approvals");
    let mut found: Vec<(String, Vec<u8>)> = match fs::read_dir(&dir) {
        Ok(entries) => entries
            .map(|entry| {
                let entry = entry.unwrap();
                let name = entry.file_name().to_string_lossy().into_owned();
                (name, fs::read(entry.path()).unwrap())
            })
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => panic!("{}: {error}", dir.display()),
    };
    found.sort();
    found
}

// spec(SHARE): `ap run --share <directory>` adds a copy-on-write share for a single run.
// spec(Grants): Options you type on the command line (for example, `ap run --share .`) are already your decision and need no approval.
// spec(Run): **Flags.** `ap run` takes `-p`/`--prompt`, `-i`, `-t`, `--share`, `--network`, `--resume`, `--gui`, `--record=<path>`, and `--approve=<file>`.
#[cfg(target_os = "linux")]
#[test]
fn a_run_with_share_asks_nothing_and_keeps_its_changes_pending() {
    let scratch = Scratch::new("run-share");
    scratch.build("plain", RUNNABLE);
    let project = scratch.root.join("project");
    fs::create_dir_all(&project).unwrap();
    let before = approvals(&scratch.home);
    // Standard input is no terminal, so a question would fail the run.
    past_checks(&scratch.ap(&["run", "plain", "--share", "project", "-p", "hi"], &[]));
    assert_eq!(approvals(&scratch.home), before);
    let runs = ::store::Runs::new(scratch.home.join(".local/share/ap"));
    let [run] = &runs.list_pending().unwrap()[..] else {
        panic!("not one run with a pending directory");
    };
    let shares = runs.pending_shares(run).unwrap();
    let roots: Vec<&Path> = shares.iter().map(|share| share.root.as_path()).collect();
    assert_eq!(roots, [project.as_path()]);
}

// spec(SHARE): The run fails if the share's destination overlaps another one, if the path isn't a directory, or if its name is missing, as for `/`, or isn't UTF-8.
// spec(SHARE): It can appear once and takes no destination: the path resolves against your current directory, it maps to `~/<directory name>`, and it becomes the working directory, ahead of any `WORKDIR` in the Agentfile.
#[cfg(target_os = "linux")]
#[test]
fn a_run_takes_share_once_and_only_for_a_directory() {
    let scratch = Scratch::new("run-share-once");
    scratch.build("plain", RUNNABLE);
    fs::create_dir_all(scratch.root.join("one")).unwrap();
    fs::create_dir_all(scratch.root.join("two")).unwrap();
    fs::write(scratch.root.join("notes.txt"), "one").unwrap();
    refused(
        &scratch.ap(
            &[
                "run", "plain", "--share", "one", "--share", "two", "-p", "hi",
            ],
            &[],
        ),
        "`ap run --share` can appear only once",
    );
    refused(
        &scratch.ap(&["run", "plain", "--share", "notes.txt", "-p", "hi"], &[]),
        "`--share notes.txt`: it isn't a directory",
    );
    refused(
        &scratch.ap(&["run", "plain", "--share", "missing", "-p", "hi"], &[]),
        "`--share missing`: ",
    );
    refused(
        &scratch.ap(&["run", "plain", "--share", "/", "-p", "hi"], &[]),
        "`--share /`: it has no name to map to",
    );
    let latin1 = OsStr::from_bytes(b"caf\xe9");
    fs::create_dir_all(scratch.root.join(latin1)).unwrap();
    let output = (scratch.command(&["run", "plain", "-p", "hi", "--share"], &[]))
        .arg(latin1)
        .output()
        .unwrap();
    refused(&output, "its name isn't UTF-8");
    let runs = ::store::Runs::new(scratch.home.join(".local/share/ap"));
    assert!(runs.list_pending().unwrap().is_empty());
}

// spec(SHARE): The run fails if the share's destination overlaps another one, if the path isn't a directory, or if its name is missing, as for `/`, or isn't UTF-8.
#[cfg(target_os = "linux")]
#[test]
fn a_run_whose_share_overlaps_a_destination_fails() {
    let scratch = Scratch::new("run-share-overlap");
    let dir = scratch.root.join("overlap");
    fs::create_dir_all(dir.join("app")).unwrap();
    scratch.build("overlap", &format!("{RUNNABLE}SHARE ./app ro\n"));
    let mine = scratch.root.join("mine");
    for name in ["app", ".claude", "other"] {
        fs::create_dir_all(mine.join(name)).unwrap();
    }
    let share = |name: &str| {
        let path = mine.join(name);
        scratch.ap(
            &[
                "run",
                "overlap",
                "--share",
                path.to_str().unwrap(),
                "-p",
                "hi",
            ],
            &[],
        )
    };
    refused(
        &share("app"),
        "the destination `/home/agent/app` overlaps `/home/agent/app`",
    );
    refused(
        &share(".claude"),
        "the destination `/home/agent/.claude` is reserved",
    );
    past_checks(&share("other"));
}

// spec(Run): **Agentfile edition.** A built agent records the Agentfile edition it was built with, defaulting to edition 1 for records built before editions were recorded.
// spec(Run): `ap run` interprets stored declarations under that edition and refuses an unsupported edition with status 125 before resolving secrets or starting a VM, naming the agent and `ap`'s version and telling you to rebuild or use a compatible `ap`.
#[cfg(target_os = "linux")]
#[test]
fn built_agent_records_edition_defaults_legacy_and_refuses_unsupported_before_secrets_or_vm() {
    let scratch = Scratch::new("agentfile-edition");
    let version_out = scratch.ap(&["--version"], &[]);
    assert_eq!(version_out.status.code(), Some(0));
    let version = String::from_utf8(version_out.stdout)
        .unwrap()
        .trim()
        .to_owned();

    let agentfile = format!("{RUNNABLE}SECRET REQUIRED_TOKEN visible\n");
    scratch.build("notes", &agentfile);

    let record_path = scratch.home.join(".local/share/ap/agents/notes");
    let recorded = fs::read_to_string(&record_path).unwrap();
    assert!(
        recorded.starts_with("EDITION 1\n"),
        "expected EDITION 1 header in:\n{recorded}"
    );

    // Strip `EDITION 1` to simulate a legacy pre-v0.1.0 stored agent record.
    let legacy = recorded.strip_prefix("EDITION 1\n").unwrap().to_owned();
    fs::write(&record_path, &legacy).unwrap();
    // Legacy record defaults to edition 1: missing secret is checked, and with
    // the secret set it gets past checks.
    refused(
        &scratch.ap(&["run", "notes", "-p", "hi"], &[]),
        "REQUIRED_TOKEN",
    );
    past_checks(&scratch.ap(&["run", "notes", "-p", "hi"], &[("REQUIRED_TOKEN", "ok")]));

    // Configure a secret command that would leave a marker if resolved.
    let marker = scratch.root.join("secret-ran");
    let set_cmd = format!("touch {} && echo secret", marker.display());
    let set = scratch.ap(
        &["secret", "set", "REQUIRED_TOKEN", "--command", &set_cmd],
        &[],
    );
    assert_eq!(
        set.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&set.stderr)
    );

    // Rewrite the record to an unsupported future edition (with an unknown
    // future declaration line as well).
    let future = format!("EDITION 2\n{legacy}FUTURE_OPTION enabled\n");
    fs::write(&record_path, &future).unwrap();

    let output = scratch.ap(&["run", "notes", "-p", "hi"], &[]);
    let err = String::from_utf8_lossy(&output.stderr);
    refused(&output, "notes");
    assert!(err.contains("Agentfile edition 2"), "{err}");
    assert!(err.contains(&version), "{err}");
    assert!(
        err.contains("Rebuild it with `ap build` or use a compatible `ap`"),
        "{err}"
    );
    assert!(
        !err.contains("REQUIRED_TOKEN"),
        "secret check ran before edition check: {err}"
    );
    assert!(
        !marker.exists(),
        "secret command executed before edition check"
    );

    // Rebuilding from the same directory replaces the unsupported record with
    // edition 1 so the agent runs again.
    scratch.build_locked(&scratch.root.join("notes"), &agentfile);
    let rebuilt = fs::read_to_string(&record_path).unwrap();
    assert!(rebuilt.starts_with("EDITION 1\n"), "{rebuilt}");
    past_checks(&scratch.ap(&["run", "notes", "-p", "hi"], &[("REQUIRED_TOKEN", "ok")]));
}
