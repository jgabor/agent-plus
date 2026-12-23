//! The VM on the owner's second Linux machine, where `--sandbox` runs a
//! command before it tries boat.dev, as Worker in HARNESS.md says. Each call
//! sends [`SCRIPT`] over SSH, and reads what the script says from its stderr.
//! No message here names the machine, because workers quote messages in PRs.

use super::{
    COMMAND_TIMEOUT_OVERRIDE, Commits, Out, READY_TIMEOUT_OVERRIDE, SETUP, checkout, clean,
    command_timeout, lines, override_u64, pass_on, setup_at, xtask,
};
use crate::limit::{self, Deadline};
use crate::{Problem, Verdict, base, group, lock};
use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{self, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The file in the shared `xtask` directory that holds the machine's SSH
/// name. Without it, there is no second machine.
const HOST_FILE: &str = "sandbox-host";
/// What runs on the machine. It says there how to call it, and what it says.
const SCRIPT: &str = include_str!("../../../harness/sandbox/vm.sh");
/// How long the VM may take to start, for a check. It takes about 15 seconds.
const READY_SECONDS: u64 = 2 * 60;
/// How often the script hears that `xtask` still runs. It stops the VM after
/// a minute without a word, and at once when the connection closes.
const ALIVE: Duration = Duration::from_secs(10);
/// How much longer than its command a check's VM may live, once started.
const MARGIN_SECONDS: u64 = 60;
/// How long the script may take to end, once the command has.
const END: Duration = Duration::from_secs(30);
/// Starts each line that a build's VM prints, as [`super::MARK`] does for a
/// line from boat.dev.
const MARK: &str = "vm: ";
/// The step whose exit status is the command's own.
const COMMAND: &str = "the command";
const GATE: &str = "the gate on main";
/// No password prompt, no forwarding of an agent or a port, no connection
/// shared with another `ssh`, and nothing said, because what `ssh` says names
/// the machine. A connection that stops answering is lost in 15 seconds.
const SSH: [&str; 16] = [
    "-q",
    "-a",
    "-x",
    "-T",
    "-S",
    "none",
    "-o",
    "BatchMode=yes",
    "-o",
    "ClearAllForwardings=yes",
    "-o",
    "ConnectTimeout=5",
    "-o",
    "ServerAliveInterval=5",
    "-o",
    "ServerAliveCountMax=3",
];

/// The machine's SSH name, if the owner has given one.
pub(super) fn host(root: &Path) -> Option<String> {
    let path = lock::directory_path(root).ok()?.join(HOST_FILE);
    let name = fs::read_to_string(path).ok()?.trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// Runs `cargo xtask <arguments>` in the VM at `commits`, on the warm disk
/// that `setup`, the blob id of the setup script at `HEAD`, set up. Returns
/// its exit status, which is 1 for one stopped at the timeout, or why the VM
/// gave none.
pub(super) fn check(
    host: &str,
    commits: &Commits,
    setup: Option<&str>,
    arguments: &[&str],
) -> Result<i32, String> {
    let setup = setup.ok_or_else(|| format!("HEAD has no {SETUP}"))?;
    let seconds = command_timeout();
    let ready = override_u64(READY_TIMEOUT_OVERRIDE, READY_SECONDS).max(1);
    let steps = [
        ("the checkout of HEAD", words(&checkout(commits))),
        (COMMAND, words(&xtask(arguments))),
    ];
    let vm = Vm {
        mode: "check",
        setup,
        lifetime: ready.saturating_add(seconds).saturating_add(MARGIN_SECONDS),
        ready,
        seconds,
        to: Out::Own,
    };
    match vm.run(host, &steps) {
        End::Exited { step, code, .. } if step == COMMAND => Ok(code),
        End::Exited { step, code, .. } => Err(format!(
            "{step} in the VM on the second machine ended with exit status {code}"
        )),
        End::OutOfTime => {
            super::say(&format!(
                "`cargo xtask {}` in the VM stopped at the {seconds} second timeout, which {COMMAND_TIMEOUT_OVERRIDE} sets",
                arguments.join(" ")
            ));
            Ok(1)
        }
        End::Refused(why) | End::Lost(why) => Err(why),
    }
}

/// Makes the machine's warm disk again at `commit`, which is `main`, as
/// [`super::build`] makes the warm sandbox, by `deadline`. The disk before it
/// stays until the gate has passed on the new one. There is nothing to build
/// without a machine or a setup script, or when the machine is busy, off,
/// full, or unreachable.
pub fn build(root: &Path, commit: &str, deadline: Deadline) -> Result<Option<Verdict>, Problem> {
    let (Some(host), Some(setup)) = (host(root), setup_at(root, commit)?) else {
        return Ok(None);
    };
    let script = base::git_text(root, &["cat-file", "blob", &setup])?;
    let main = Commits {
        head: commit.to_string(),
        base: commit.to_string(),
    };
    // From a file, as the script says.
    let set_up = format!(
        "printf %s {} > \"$HOME/setup.sh\" && sh \"$HOME/setup.sh\" && rm \"$HOME/setup.sh\"",
        limit::quote(&script)
    );
    let steps = [
        ("the setup", set_up),
        ("the checkout of main", words(&checkout(&main))),
        (GATE, words(&xtask(&["gate"]))),
        ("the cleanup", words(&clean())),
    ];
    let left = deadline.limit(u64::MAX)?;
    let vm = Vm {
        mode: "build",
        setup: &setup,
        lifetime: left,
        ready: left,
        seconds: left,
        to: Out::Marked,
    };
    let stays = "the second machine's warm disk stays as it was, because";
    match vm.run(&host, &steps) {
        End::Exited { warm: true, .. } => {
            super::say("the second machine has a new warm disk");
            Ok(Some(Verdict::Pass))
        }
        End::Exited { step, code, .. } if step == GATE && code != 0 => {
            super::say(&format!("{stays} {GATE} failed there"));
            Ok(Some(Verdict::Fail))
        }
        End::Exited { step, code, .. } => Err(Problem(format!(
            "{stays} {step} there ended with exit status {code}"
        ))),
        End::Refused(why) => {
            super::say(&format!("{stays} {why}"));
            Ok(None)
        }
        End::Lost(why) => Err(Problem(format!("{stays} {why}"))),
        End::OutOfTime => Err(Problem(format!("{stays} it ran into the night's limit"))),
    }
}

/// A run of the script.
struct Vm<'a> {
    mode: &'a str,
    /// The blob id of the setup script that names the warm disk.
    setup: &'a str,
    /// How many seconds the machine lets the VM live.
    lifetime: u64,
    /// How many seconds the VM may take to start.
    ready: u64,
    /// How many seconds the steps get, once it has.
    seconds: u64,
    to: Out,
}

/// How a run of the script ended.
enum End {
    /// The last `step` that started ended with `code`, and the disk is the
    /// `warm` one now.
    Exited {
        step: String,
        code: i32,
        warm: bool,
    },
    /// The machine started nothing.
    Refused(String),
    Lost(String),
    OutOfTime,
}

enum Event {
    /// A line that the script said, without its token.
    Said(String),
    /// Any other line on stderr.
    Printed(String),
    Closed,
}

impl Vm<'_> {
    /// Runs each of `steps`, a name and a line for the guest's shell, until
    /// one fails. However this ends, the script's input ends with it, and the
    /// VM with that.
    fn run(&self, host: &str, steps: &[(&str, String)]) -> End {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_nanos());
        let token = format!("agent-plus-check-{}-{nanos}", process::id());
        let program: Vec<String> = steps
            .iter()
            .map(|(name, line)| format!("echo '{token} step {name}' >&2 && {line}"))
            .collect();
        let lifetime = self.lifetime.to_string();
        let remote = words(&[
            "bash",
            "-c",
            SCRIPT,
            "vm",
            self.mode,
            &token,
            self.setup,
            &lifetime,
            &program.join(" && "),
        ]);
        let mut command = Command::new("ssh");
        command
            .args(SSH)
            .args(["--", host, &remote])
            .stdin(Stdio::piped())
            .stdout(match self.to {
                Out::Own => Stdio::inherit(),
                Out::Stderr | Out::Marked => Stdio::piped(),
            })
            .stderr(Stdio::piped());
        let (mut child, watcher) = match group::start(&mut command) {
            Ok(started) => started,
            Err(e) => return End::Refused(format!("couldn't run `ssh`: {e}")),
        };
        let alive = keep_alive(child.stdin.take().expect("the input is piped"));
        let printed = child.stdout.take().map(|stdout| {
            let to = self.to;
            thread::spawn(move || lines(stdout).for_each(|line| print(&line, to)))
        });
        let stderr = child.stderr.take().expect("stderr is piped");
        let (tx, rx) = mpsc::channel();
        let reader = thread::spawn(move || read(stderr, &token, &tx));
        let end = self.follow(&rx);
        drop(alive);
        watcher.stop();
        let _ = child.wait();
        let _ = reader.join();
        if let Some(printed) = printed {
            let _ = printed.join();
        }
        end
    }

    /// Follows what the script says until it ends, or a limit runs out.
    fn follow(&self, events: &mpsc::Receiver<Event>) -> End {
        let mut limit = Instant::now() + Duration::from_secs(self.ready);
        let (mut started, mut warm) = (false, false);
        let (mut step, mut last) = (String::new(), None);
        let mut code = None;
        loop {
            let left = limit.saturating_duration_since(Instant::now());
            let said = match events.recv_timeout(left) {
                Ok(Event::Said(said)) => said,
                Ok(Event::Printed(line)) => {
                    print(&line, if started { self.to } else { Out::Marked });
                    last = Some(line);
                    continue;
                }
                Ok(Event::Closed) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) if code.is_some() => break,
                Err(RecvTimeoutError::Timeout) if started => return End::OutOfTime,
                Err(RecvTimeoutError::Timeout) => {
                    return End::Lost(format!(
                        "the VM on the second machine didn't start in {} seconds",
                        self.ready
                    ));
                }
            };
            let (word, rest) = said.split_once(' ').unwrap_or((&said, ""));
            match word {
                "refused" => return End::Refused(format!("the second machine is out: {rest}")),
                "started" => {
                    started = true;
                    limit = Instant::now() + Duration::from_secs(self.seconds);
                }
                "step" => step = rest.to_string(),
                "ended" => {
                    code = rest.parse().ok();
                    // A build still shuts the VM down, in the time it has.
                    if self.mode == "check" {
                        limit = Instant::now() + END;
                    }
                }
                "used" => super::say(&used(rest)),
                "warm" => warm = true,
                _ => {}
            }
        }
        match code {
            Some(code) => End::Exited { step, code, warm },
            None if started => End::Lost(
                "the VM on the second machine was lost before its command ended".to_string(),
            ),
            None => End::Lost(match last {
                Some(why) => format!("the VM on the second machine didn't start: {why}"),
                None => "couldn't reach the second machine".to_string(),
            }),
        }
    }
}

/// `words` as one line for a shell.
fn words(words: &[&str]) -> String {
    let quoted: Vec<String> = words.iter().map(|word| limit::quote(word)).collect();
    quoted.join(" ")
}

/// Writes a line to `input` now and then, until the sender it returns is
/// dropped, or nothing reads the input.
fn keep_alive(mut input: ChildStdin) -> Sender<()> {
    let (alive, ended) = mpsc::channel();
    thread::spawn(move || {
        while input.write_all(b"\n").is_ok()
            && ended.recv_timeout(ALIVE) == Err(RecvTimeoutError::Timeout)
        {}
    });
    alive
}

/// Sends each line of `stderr`, told apart by `token`. A line that a program
/// left unended can come before the token.
fn read(stderr: impl Read, token: &str, events: &Sender<Event>) {
    for line in lines(stderr) {
        let (printed, said) = match line.split_once(token) {
            Some((before, said)) => (before, Some(said.trim())),
            None => (line.as_str(), None),
        };
        if said.is_none() || !printed.is_empty() {
            let _ = events.send(Event::Printed(printed.to_string()));
        }
        if let Some(said) = said {
            let _ = events.send(Event::Said(said.to_string()));
        }
    }
    let _ = events.send(Event::Closed);
}

/// Prints a line of the VM's as `to` says, which is stderr for one that isn't
/// marked, because the command's stdout goes to its own.
fn print(line: &str, to: Out) {
    let mark = match to {
        Out::Marked => MARK,
        Out::Own | Out::Stderr => "",
    };
    pass_on(io::stderr().lock(), &format!("{mark}{line}\n"));
}

/// Says what the VM took, from its most memory in bytes and its CPU time in
/// microseconds.
fn used(said: &str) -> String {
    let mut numbers = said.split(' ').map(|word| word.parse().unwrap_or(0));
    let mut next = || numbers.next().unwrap_or(0u64);
    let (memory, cpu) = (next() >> 20, next() / 60_000_000);
    format!("the VM took at most {memory} MiB of memory, and {cpu} minutes of CPU time")
}
