//! `ap ps`, from SPEC.md's `ap ps` section. Nothing here boots: a test makes
//! a run active the way a run process does, by holding the lock on its
//! record, and gives it a socket in the runtime directory. The boots are in
//! `t1`.
//!
//! The checks of what each command that only prints does when it can't are
//! here too, for `ap ps` and the others.

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "the tests that use them need Linux")
)]

mod common;

use std::fs;
use std::io::{self, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use store::{Held, Runs};

/// A second, in the nanoseconds a run's record keeps.
const SECOND: u128 = 1_000_000_000;

/// Commands that print what you asked for once [`Scratch::fill`] ran, each
/// with its exit status, and its exit status when it can't print.
const PRINTS: [(&[&str], i32, i32); 7] = [
    (&["ps"], 0, 1),
    (&["ls"], 0, 1),
    (&["inspect", "notes"], 0, 1),
    (&["inspect", "notes", "--network=example.com"], 1, 125),
    (&["secret", "show", "TOKEN"], 0, 1),
    (&["secret", "ls"], 0, 1),
    (&["--version"], 0, 1),
];

/// As in [`PRINTS`], for a name the agent may reach, whose answer has a note
/// after it on standard error.
const ALLOWED: (&[&str], i32, i32) = (&["inspect", "notes", "--network=github.com"], 0, 125);

/// A test's own home, and the runtime directory `ap` uses without
/// `XDG_RUNTIME_DIR`.
struct Scratch {
    home: PathBuf,
    store: PathBuf,
    runtime: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("ps").join(name);
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let store = home.join(".local/share/ap");
        let runtime = store.join("runtime");
        fs::create_dir_all(&runtime).unwrap();
        Scratch {
            home,
            store,
            runtime,
        }
    }

    /// Runs `ap` with only `HOME` in its environment.
    fn ap(&self, args: &[&str]) -> Output {
        self.ap_with(None, args)
    }

    /// Runs `ap` with `HOME`, and this `XDG_RUNTIME_DIR` if there is one.
    fn ap_with(&self, xdg_runtime_dir: Option<&Path>, args: &[&str]) -> Output {
        self.command(args)
            .envs(xdg_runtime_dir.map(|dir| ("XDG_RUNTIME_DIR", dir)))
            .output()
            .unwrap()
    }

    /// `ap` with these arguments, and only `HOME` in its environment.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ap"));
        command.args(args).env_clear().env("HOME", &self.home);
        command
    }

    /// Builds the agent `notes`, which may reach `github.com` and its
    /// harness's hosts, and keeps a command for the secret `TOKEN`, so that
    /// [`PRINTS`] and [`ALLOWED`] have something to print.
    fn fill(&self) {
        common::seed_os(&self.store);
        let dir = self.home.join("notes");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("Agentfile"),
            "AGENT claude\nOS minimal\nNETWORK +github.com\n",
        )
        .unwrap();
        common::pin_harness(&self.home, &dir);
        let grants = self.home.join("approved-grants");
        fs::write(
            &grants,
            "AGENT claude\nNETWORK -\nNETWORK +github.com\nPOLICY -\n",
        )
        .unwrap();
        let approve = format!("--approve={}", grants.display());
        for args in [
            &["build", &approve, dir.to_str().unwrap()][..],
            &["secret", "set", "TOKEN", "--command", "pass show token"],
        ] {
            let output = self.ap(args);
            assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        }
    }

    /// Records a run of `agent`, and gives it a socket, as an `ap run`
    /// without `XDG_RUNTIME_DIR` does. The run is active until the returned
    /// hold drops.
    fn run(&self, agent: &str, started: u128) -> (String, Held, UnixListener) {
        self.run_with(None, agent, started)
    }

    /// Like [`Scratch::run`], for an `ap run` with this `XDG_RUNTIME_DIR`.
    fn run_with(
        &self,
        xdg_runtime_dir: Option<&Path>,
        agent: &str,
        started: u128,
    ) -> (String, Held, UnixListener) {
        let runs = Runs::new(&self.store);
        let run = runs.create(agent, started).unwrap();
        let record = runs.hold(&run.name).unwrap();
        let dir = ap::runs::runtime_dir(xdg_runtime_dir.map(Path::as_os_str), &self.store);
        let socket = ap::runs::bind(&dir, &self.store, &run.name).unwrap();
        (run.name, record, socket)
    }
}

// spec(Grants): Where `ap` names the agent of such an image's run, as `ap ps` does, it shows the digest.
#[cfg(target_os = "linux")]
#[test]
fn ap_ps_shows_the_digest_of_an_image_with_no_local_agentfile() {
    let scratch = Scratch::new("digest");
    let digest = store::sha256(b"image");
    let (run, _record, _socket) = scratch.run(&digest, 1_794_567_729 * SECOND);

    let output = scratch.ap(&["ps"]);

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let agent = "AGENT";
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!(
            "NAME      {agent:64}  STARTED\n\
             {run}  {digest}  2026-11-13T11:02:09Z\n"
        )
    );
}

// spec(ap ps): It exits 0, even when no run is active.
#[test]
fn with_no_active_run_ap_ps_prints_its_header_and_exits_0() {
    let scratch = Scratch::new("none");
    // Nothing has made the runtime directory yet.
    fs::remove_dir(&scratch.runtime).unwrap();
    for _ in 0..2 {
        let output = scratch.ap(&["ps"]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert_eq!(output.stdout, b"NAME  AGENT  STARTED\n", "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        fs::create_dir_all(&scratch.runtime).unwrap();
    }
}

// spec(ap ps): `ap ps` lists the active runs.
// spec(ap ps): It prints a header row, then one row per run, newest first, with the run's name, its agent, and when it started.
#[cfg(target_os = "linux")]
#[test]
fn ap_ps_lists_the_active_runs_newest_first() {
    let scratch = Scratch::new("active");
    let (older, _older_record, _older_socket) = scratch.run("notes", 1_794_567_729 * SECOND);
    let (newer, _newer_record, _newer_socket) =
        scratch.run("review-bot", 1_794_567_790 * SECOND + 5);
    // A run whose `ap run` is gone, though its socket is still here.
    let (ended, ended_record, _ended_socket) = scratch.run("notes", 1_794_567_800 * SECOND);
    drop(ended_record);
    // An active run with no socket, and a file that isn't a run's.
    let runs = Runs::new(&scratch.store);
    let hidden = runs.create("notes", 1_794_567_810 * SECOND).unwrap();
    let _hidden_record = runs.hold(&hidden.name).unwrap();
    fs::write(scratch.runtime.join("notes.txt"), "").unwrap();

    let output = scratch.ap(&["ps"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        stdout,
        format!(
            "NAME      AGENT       STARTED\n\
             {newer}  review-bot  2026-11-13T11:03:10Z\n\
             {older}  notes       2026-11-13T11:02:09Z\n"
        ),
        "{ended} is listed"
    );
}

// spec(ap ps): `ap ps`, `ap attach`, `ap exec`, and `ap stop` find an active run whatever `XDG_RUNTIME_DIR` it started with.
#[cfg(target_os = "linux")]
#[test]
fn ap_ps_lists_a_run_started_with_another_xdg_runtime_dir() {
    let scratch = Scratch::new("elsewhere");
    let [one, other] = ["one", "other"].map(|name| scratch.home.join(name));
    let started = 1_794_567_729 * SECOND;
    let (without, _without_record, _without_socket) = scratch.run("notes", started);
    let (with, _with_record, _with_socket) = scratch.run_with(Some(&one), "web", started + SECOND);
    // One whose `ap` is a link to the store's own runtime directory.
    let linked = scratch.home.join("linked");
    fs::create_dir(&linked).unwrap();
    std::os::unix::fs::symlink(&scratch.runtime, linked.join("ap")).unwrap();
    let (same, _same_record, _same_socket) =
        scratch.run_with(Some(&linked), "web", started + 2 * SECOND);

    for xdg_runtime_dir in [None, Some(&*one), Some(&*other)] {
        let output = scratch.ap_with(xdg_runtime_dir, &["ps"]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!(
                "NAME      AGENT  STARTED\n\
                 {same}  web    2026-11-13T11:02:11Z\n\
                 {with}  web    2026-11-13T11:02:10Z\n\
                 {without}  notes  2026-11-13T11:02:09Z\n"
            ),
            "with {xdg_runtime_dir:?}"
        );
    }
}

// spec(ap ps): `ap ps -a` also lists the finished runs whose logs are kept.
// spec(ap ps): It adds each run's status: `running`, or `exited` and the run's exit status.
#[cfg(target_os = "linux")]
#[test]
fn ap_ps_a_lists_the_finished_runs_with_logs_and_each_status() {
    let scratch = Scratch::new("all");
    let runs = Runs::new(&scratch.store);
    let (active, _active_record, _active_socket) = scratch.run("notes", 1_794_567_729 * SECOND);
    let exited = runs.create("review-bot", 1_794_567_790 * SECOND).unwrap();
    runs.create_log(&exited.name).unwrap();
    store::record_exit(&runs.hold(&exited.name).unwrap(), 3).unwrap();
    // A run whose `ap run` was killed records no status.
    let killed = runs.create("notes", 1_794_567_800 * SECOND).unwrap();
    runs.create_log(&killed.name).unwrap();
    // A finished run whose log is gone isn't listed.
    let deleted = runs.create("notes", 1_794_567_810 * SECOND).unwrap();

    let output = scratch.ap(&["ps", "-a"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        stdout,
        format!(
            "NAME      AGENT       STARTED               STATUS\n\
             {killed}  notes       2026-11-13T11:03:20Z  exited ?\n\
             {exited}  review-bot  2026-11-13T11:03:10Z  exited 3\n\
             {active}  notes       2026-11-13T11:02:09Z  running\n",
            killed = killed.name,
            exited = exited.name,
        ),
        "{} is listed",
        deleted.name
    );
}

// spec(ap ps): When `ap ps -a` can't read a run's record in full, it says so on standard error, names the run, and still lists the other runs.
// spec(ap ps): It lists that run as it lists any other, if the record still says which agent the run started, and when.
#[test]
fn ap_ps_a_names_the_runs_whose_records_it_can_t_read_and_lists_the_rest() {
    let scratch = Scratch::new("damaged");
    let runs = Runs::new(&scratch.store);
    let good = runs.create("notes", 1_794_567_729 * SECOND).unwrap().name;
    runs.create_log(&good).unwrap();
    store::record_exit(&runs.hold(&good).unwrap(), 3).unwrap();
    // A power loss can leave zeros where the line `EXITED 0` was.
    let cut = runs.create("notes", 1_794_567_790 * SECOND).unwrap().name;
    runs.create_log(&cut).unwrap();
    runs.appending(&cut).unwrap().write_all(&[0; 9]).unwrap();
    // This one no longer says whose run it is.
    fs::write(scratch.store.join("runs/lost"), [0; 40]).unwrap();
    runs.create_log("lost").unwrap();

    let output = scratch.ap(&["ps", "-a"]);

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!(
            "NAME      AGENT  STARTED               STATUS\n\
             {cut}  notes  2026-11-13T11:03:10Z  exited ?\n\
             {good}  notes  2026-11-13T11:02:09Z  exited 3\n"
        )
    );
    let warnings = String::from_utf8(output.stderr).unwrap();
    let named: Vec<_> = (warnings.lines())
        .map(|line| line.strip_prefix("ap: warning: ").unwrap())
        .map(|warning| warning.split_once(": bad line ").unwrap().0)
        .collect();
    let mut damaged = [format!("run {cut}"), "run lost".to_owned()];
    damaged.sort_unstable();
    assert_eq!(named, damaged, "{warnings}");
}

// spec(ap ps): A run with forwarded ports also shows them.
// spec(ap ps): They show in a last column, `PORTS`, as `127.0.0.1:<host port>-><guest port>` for each, and the column appears only when a run it lists forwards one.
#[cfg(target_os = "linux")]
#[test]
fn ap_ps_shows_the_ports_an_active_run_forwards() {
    let scratch = Scratch::new("ports");
    let runs = Runs::new(&scratch.store);
    let (plain, _plain_record, _plain_socket) = scratch.run("notes", 1_794_567_729 * SECOND);
    let forward = |host, guest| store::Forward { host, guest };
    let (forwarding, _record, _socket) = scratch.run("web", 1_794_567_790 * SECOND);
    let ports = [forward(5174, 5173), forward(9000, 8080)];
    store::record_ports(&runs.appending(&forwarding).unwrap(), &ports).unwrap();
    // A finished run forwards nothing, though its record keeps its ports.
    let finished = runs.create("web", 1_794_567_800 * SECOND).unwrap();
    store::record_ports(&runs.appending(&finished.name).unwrap(), &ports).unwrap();
    runs.create_log(&finished.name).unwrap();

    let output = scratch.ap(&["ps"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!(
            "NAME      AGENT  STARTED               PORTS\n\
             {forwarding}  web    2026-11-13T11:03:10Z  127.0.0.1:5174->5173, 127.0.0.1:9000->8080\n\
             {plain}  notes  2026-11-13T11:02:09Z\n"
        )
    );
    let output = scratch.ap(&["ps", "-a"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!(
            "NAME      AGENT  STARTED               STATUS    PORTS\n\
             {finished}  web    2026-11-13T11:03:20Z  exited ?\n\
             {forwarding}  web    2026-11-13T11:03:10Z  running   127.0.0.1:5174->5173, 127.0.0.1:9000->8080\n\
             {plain}  notes  2026-11-13T11:02:09Z  running\n",
            finished = finished.name,
        )
    );
}

// spec(ap ps): A run that another agent called shows the name of the run that called it, in a column `CALLER` before `PORTS`, which appears only when a run it lists was called.
// spec(ap ps): A run that no agent called shows `-` there.
// spec(ap ps): The status shows in a column `STATUS` before `CALLER`.
#[cfg(target_os = "linux")]
#[test]
fn ap_ps_shows_the_run_that_called_each_run_another_agent_called() {
    let scratch = Scratch::new("caller");
    let runs = Runs::new(&scratch.store);
    let ps = |args: &[&str]| {
        let output = scratch.ap(args);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let (first, _first_record, _first_socket) = scratch.run("notes", 1_794_567_729 * SECOND);
    // A finished run that the first run called keeps its caller, but `ap ps`
    // doesn't list it.
    let finished = runs.create("web", 1_794_567_810 * SECOND).unwrap().name;
    let chain = std::slice::from_ref(&first);
    store::record_chain(&runs.appending(&finished).unwrap(), chain).unwrap();
    runs.create_log(&finished).unwrap();
    store::record_exit(&runs.hold(&finished).unwrap(), 0).unwrap();
    assert_eq!(
        ps(&["ps"]),
        format!(
            "NAME      AGENT  STARTED\n\
             {first}  notes  2026-11-13T11:02:09Z\n"
        )
    );

    // The first run called the second, and the second called the third.
    let (second, _second_record, _second_socket) =
        scratch.run("review-bot", 1_794_567_790 * SECOND);
    store::record_chain(&runs.appending(&second).unwrap(), chain).unwrap();
    let (third, _third_record, _third_socket) = scratch.run("web", 1_794_567_800 * SECOND);
    let chain = [first.clone(), second.clone()];
    store::record_chain(&runs.appending(&third).unwrap(), &chain).unwrap();
    assert_eq!(
        ps(&["ps"]),
        format!(
            "NAME      AGENT       STARTED               CALLER\n\
             {third}  web         2026-11-13T11:03:20Z  {second}\n\
             {second}  review-bot  2026-11-13T11:03:10Z  {first}\n\
             {first}  notes       2026-11-13T11:02:09Z  -\n"
        )
    );
    assert_eq!(
        ps(&["ps", "-a"]),
        format!(
            "NAME      AGENT       STARTED               STATUS    CALLER\n\
             {finished}  web         2026-11-13T11:03:30Z  exited 0  {first}\n\
             {third}  web         2026-11-13T11:03:20Z  running   {second}\n\
             {second}  review-bot  2026-11-13T11:03:10Z  running   {first}\n\
             {first}  notes       2026-11-13T11:02:09Z  running   -\n"
        )
    );

    let forward = |host, guest| store::Forward { host, guest };
    store::record_ports(&runs.appending(&first).unwrap(), &[forward(5174, 5173)]).unwrap();
    store::record_ports(&runs.appending(&third).unwrap(), &[forward(9000, 8080)]).unwrap();
    assert_eq!(
        ps(&["ps"]),
        format!(
            "NAME      AGENT       STARTED               CALLER    PORTS\n\
             {third}  web         2026-11-13T11:03:20Z  {second}  127.0.0.1:9000->8080\n\
             {second}  review-bot  2026-11-13T11:03:10Z  {first}\n\
             {first}  notes       2026-11-13T11:02:09Z  -         127.0.0.1:5174->5173\n"
        )
    );
    assert_eq!(
        ps(&["ps", "-a"]),
        format!(
            "NAME      AGENT       STARTED               STATUS    CALLER    PORTS\n\
             {finished}  web         2026-11-13T11:03:30Z  exited 0  {first}\n\
             {third}  web         2026-11-13T11:03:20Z  running   {second}  127.0.0.1:9000->8080\n\
             {second}  review-bot  2026-11-13T11:03:10Z  running   {first}\n\
             {first}  notes       2026-11-13T11:02:09Z  running   -         127.0.0.1:5174->5173\n"
        )
    );
}

#[test]
fn other_arguments_print_usage() {
    let scratch = Scratch::new("arguments");
    for args in [&["ps", "-x"][..], &["ps", "notes"], &["ps", "-a", "-a"]] {
        let output = scratch.ap(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("ap ps"),
            "{output:?}"
        );
    }
}

// spec(Commands): If `ap ls`, `ap inspect`, `ap logs`, `ap ps`, `ap secret`, or `ap --version` can't write its standard output, or `ap logs` its standard error, it says so on standard error and exits with status 1, or 125 for `ap inspect --network`.
#[cfg(target_os = "linux")]
#[test]
fn output_that_can_t_be_written_is_an_error() {
    let scratch = Scratch::new("full");
    scratch.fill();
    let full = fs::File::options().write(true).open("/dev/full").unwrap();
    for (args, _, failed) in PRINTS.into_iter().chain([ALLOWED]) {
        let mut command = scratch.command(args);
        command.stdout(full.try_clone().unwrap());
        let output = command.output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "ap: can't write to standard output: No space left on device (os error 28)\n",
            "{args:?}"
        );
        assert_eq!(output.status.code(), Some(failed), "{args:?}");
        // The message can meet the same full disk, as with `&>`.
        command.stderr(full.try_clone().unwrap());
        let status = command.status().unwrap();
        assert_eq!(status.code(), Some(failed), "{args:?}");
    }
}

// spec(Commands): If what reads that output goes away, as `head` does once it has its lines, the command says nothing about it and exits as if it had written it all.
#[test]
fn a_reader_that_went_away_is_no_error() {
    let scratch = Scratch::new("no-reader");
    scratch.fill();
    let (reader, writer) = io::pipe().unwrap();
    drop(reader);
    for (args, status, _) in PRINTS {
        let mut command = scratch.command(args);
        command.stdout(writer.try_clone().unwrap());
        let output = command.output().unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stderr), "", "{args:?}");
        assert_eq!(output.status.code(), Some(status), "{args:?}");
    }
    // Standard error can be the same pipe, as with `2>&1 | head`.
    for (args, status, _) in PRINTS.into_iter().chain([ALLOWED]) {
        let mut command = scratch.command(args);
        command.stdout(writer.try_clone().unwrap());
        command.stderr(writer.try_clone().unwrap());
        let exited = command.status().unwrap();
        assert_eq!(exited.code(), Some(status), "{args:?}");
    }
}
