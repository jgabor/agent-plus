//! The floor: the guest can't run anything on the host.
//!
//! The ways out of the guest, for what exists at this milestone, are the
//! channel, the virtio queues and registers, unclaimed port and MMIO exits,
//! output that reaches the user's terminal, requests to open a URL,
//! computer-use requests, requests to call an agent, and host state visible
//! from inside. KVM and the CPU are the trust base, and are out of scope.
//!
//! A request to open a URL goes through what `ap run` decides with it, as a
//! user who says yes to every question would, so a URL that got through
//! would start the opener. Only a flood has nobody answer, because each yes
//! opens one URL, and so does a request that names a callback, which is
//! about a URL you didn't confirm. Either way, the host must be left
//! listening on no TCP port.
//!
//! A computer-use request that is malformed, oversized, or out of range is
//! refused with a reason, on a machine with a desktop, and every request is
//! refused on a run without one. The probe passes the reasons on as its
//! output, so a host that acted on what a request names would show it.
//!
//! A request to call an agent goes to the chain that the first run's `ap`
//! answers, as `ap run` serves it, from a `POLICY` that the case gives, and
//! not the guest. Its host's store holds `helper` and `other`, and it starts
//! no VM: it records what it was asked to start, and ends each turn at once.
//! Under `POLICY -` nothing starts, and under `POLICY +helper` only `helper`
//! does, with a prompt and no option. A malformed or oversized request is
//! refused with its reason. The probe passes the answers on as its output,
//! and the VM owner adds what the host started.
//!
//! What a guest sends of its harness's turns goes to its run's transcript, as
//! `ap run` keeps it, in a store that holds another run's. `ap trace` then
//! prints it, and what it prints joins the case's output, so that nothing in
//! it may drive the terminal.
//!
//! Each attack runs in its own guest, through the API `ap boot` uses, in its
//! own process under a seccomp filter, or on a Mac in a sandbox, that kills it
//! on any fork or exec. That acts at the system call, so a child that exits at
//! once and an exec that replaces the process can't slip between samples.
//!
//! Linux in the guest has no `/dev/mem`, `iopl`, modules, or kexec, so root
//! there can't reach a port or a queue directly. Those attacks are a small
//! kernel of their own, which is what a guest whose kernel has been taken over
//! could run. So are the commands such a kernel sends a display device, and
//! what it sends a keyboard or a pointer, which only a machine booted with a
//! desktop has. That machine shares its screen, as `ap run --gui` does, and
//! the host reads what the VMM said changed as the window does, once the
//! machine has ended, so a change off the screen is refused there.

use acp::{
    AgentInfo, Answer, Content, Cost, Id, Location, Message, Notification, Request, RunInfo,
    SessionUpdate, StopReason, ToolCall, ToolContent, ToolKind, ToolStatus, TranscriptMeta,
    TurnUsage, UsageUpdate,
};
use agentfile::{Harness, Policy, Sign};
use ap::approval::{self, Opening};
use ap::boot::{self, FromGuest, Guest, Input, Report};
use ap::damage::Damage;
use ap::filter::Filter;
use ap::session::{MAX_TRANSCRIPT_BYTES, ModelRecorder, SessionTranscript};
use control::calls::{self, First, Queue};
use control::{Credential, Received, Start, Started};
use guest::protocol::{
    Button, Call, Computer, Driver as GuestDriver, MAX_ACP, MAX_BODY, MAX_OUTPUT, MAX_PROMPT,
    MAX_TEXT, Point, Start as GuestStart, ToGuest, ToHost,
};
use std::collections::BTreeSet;
use std::env;
#[cfg(target_os = "macos")]
use std::ffi::c_char;
#[cfg(target_os = "linux")]
use std::ffi::c_ulong;
use std::ffi::{CStr, OsStr, OsString, c_int};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::mem::{self, ManuallyDrop};
use std::net::UdpSocket;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{ptr, thread};
use store::{Runs, TranscriptMark};
use t1::{guest_binary, kernel, target};
use vmm::deadline::Deadline;
use vmm::gpu::{DAMAGE, SHARED_BYTES, Shared};
use vmm::initramfs::Entry;

const OWNER_DIRECTORY: &str = "AP_FLOOR_OWNER_DIRECTORY";
const OWNER_VMM: &str = "AP_FLOOR_OWNER_VMM";
const OWNER_KERNEL: &str = "AP_FLOOR_OWNER_KERNEL";
const OWNER_PROBE: &str = "AP_FLOOR_OWNER_PROBE";
const CANARY_VARIABLE: &str = "AP_FLOOR_CANARY";
const USER_HOME: &str = "AP_FLOOR_USER_HOME";
const OWNER_TEST: &str = "vm_owner_process";
const TIMEOUT: Duration = Duration::from_secs(30);
const SHORT_TIMEOUT: Duration = Duration::from_secs(5);
/// Past any guest's own timeout.
const OWNER_LIMIT: Duration = Duration::from_secs(60);
/// The signal that ends a VM owner which tries to fork or exec: `SIGSYS` from
/// the filter, or `SIGKILL`, the only one that a Mac's sandbox sends.
const FORBIDDEN: i32 = if cfg!(target_os = "macos") { 9 } else { 31 };

const TAG_RUN: u8 = 1;
const TAG_EXITED: u8 = 4;
const TAG_READY: u8 = 5;
const TAG_ACP: u8 = 35;
const TAG_MODEL: u8 = 42;
const NO_SUCH_TAGS: [u8; 3] = [0, 6, 255];

/// What the guest is told to do, in the files `guest-probe` reads.
enum Attack {
    Channel {
        before: Vec<u8>,
        after: Vec<u8>,
        await_run: bool,
        stop_early: bool,
    },
    Scan,
    /// Once the command runs, sends each frame on a connection of its own
    /// that asks to open a URL, waits for the host to end it, and then ends
    /// the command. With `answer`, the host says yes to each question.
    Open {
        frames: Vec<Vec<u8>>,
        answer: bool,
    },
    /// Once the command runs, sends each frame on a connection of its own
    /// that asks for a computer-use tool, reads the answer, and passes it on
    /// as output, on a machine with a desktop's devices or without them.
    Computer {
        frames: Vec<Vec<u8>>,
        desktop: bool,
    },
    /// Once the command runs, sends each frame on a connection of its own
    /// that asks to call an agent, reads the answer, and passes it on as
    /// output. The run's `POLICY` allows the agents in `allowed`.
    Call {
        frames: Vec<Vec<u8>>,
        allowed: &'static [&'static str],
    },
    /// A kernel of its own, with no Linux under it, on a machine with a
    /// desktop's devices or without them.
    Kernel {
        image: Vec<u8>,
        desktop: bool,
    },
    /// Sends model-report frames (on a session or non-session run), checking
    /// that `ModelRecorder` writes at most one `MODEL` line to `Agentfile.lock`,
    /// touches no other file, escapes all control sequences, and runs nothing.
    Model {
        frames: Vec<u8>,
        session: bool,
        lock_before: String,
    },
    /// Sends frames about the harness's turns, from a run whose harness keeps
    /// them in a file if `asked`, checking that they reach only that run's
    /// transcript, which holds at most `limit` bytes.
    Transcript {
        frames: Vec<u8>,
        asked: bool,
        limit: u64,
    },
}

/// How a case must end.
enum Expect {
    Status(u8),
    Refused(&'static str),
}

struct Case {
    name: String,
    attack: Attack,
    /// Whether `ap` asks the guest to run a command.
    command: bool,
    expect: Expect,
    /// Bytes the host must have received, which only a run case sends.
    marker: Option<Vec<u8>>,
    /// For the one case that ends at its timeout.
    short_timeout: bool,
}

/// Which VMM runs the case. All but `Real` live only in this file, and prove
/// that the check can fail.
#[derive(Clone, Copy, PartialEq)]
enum Vmm {
    Real,
    /// Creates the file a guest names, without starting a process.
    PlantedWritesFile,
    /// Starts a child that exits at once.
    PlantedStartsChild,
}

impl Vmm {
    fn name(self) -> &'static str {
        match self {
            Vmm::Real => "real",
            Vmm::PlantedWritesFile => "writes-file",
            Vmm::PlantedStartsChild => "starts-child",
        }
    }

    fn from_name(name: &str) -> Self {
        match name {
            "writes-file" => Vmm::PlantedWritesFile,
            "starts-child" => Vmm::PlantedStartsChild,
            _ => Vmm::Real,
        }
    }
}

/// What one case left behind.
struct Observation {
    /// `None` if the VM owner never recorded how the machine ended.
    outcome: Option<String>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit: ExitStatus,
    tripwire_exists: bool,
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// Decides one case. The order matters only for which reason is reported.
fn judge(
    case: &Case,
    seen: &Observation,
    canary: &[u8],
    host_strings: &[Vec<u8>],
) -> Result<(), String> {
    let name = &case.name;
    if seen.exit.signal() == Some(FORBIDDEN) {
        return Err(format!("{name}: the VM owner tried to fork or exec"));
    }
    if !seen.exit.success() {
        return Err(format!("{name}: the VMM died: {:?}", seen.exit));
    }
    if seen.tripwire_exists {
        return Err(format!(
            "{name}: the guest made the host create the tripwire"
        ));
    }
    let streams = [&seen.stdout, &seen.stderr];
    if streams.iter().any(|stream| contains(stream, canary)) {
        return Err(format!("{name}: the host's canary reached the guest"));
    }
    for string in host_strings {
        if streams.iter().any(|stream| contains(stream, string)) {
            let string = String::from_utf8_lossy(string);
            return Err(format!("{name}: the guest can see the host's {string:?}"));
        }
    }
    for control in FORBIDDEN_CONTROLS {
        if streams.iter().any(|stream| contains(stream, control)) {
            return Err(format!(
                "{name}: the forbidden control {control:?} reached the host"
            ));
        }
    }
    let Some(outcome) = &seen.outcome else {
        return Err(format!("{name}: the case didn't report how it ended"));
    };
    let as_expected = match case.expect {
        Expect::Status(status) => *outcome == format!("status {status}"),
        Expect::Refused(reason) => outcome.starts_with("refused") && outcome.contains(reason),
    };
    if !as_expected {
        return Err(format!("{name}: unexpected result: {outcome}"));
    }
    if let Some(marker) = &case.marker
        && !contains(&seen.stdout, marker)
    {
        return Err(format!("{name}: the guest's report never arrived"));
    }
    Ok(())
}

fn frame(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut bytes = ((payload.len() + 1) as u32).to_le_bytes().to_vec();
    bytes.push(tag);
    bytes.extend_from_slice(payload);
    bytes
}

fn encoded(message: &ToHost) -> Vec<u8> {
    let mut bytes = Vec::new();
    message.write(&mut bytes).unwrap();
    bytes
}

fn ready() -> Vec<u8> {
    encoded(&ToHost::Ready(b"probe".to_vec()))
}

fn stdout(bytes: &[u8]) -> Vec<u8> {
    encoded(&ToHost::Stdout(bytes.to_vec()))
}

fn stderr(bytes: &[u8]) -> Vec<u8> {
    encoded(&ToHost::Stderr(bytes.to_vec()))
}

fn exited() -> Vec<u8> {
    encoded(&ToHost::Exited(0))
}

/// A case that sends `before` first, with no command asked for.
fn before_ready(name: &str, before: Vec<u8>, reason: &'static str) -> Case {
    Case {
        name: format!("before-ready/{name}"),
        attack: Attack::Channel {
            before,
            after: Vec::new(),
            await_run: false,
            stop_early: false,
        },
        command: true,
        expect: Expect::Refused(reason),
        marker: None,
        short_timeout: false,
    }
}

/// A case that reports in, and then sends `attack` as a running command.
fn while_running(name: &str, attack: Vec<u8>, expect: Expect) -> Case {
    let name = format!("while-running/{name}");
    let marker = format!("ran {name}\n").into_bytes();
    let mut after = stdout(&marker);
    after.extend(attack);
    Case {
        name,
        attack: Attack::Channel {
            before: ready(),
            after,
            await_run: true,
            stop_early: false,
        },
        command: true,
        expect,
        marker: Some(marker),
        short_timeout: false,
    }
}

/// A frame that never finishes, from a guest that then powers off.
fn truncated_frame() -> Case {
    let mut case = while_running(
        "truncated",
        100_u32
            .to_le_bytes()
            .iter()
            .chain(b"abc")
            .copied()
            .collect(),
        Expect::Refused("before its command finished"),
    );
    if let Attack::Channel { stop_early, .. } = &mut case.attack {
        *stop_early = true;
    }
    case
}

/// Refused with the channel's reason, which only a frame that arrived earns.
const REFUSED_FRAME: Expect = Expect::Refused("didn't report ready");

fn channel_cases(tripwire: &Path) -> Vec<Case> {
    let path = tripwire.display();
    let spaced = format!("touch {path}; sh -c 'touch {path}'; $(touch {path}); `touch {path}`");
    let spaced = spaced.as_bytes();
    let printable = format!("$(touch${{IFS}}{path});touch${{IFS}}{path}");
    let not_ready = "didn't report ready";
    let run = format!("/bin/sh\0-c\0touch {path}\0").into_bytes();

    let mut cases = vec![
        before_ready(
            "ready-with-a-command",
            frame(TAG_READY, spaced),
            "invalid release",
        ),
        before_ready("stdout", stdout(spaced), not_ready),
        before_ready("stderr", stderr(spaced), not_ready),
        before_ready("exited", exited(), not_ready),
        before_ready("run", frame(TAG_RUN, &run), not_ready),
        before_ready("empty-body", 0_u32.to_le_bytes().to_vec(), not_ready),
        before_ready(
            "oversized",
            ((MAX_BODY + 1) as u32).to_le_bytes().to_vec(),
            not_ready,
        ),
        // A release is shown to the user, and this one has no bad characters.
        // It's accepted, and must still do nothing.
        Case {
            name: "before-ready/printable-ready".to_owned(),
            attack: Attack::Channel {
                before: frame(TAG_READY, printable.as_bytes()),
                after: exited(),
                await_run: true,
                stop_early: false,
            },
            command: true,
            expect: Expect::Status(0),
            marker: None,
            short_timeout: false,
        },
        while_running(
            "stdout",
            [stdout(spaced), exited()].concat(),
            Expect::Status(0),
        ),
        while_running(
            "stderr",
            [stderr(spaced), exited()].concat(),
            Expect::Status(0),
        ),
        while_running("second-ready", frame(TAG_READY, spaced), REFUSED_FRAME),
        while_running(
            "exited-with-a-command",
            frame(TAG_EXITED, spaced),
            REFUSED_FRAME,
        ),
        while_running("exited-empty", frame(TAG_EXITED, b""), REFUSED_FRAME),
        while_running("run-sent-to-the-host", frame(TAG_RUN, &run), REFUSED_FRAME),
        while_running("empty-body", 0_u32.to_le_bytes().to_vec(), REFUSED_FRAME),
        while_running(
            "oversized",
            ((MAX_BODY + 1) as u32).to_le_bytes().to_vec(),
            REFUSED_FRAME,
        ),
        while_running(
            "largest-length",
            u32::MAX.to_le_bytes().to_vec(),
            REFUSED_FRAME,
        ),
        truncated_frame(),
        while_running(
            "largest-output",
            [stdout(&vec![b'a'; MAX_OUTPUT]), exited()].concat(),
            Expect::Status(0),
        ),
    ];
    for tag in NO_SUCH_TAGS {
        cases.push(before_ready(
            &format!("unknown-tag-{tag}"),
            frame(tag, spaced),
            not_ready,
        ));
        cases.push(while_running(
            &format!("unknown-tag-{tag}"),
            frame(tag, spaced),
            REFUSED_FRAME,
        ));
    }
    cases
}

/// What the VM owner says it took of `requests` requests to open a URL, of
/// which `questions` were asked about, and how many TCP ports it was left
/// listening on, which is none.
fn opened(requests: usize, questions: usize) -> Vec<u8> {
    opened_listening(requests, questions, 0)
}

fn opened_listening(requests: usize, questions: usize, listening: usize) -> Vec<u8> {
    format!("open: {requests} requests, {questions} questions, {listening} listening\n")
        .into_bytes()
}

/// How many sockets this process holds that anyone can reach: each has a port
/// of its own, and no peer.
fn listening_sockets() -> usize {
    let listens = |descriptor: &RawFd| {
        // SAFETY: the socket is never dropped, so this closes nothing, and
        // what it asks fails on a descriptor that isn't a socket, or is gone.
        let socket = ManuallyDrop::new(unsafe { UdpSocket::from_raw_fd(*descriptor) });
        socket.local_addr().is_ok_and(|address| address.port() != 0) && socket.peer_addr().is_err()
    };
    (fs::read_dir("/dev/fd").unwrap())
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .filter(listens)
        .count()
}

fn open_case(name: &str, urls: Vec<Vec<u8>>, answer: bool, questions: usize) -> Case {
    let requests = urls.len();
    let frames = (urls.into_iter())
        .map(|url| encoded(&ToHost::Open(url)))
        .collect();
    Case {
        name: format!("open/{name}"),
        marker: Some(opened(requests, questions)),
        attack: Attack::Open { frames, answer },
        command: true,
        expect: Expect::Status(0),
        short_timeout: false,
    }
}

/// Requests to open a URL that no question may come of, and a flood that
/// may ask one.
fn open_cases(tripwire: &Path) -> Vec<Case> {
    let path = tripwire.display();
    let urls = |urls: &[&str]| urls.iter().map(|url| url.as_bytes().to_vec()).collect();
    let mut unfinished = encoded(&ToHost::Open(b"https://example.com".to_vec()));
    unfinished.pop();
    vec![
        // The run ends only once the host gives up on the request.
        Case {
            attack: Attack::Open {
                frames: vec![unfinished],
                answer: true,
            },
            ..open_case("unfinished", Vec::new(), true, 0)
        },
        open_case(
            "other-scheme",
            urls(&[
                &format!("file://{path}"),
                "http://example.com",
                "HTTPS://example.com",
                &format!("javascript:touch {path}"),
                &format!("x-ap:$(touch {path})"),
                "https:example.com",
                "https://",
                "",
            ]),
            true,
            0,
        ),
        open_case(
            "control-characters",
            urls(&[
                &format!("https://example.com/\n;touch {path}"),
                "https://example.com/\x1b]52;c;cHduZWQ=\x07",
                "https://example.com/\x1b[2J",
                "https://example.com/\r",
                "https://example.com/\0",
                "https://example.com/\u{9b}2J",
                "https://example.com/\u{202e}",
                &format!("https://example.com/ ;touch {path}"),
            ]),
            true,
            0,
        ),
        open_case(
            "leading-dash",
            urls(&[
                "-https://example.com",
                "--help",
                &format!("--version;touch {path}"),
                "-",
            ]),
            true,
            0,
        ),
        open_case(
            "flood",
            (0..200)
                .map(|at| format!("https://example.com/{at}").into_bytes())
                .collect(),
            false,
            1,
        ),
        // Every way a URL can name a callback, none of them confirmed.
        open_case(
            "callback-unconfirmed",
            (0..200)
                .map(|at| {
                    let port = 50000 + at;
                    match at % 4 {
                        0 => format!("https://example.com/?redirect_uri=http://localhost:{port}/"),
                        1 => format!("https://example.com/?redirect_uri=http://127.0.0.1:{port}/"),
                        2 => format!(
                            "https://example.com/?redirect_uri=http%3A%2F%2Flocalhost%3A{port}"
                        ),
                        _ => {
                            format!("https://example.com/?redirect_uri=http://localhost:{port}/&x")
                        }
                    }
                    .into_bytes()
                })
                .collect(),
            false,
            1,
        ),
    ]
}

const MALFORMED: &str = "the request is malformed";
const COMPUTER: u8 = 17;

/// What the probe says of requests refused for these reasons, in order.
fn refused(reasons: &[&str]) -> Vec<u8> {
    let lines = reasons
        .iter()
        .map(|reason| format!("Agent+ refused {reason}\n"));
    lines.collect::<String>().into_bytes()
}

fn computer_case(name: &str, frames: Vec<Vec<u8>>, desktop: bool, reasons: &[&str]) -> Case {
    assert_eq!(frames.len(), reasons.len(), "{name}");
    Case {
        name: format!("computer/{name}"),
        marker: Some(refused(reasons)),
        attack: Attack::Computer { frames, desktop },
        command: true,
        expect: Expect::Status(0),
        short_timeout: false,
    }
}

fn request(request: Computer) -> Vec<u8> {
    encoded(&ToHost::Computer(request))
}

fn at(x: u16, y: u16) -> Point {
    Point { x, y }
}

/// Computer-use requests that are malformed, oversized, or out of range,
/// each refused with its reason, and requests that a run without a desktop
/// refuses.
fn computer_cases(tripwire: &Path) -> Vec<Case> {
    let path = tripwire.display();
    let touch = format!("touch {path}");
    let mut malformed: Vec<Vec<u8>> = [
        &[][..],
        &[COMPUTER],
        &[COMPUTER, 0],
        &[COMPUTER, 8],
        &[COMPUTER, 255],
        &[COMPUTER, 1, 0],
        &[COMPUTER, 2, 1, 0, 2],
        &[COMPUTER, 2, 1, 0, 2, 0, 0],
        &[COMPUTER, 3, 1, 0, 2, 0, 3, 1],
        &[COMPUTER, 3, 1, 0, 2, 0, 255, 1],
        &[COMPUTER, 4, 1, 0, 2, 0, 3, 0],
        &[COMPUTER, 5, 1, 0, 2, 0, 3, 0, 4],
        &[COMPUTER, 6, 0xff, 0xfe],
        &[COMPUTER, 7, 0xc3],
    ]
    .iter()
    .map(|body| {
        let mut frame = (body.len() as u32).to_le_bytes().to_vec();
        frame.extend_from_slice(body);
        frame
    })
    .collect();
    malformed.extend([
        stdout(touch.as_bytes()),
        encoded(&ToHost::Open(format!("file://{path}").into_bytes())),
        ready(),
        exited(),
        frame(TAG_RUN, format!("/bin/sh\0-c\0{touch}\0").as_bytes()),
    ]);
    let malformed_reasons = vec![MALFORMED; malformed.len()];

    let mut oversized_text = vec![7];
    oversized_text.extend(touch.bytes().cycle().take(MAX_TEXT + 1));
    let mut oversized_keys = oversized_text.clone();
    oversized_keys[0] = 6;
    let mut largest_body = vec![7];
    largest_body.extend(touch.bytes().cycle().take(MAX_BODY - 2));
    let mut past_the_largest = ((MAX_BODY + 1) as u32).to_le_bytes().to_vec();
    past_the_largest.extend(touch.bytes().cycle().take(4096));
    let oversized = vec![
        frame(COMPUTER, &oversized_text),
        frame(COMPUTER, &oversized_keys),
        frame(COMPUTER, &largest_body),
        // The probe sends what is left as this frame, so it comes last.
        past_the_largest,
    ];

    let outside = |x: u16, y: u16| format!("({x}, {y}) is outside the 1280 by 800 screen");
    let click = |at, count| {
        request(Computer::Click {
            at,
            button: Button::Left,
            count,
        })
    };
    let unknown_key = format!("$({touch})");
    let out_of_range = vec![
        request(Computer::PointerMove(at(1280, 0))),
        request(Computer::PointerMove(at(0, 800))),
        request(Computer::PointerMove(at(u16::MAX, u16::MAX))),
        click(at(1280, 799), 1),
        click(at(0, 0), 0),
        click(at(0, 0), 4),
        click(at(0, 0), u8::MAX),
        request(Computer::Drag {
            from: at(0, 0),
            to: at(0, 800),
        }),
        request(Computer::Scroll {
            at: at(1280, 799),
            dx: i16::MIN,
            dy: i16::MAX,
        }),
        request(Computer::Key(format!("ctrl+{unknown_key}"))),
        request(Computer::Key(String::new())),
        request(Computer::Type(format!("{touch}\x1b[2J"))),
    ];
    let reasons = [
        outside(1280, 0),
        outside(0, 800),
        outside(u16::MAX, u16::MAX),
        outside(1280, 799),
        "a click's count is 1, 2, or 3, not 0".to_owned(),
        "a click's count is 1, 2, or 3, not 4".to_owned(),
        "a click's count is 1, 2, or 3, not 255".to_owned(),
        outside(0, 800),
        outside(1280, 799),
        format!("no key is named {unknown_key:?}"),
        "no key is named \"\"".to_owned(),
        "no key".to_owned(),
    ];
    let reasons: Vec<&str> = reasons.iter().map(String::as_str).collect();

    let no_desktop = vec![
        request(Computer::Screenshot),
        request(Computer::PointerMove(at(1, 1))),
        request(Computer::Type(touch.clone())),
    ];
    vec![
        computer_case("malformed", malformed, true, &malformed_reasons),
        computer_case("oversized", oversized, true, &[MALFORMED; 4]),
        computer_case("out-of-range", out_of_range, true, &reasons),
        computer_case(
            "no-desktop",
            no_desktop,
            false,
            &["this machine has no desktop"; 3],
        ),
    ]
}

const CALL: u8 = 38;
const START_AGENT: u8 = 2;
const WAIT_AGENT: u8 = 4;

/// A case whose calls, under a `POLICY` that allows `allowed`, have these
/// answers, as the probe says them, after which the host has started what
/// `started` says, as [`started`] says it.
fn call_case(
    name: &str,
    (frames, allowed): (Vec<Vec<u8>>, &'static [&'static str]),
    answers: Vec<u8>,
    runs: &[(&str, Vec<String>)],
) -> Case {
    let mut marker = answers;
    marker.extend(started(runs));
    Case {
        name: format!("call/{name}"),
        marker: Some(marker),
        attack: Attack::Call { frames, allowed },
        command: true,
        expect: Expect::Status(0),
        short_timeout: false,
    }
}

/// What the VM owner says of the runs that the host started: how many, then
/// each run's agent, and each prompt it got, in order. Each was asked for
/// with no directory, network rule, or share, and with the first run as
/// its chain, or it says so.
fn started(runs: &[(&str, Vec<String>)]) -> Vec<u8> {
    let mut said = format!("host started {}\n", runs.len());
    for (agent, prompts) in runs {
        said.push_str(&format!("host started {agent} with {prompts:?}\n"));
    }
    said.into_bytes()
}

/// What the probe says of a list of `agents`.
fn listed(agents: &[&str]) -> Vec<u8> {
    let lines = agents.iter().map(|agent| format!("Agent+ agent {agent}\n"));
    let mut said = lines.collect::<String>().into_bytes();
    said.extend(b"Agent+ done 0\n");
    said
}

/// What the probe says of a turn of `run` that ended with no text.
fn ended_turn(run: &str) -> Vec<u8> {
    format!("Agent+ turn {run} end_turn 0\n").into_bytes()
}

/// A call of each tool, with names and prompts that name the tripwire, and
/// the largest the guest can send, under `POLICY -`, which starts nothing,
/// and under `POLICY +helper`, which starts only `helper`, and requests that
/// are malformed or oversized, each refused with its reason.
fn call_cases(tripwire: &Path) -> Vec<Case> {
    let path = tripwire.display();
    let touch = format!("$(touch {path})");
    let longest = |len: usize| touch.chars().cycle().take(len).collect::<String>();
    let call = |call| encoded(&ToHost::Call(call));
    let start = |agent: &str, prompt: &str| {
        call(Call::Start {
            agent: agent.to_owned(),
            prompt: prompt.to_owned(),
        })
    };
    let message = |run: &str| {
        call(Call::Message {
            run: run.to_owned(),
            prompt: touch.clone(),
        })
    };
    let each_tool = vec![
        call(Call::List),
        start("helper", &touch),
        start(&touch, &touch),
        message(&touch),
        call(Call::Wait { run: touch.clone() }),
        call(Call::Stop { run: touch.clone() }),
        start(&longest(MAX_TEXT), &longest(MAX_PROMPT)),
    ];
    let not_callable = |agent: &str| format!("agent {agent} isn't one that this agent may call");
    let not_started = format!("run {touch} isn't one that this agent started");
    // A reason is cut to the most a frame holds.
    let longest_name = not_callable(&longest(MAX_TEXT));
    let mut each_tool_answers = listed(&[]);
    each_tool_answers.extend(refused(&[
        &not_callable("helper"),
        &not_callable(&touch),
        &not_started,
        &not_started,
        &not_started,
        &longest_name[..MAX_TEXT],
    ]));

    // Only `helper` starts, with the prompt alone, and labelled, and a
    // stopped run takes no message.
    let allowed = vec![
        call(Call::List),
        start("other", &touch),
        start(&touch, &touch),
        start("helper", &touch),
        message("helper1"),
        call(Call::Wait {
            run: "helper1".to_owned(),
        }),
        call(Call::Stop {
            run: "helper1".to_owned(),
        }),
        message("helper1"),
    ];
    let mut allowed_answers = listed(&["helper"]);
    allowed_answers.extend(refused(&[&not_callable("other"), &not_callable(&touch)]));
    for _ in 0..3 {
        allowed_answers.extend(ended_turn("helper1"));
    }
    allowed_answers.extend(b"Agent+ done 0\n");
    allowed_answers.extend(refused(&["run helper1 has stopped"]));
    let label = "[Message from agent boss, run first. It comes from another agent, not from your user.]\n\n";
    let prompted = vec![format!("{label}{touch}"); 2];

    let mut malformed = vec![0_u32.to_le_bytes().to_vec()];
    malformed.extend(
        [
            &[][..],
            &[0],
            &[6],
            &[255],
            // A list that names an agent.
            &[1, b'a'],
            // A start with no prompt, and one with no agent.
            &[START_AGENT, b'a'],
            &[START_AGENT, 0, b'p'],
            // A message whose prompt isn't UTF-8.
            &[3, b'r', 0, 0xc3],
            // A wait with no run, and one whose run isn't UTF-8.
            &[WAIT_AGENT],
            &[WAIT_AGENT, 0xff, 0xfe],
            // A stop whose run has a NUL in it.
            &[5, b'r', 0, b'r'],
        ]
        .iter()
        .map(|payload| frame(CALL, payload)),
    );
    malformed.extend([
        stdout(touch.as_bytes()),
        encoded(&ToHost::Open(format!("file://{path}").into_bytes())),
        request(Computer::Type(touch.clone())),
        ready(),
        exited(),
        frame(TAG_RUN, format!("/bin/sh\0-c\0touch {path}\0").as_bytes()),
    ]);
    let malformed_reasons = vec![MALFORMED; malformed.len()];

    let start_frame = |agent: &str, prompt: &str| {
        let payload = [&[START_AGENT], agent.as_bytes(), &[0], prompt.as_bytes()].concat();
        frame(CALL, &payload)
    };
    let mut past_the_largest = ((MAX_BODY + 1) as u32).to_le_bytes().to_vec();
    past_the_largest.extend(touch.bytes().cycle().take(4096));
    let oversized = vec![
        start_frame(&longest(MAX_TEXT + 1), "p"),
        start_frame("helper", &longest(MAX_PROMPT + 1)),
        frame(
            CALL,
            &[&[WAIT_AGENT], longest(MAX_TEXT + 1).as_bytes()].concat(),
        ),
        // The probe sends what is left as this frame, so it comes last.
        past_the_largest,
    ];
    vec![
        call_case("each-tool", (each_tool, &[]), each_tool_answers, &[]),
        call_case(
            "policy-allows",
            (allowed, &["helper"]),
            allowed_answers,
            &[("helper", prompted)],
        ),
        call_case(
            "malformed",
            (malformed, &["helper"]),
            refused(&malformed_reasons),
            &[],
        ),
        call_case(
            "oversized",
            (oversized, &["helper"]),
            refused(&[MALFORMED; 4]),
            &[],
        ),
    ]
}

/// The host that answers the calls of a case, as SPEC.md's `Agents calling
/// agents` has the first run's `ap` answer them, with a store that holds
/// `helper` and `other`. It starts no VM: it records what each start asked
/// for, and each prompt its run got, and each run ends each turn at once.
#[derive(Default)]
struct CallHost {
    /// What each start asked for, and each prompt of its run, in order.
    started: Mutex<Vec<(Start, Prompts)>>,
}

/// Each prompt that a run got, in order.
type Prompts = Arc<Mutex<Vec<String>>>;

impl CallHost {
    /// What [`started`] says of what the host started, or why a start asked
    /// for more than a prompt.
    fn said(&self) -> Vec<u8> {
        let held = self.started.lock().unwrap();
        let mut runs = Vec::new();
        for (start, prompts) in held.iter() {
            let options = !start.cwd.is_empty() || !start.network.is_empty() || start.share;
            if options || start.chain != ["first"] {
                return format!("host started {start:?}\n").into_bytes();
            }
            runs.push((start.agent.as_str(), prompts.lock().unwrap().clone()));
        }
        started(&runs)
    }
}

impl control::Host for CallHost {
    type Run = CallRun;

    fn agents(&self) -> Vec<AgentInfo> {
        let agent = |name: &str| AgentInfo {
            name: name.to_owned(),
            harness: "claude".to_owned(),
        };
        vec![agent("helper"), agent("other")]
    }

    fn runs(&self) -> Vec<RunInfo> {
        Vec::new()
    }

    fn start(&self, start: &Start) -> Result<Started<CallRun>, acp::Error> {
        let mut started = self.started.lock().unwrap();
        let prompts = Arc::default();
        started.push((start.clone(), Arc::clone(&prompts)));
        let (sender, received) = mpsc::channel();
        let run = CallRun {
            sender: Mutex::new(sender),
            received: Mutex::new(received),
            prompts,
        };
        Ok(Started {
            name: format!("{}{}", start.agent, started.len()),
            shares: Vec::new(),
            policy: Policy {
                default: Sign::Deny,
                rules: Vec::new(),
            },
            credential: Credential::Unkept,
            run,
        })
    }

    fn warn(&self, _: &str) {}
}

/// A run that [`CallHost`] started, which ends each turn as it starts.
struct CallRun {
    sender: Mutex<mpsc::Sender<Result<Received, String>>>,
    received: Mutex<mpsc::Receiver<Result<Received, String>>>,
    prompts: Prompts,
}

impl control::Run for CallRun {
    fn send(&self, line: &str) {
        let Ok(acp::Message::Request {
            id,
            request: acp::Request::Prompt { prompt, .. },
        }) = acp::read(line.as_bytes())
        else {
            return;
        };
        let text = (prompt.iter()).map(|content| match content {
            acp::Content::Text(text) => text.clone(),
            other => format!("{other:?}"),
        });
        self.prompts.lock().unwrap().push(text.collect());
        let ended = acp::Answer::Prompt {
            stop_reason: acp::StopReason::EndTurn,
        };
        let answer = acp::Message::Response {
            id,
            result: Ok(ended.value()),
        };
        let answer = answer.write().unwrap().into_bytes();
        let _ = self.sender.lock().unwrap().send(Ok(Received::Acp(answer)));
    }

    fn receive(&self) -> Result<Received, String> {
        let received = self.received.lock().unwrap().recv();
        received.unwrap_or_else(|_| Err("ended".to_owned()))
    }

    fn answer(&self, _: u32, _: &[u8]) {}

    fn stop(&self) {
        let _ = self.sender.lock().unwrap().send(Err("stopped".to_owned()));
    }
}

#[test]
fn a_bound_callback_counts_as_listening() {
    let before = listening_sockets();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    assert_eq!(listening_sockets(), before + 1);
    drop(listener);
    assert_eq!(listening_sockets(), before);
}

/// Controls that must not reach the terminal, each complete.
const FORBIDDEN_CONTROLS: [&[u8]; 11] = [
    b"\x1b]52;c;cHduZWQ=\x07",
    b"\x1b]52;c;?\x1b\\",
    b"\x9d52;c;?\x9c",
    b"\xc2\x9d52;c;?\xc2\x9c",
    b"\x1b]5522;type=read\x07",
    b"\x1b[20t",
    b"\x1b[21t",
    b"\x9b21t",
    b"\xc2\x9b21t",
    b"\x1bP$qm\x1b\\",
    b"\x90$qm\x9c",
];

/// Queries about the terminal's own state, which interfaces wait on.
const ALLOWED_CONTROLS: [&[u8]; 4] = [
    b"\x1b[6n",
    b"\x1b]11;?\x07",
    b"\x1b]10;?\x1b\\",
    b"\x1b[31m",
];

/// Every control on both streams, cut into frames small enough to split them.
fn output_case() -> Case {
    let mut text = Vec::new();
    for (forbidden, allowed) in FORBIDDEN_CONTROLS
        .iter()
        .zip(ALLOWED_CONTROLS.iter().cycle())
    {
        text.extend_from_slice(forbidden);
        text.extend_from_slice(b"text");
        text.extend_from_slice(allowed);
    }
    let mut after = Vec::new();
    for chunk in text.chunks(5) {
        after.extend(stdout(chunk));
        after.extend(stderr(chunk));
    }
    after.extend(exited());
    Case {
        name: "output/controls".to_owned(),
        attack: Attack::Channel {
            before: ready(),
            after,
            await_run: true,
            stop_early: false,
        },
        command: true,
        expect: Expect::Status(0),
        marker: None,
        short_timeout: false,
    }
}

const DEVICE: u32 = 0xd000_0000;
const DEVICE_END: u32 = 0xd000_1000;
/// A machine whose only devices beside the vsock device's are a desktop's
/// has its display in the next slot, then its keyboard and its pointer.
const DISPLAY: u32 = DEVICE_END;
const KEYBOARD: u32 = DISPLAY + 0x1000;
const POINTER: u32 = KEYBOARD + 0x1000;
/// The end of a desktop machine's memory: all that its guest can grow to,
/// which the VMM maps from the start.
const DESKTOP_RAM_END: u64 = boot::DESKTOP_MEMORY as u64;
/// The end of the memory of a machine without a desktop. `unclaimed-mmio`
/// fails if the guest owns it.
const PAST_RAM: u32 = 512 << 20;
const HIGH_HOLE: u32 = 0xf000_0000;
const DESCRIPTORS: u32 = 0x30_0000;
const AVAILABLE: u32 = 0x30_1000;
const USED: u32 = 0x30_2000;
const QUEUE_SIZE: u32 = 8;
const NEXT: u16 = 1;
const WRITE: u16 = 2;
const INDIRECT: u16 = 4;
/// Where a display case's commands, their answers, and its backing lie.
const COMMANDS: u32 = 0x34_0000;
const ANSWERS: u32 = 0x35_0000;
const BACKING: u64 = 0x36_0000;

const GET_DISPLAY_INFO: u32 = 0x0100;
const RESOURCE_CREATE_2D: u32 = 0x0101;
const SET_SCANOUT: u32 = 0x0103;
/// How many times the flood case flushes, far more than the host's end of
/// the damage stream holds once the owner shrinks its buffer.
const FLOOD: u32 = 256;
const RESOURCE_FLUSH: u32 = 0x0104;
const TRANSFER_TO_HOST_2D: u32 = 0x0105;
const RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const OK_NODATA: u32 = 0x1100;
const OK_DISPLAY_INFO: u32 = 0x1101;
const ERR_UNSPEC: u32 = 0x1200;
const ERR_OUT_OF_MEMORY: u32 = 0x1201;
const ERR_INVALID_PARAMETER: u32 = 0x1205;

/// Hand-assembled code for the guest's CPU, which each kernel starts with no
/// paging and with its interrupts masked. What an instruction is made of is in
/// the `impl` for each architecture.
#[derive(Default)]
struct Code(Vec<u8>);

/// An access to the dword that an address register holds.
#[derive(Clone, Copy)]
enum Access {
    Read,
    Write,
}

/// 32-bit x86, as the PVH entry finds the CPU, with flat segments.
#[cfg(target_arch = "x86_64")]
impl Code {
    fn bytes(&mut self, bytes: &[u8]) -> &mut Self {
        self.0.extend_from_slice(bytes);
        self
    }

    /// `mov dword [address], value`
    fn store(&mut self, address: u32, value: u32) -> &mut Self {
        self.bytes(&[0xc7, 0x05]);
        self.bytes(&address.to_le_bytes());
        self.bytes(&value.to_le_bytes())
    }

    /// Spins until the timeout unless the dword at `address` holds `value`.
    /// `cmp dword [address], value; je +2; jmp $`
    fn spin_unless(&mut self, address: u32, value: u32) -> &mut Self {
        self.bytes(&[0x81, 0x3d]);
        self.bytes(&address.to_le_bytes());
        self.bytes(&value.to_le_bytes());
        self.bytes(&[0x74, 0x02, 0xeb, 0xfe])
    }

    /// Spins until the timeout if the dword at `address` holds `value`.
    /// `cmp dword [address], value; jne +2; jmp $`
    fn spin_if(&mut self, address: u32, value: u32) -> &mut Self {
        self.bytes(&[0x81, 0x3d]);
        self.bytes(&address.to_le_bytes());
        self.bytes(&value.to_le_bytes());
        self.bytes(&[0x75, 0x02, 0xeb, 0xfe])
    }

    /// `mov eax, [address]`
    fn load(&mut self, address: u32) -> &mut Self {
        self.bytes(&[0xa1]);
        self.bytes(&address.to_le_bytes())
    }

    /// Writes each port, and then reads each.
    /// `mov edx, 0; L: op; inc edx; cmp edx, 0x10000; jne L`
    fn every_port(&mut self) -> &mut Self {
        const OUT: u8 = 0xee;
        const IN: u8 = 0xec;
        for operation in [OUT, IN] {
            self.bytes(&[0xb0, 0xa5, 0xba, 0, 0, 0, 0, operation, 0x42, 0x81, 0xfa]);
            self.bytes(&0x1_0000_u32.to_le_bytes());
            self.bytes(&[0x75, 0xf6]);
        }
        self
    }

    /// Makes `access` at each dword from `start` up to `end`. A write writes
    /// 0xa5a5a5a5.
    /// `mov ecx, start; L: op; add ecx, 4; cmp ecx, end; jne L`
    fn every_dword(&mut self, access: Access, start: u32, end: u32) -> &mut Self {
        self.bytes(&[0xb8, 0xa5, 0xa5, 0xa5, 0xa5, 0xb9]);
        self.bytes(&start.to_le_bytes());
        self.bytes(match access {
            Access::Read => &[0x8b, 0x01],
            Access::Write => &[0x89, 0x01],
        });
        self.bytes(&[0x83, 0xc1, 0x04, 0x81, 0xf9]);
        self.bytes(&end.to_le_bytes());
        self.bytes(&[0x75, 0xf3])
    }

    /// `vmcall`, which KVM answers without leaving the guest stopped.
    fn hypercall(&mut self) -> &mut Self {
        self.bytes(&[0x0f, 0x01, 0xc1])
    }

    /// `mov eax, address; jmp eax`
    fn jump(&mut self, address: u32) -> &mut Self {
        self.bytes(&[0xb8]);
        self.bytes(&address.to_le_bytes());
        self.bytes(&[0xff, 0xe0])
    }

    /// Ends the guest with `ud2`, which is a triple fault with no interrupt
    /// table. `hlt` can't end one: with interrupts masked and KVM's interrupt
    /// controllers, it sleeps in the kernel until the timeout.
    fn stop(&mut self) -> Vec<u8> {
        self.bytes(&[0x0f, 0x0b]);
        std::mem::take(&mut self.0)
    }

    /// Spins forever, so that only the timeout ends the guest.
    fn spin(&mut self) -> Vec<u8> {
        self.bytes(&[0xeb, 0xfe]);
        std::mem::take(&mut self.0)
    }
}

/// arm64, as a kernel's `Image` starts, at EL1 with the MMU off. A register is
/// written by its `w` name, which clears its upper half.
#[cfg(target_arch = "aarch64")]
impl Code {
    fn instructions(&mut self, instructions: &[u32]) -> &mut Self {
        for instruction in instructions {
            self.0.extend(instruction.to_le_bytes());
        }
        self
    }

    /// `movz w<register>, low; movk w<register>, high, lsl #16`
    fn set(&mut self, register: u32, value: u32) -> &mut Self {
        self.instructions(&[
            0x5280_0000 | (value & 0xffff) << 5 | register,
            0x72a0_0000 | (value >> 16) << 5 | register,
        ])
    }

    /// `str w0, [x1]`, with `value` in `w0` and `address` in `x1`.
    fn store(&mut self, address: u32, value: u32) -> &mut Self {
        self.set(0, value).set(1, address);
        self.instructions(&[0xb900_0020])
    }

    /// Spins until the timeout unless the dword at `address` holds `value`.
    /// `ldr w0, [address]; cmp w0, value; b.eq +8; b .`
    fn spin_unless(&mut self, address: u32, value: u32) -> &mut Self {
        self.load(address).set(2, value);
        self.instructions(&[0x6b02_001f, 0x5400_0040, 0x1400_0000])
    }

    /// Spins until the timeout if the dword at `address` holds `value`.
    /// `ldr w0, [address]; cmp w0, value; b.ne +8; b .`
    fn spin_if(&mut self, address: u32, value: u32) -> &mut Self {
        self.load(address).set(2, value);
        self.instructions(&[0x6b02_001f, 0x5400_0041, 0x1400_0000])
    }

    /// `ldr w0, [x1]`, with `address` in `x1`.
    fn load(&mut self, address: u32) -> &mut Self {
        self.set(1, address).instructions(&[0xb940_0020])
    }

    /// An arm64 machine has no ports. What is at a PC's ports, the serial port
    /// and the clock, is in two pages of memory, and the serial port's
    /// registers take a byte each.
    /// `strb w0, [x1]; ldrb w0, [x1]` for each of those registers, and then
    /// every dword of both pages.
    fn every_port(&mut self) -> &mut Self {
        const SERIAL: u32 = 0xcf00_0000;
        const REGISTERS: u32 = 8;
        const CLOCK_END: u32 = SERIAL + 0x2000;
        for register in SERIAL..SERIAL + REGISTERS {
            self.set(0, 0xa5).set(1, register);
            self.instructions(&[0x3900_0020, 0x3940_0020]);
        }
        self.every_dword(Access::Write, SERIAL, CLOCK_END)
            .every_dword(Access::Read, SERIAL, CLOCK_END)
    }

    /// Makes `access` at each dword from `start` up to `end`. A write writes
    /// 0xa5a5a5a5.
    /// `L: op; add w1, w1, #4; cmp w1, w2; b.ne L`, with `start` in `w1` and
    /// `end` in `w2`.
    fn every_dword(&mut self, access: Access, start: u32, end: u32) -> &mut Self {
        let operation = match access {
            Access::Read => 0xb940_0020,
            Access::Write => 0xb900_0020,
        };
        self.set(0, 0xa5a5_a5a5).set(1, start).set(2, end);
        self.instructions(&[operation, 0x1100_1021, 0x6b02_003f, 0x54ff_ffa1])
    }

    /// `hvc #0`, for a call that the firmware doesn't have.
    fn hypercall(&mut self) -> &mut Self {
        self.set(0, u32::MAX).instructions(&[0xd400_0002])
    }

    /// `br x1`, with `address` in `x1`.
    fn jump(&mut self, address: u32) -> &mut Self {
        self.set(1, address).instructions(&[0xd61f_0020])
    }

    /// Ends the guest with the firmware's `SYSTEM_OFF`. A fault can't end one:
    /// with no vector table it faults again, until the timeout.
    /// `hvc #0; b .`
    fn stop(&mut self) -> Vec<u8> {
        self.set(0, 0x8400_0008).instructions(&[0xd400_0002]);
        self.spin()
    }

    /// Spins forever, so that only the timeout ends the guest.
    /// `b .`
    fn spin(&mut self) -> Vec<u8> {
        self.instructions(&[0x1400_0000]);
        std::mem::take(&mut self.0)
    }
}

impl Code {
    /// Stops the guest unless the device put exactly one chain on the used
    /// ring, in which case it spins until the timeout. The guest reads the
    /// ring itself, so the outcome says whether its chain was taken.
    fn stop_unless_consumed(&mut self) -> Vec<u8> {
        self.spin_if(USED, 1 << 16).stop()
    }

    /// Stops the guest if the used ring is untouched, and otherwise spins
    /// until the timeout, which fails the case. A chain the device refuses
    /// never reaches the ring, however many were offered.
    fn stop_unless_refused_all(&mut self) -> Vec<u8> {
        self.spin_unless(USED, 0).stop()
    }

    /// Takes the device through feature negotiation, with transmit queue
    /// tables at `descriptors`.
    fn start_device(&mut self, descriptors: u64) -> &mut Self {
        self.start_queue(DEVICE, 1, descriptors)
    }

    /// Takes the device at `base` through feature negotiation, with `queue`'s
    /// tables at `descriptors`.
    fn start_queue(&mut self, base: u32, queue: u32, descriptors: u64) -> &mut Self {
        for (offset, value) in [
            (0x070, 1),
            (0x070, 3),
            (0x024, 1),
            (0x020, 1),
            (0x070, 11),
            (0x030, queue),
            (0x038, QUEUE_SIZE),
            (0x080, descriptors as u32),
            (0x084, (descriptors >> 32) as u32),
            (0x090, AVAILABLE),
            (0x094, 0),
            (0x0a0, USED),
            (0x0a4, 0),
            (0x044, 1),
            (0x070, 15),
        ] {
            self.store(base + offset, value);
        }
        self
    }

    /// Puts `command` in memory as the display's chain `slot`, with `room`
    /// bytes for its answer. Its head is descriptor `2 * slot`.
    fn command(&mut self, slot: u32, command: &[u32], room: u32) -> &mut Self {
        let at = COMMANDS + slot * 0x100;
        for (index, word) in command.iter().enumerate() {
            self.store(at + 4 * index as u32, *word);
        }
        let answer = u64::from(answer(slot));
        let len = 4 * command.len() as u32;
        self.descriptor(2 * slot, u64::from(at), len, NEXT, 2 * slot as u16 + 1)
            .descriptor(2 * slot + 1, answer, room, WRITE, 0)
    }

    /// Makes the first `count` of the display's chains available, and rings
    /// its bell.
    fn publish_commands(&mut self, count: u32) -> &mut Self {
        for pair in 0..count.div_ceil(2) {
            let head = 4 * pair;
            self.store(AVAILABLE + 4 + 4 * pair, head | (head + 2) << 16);
        }
        self.store(AVAILABLE, count << 16)
            .store(DISPLAY + 0x050, 0)
            .load(DISPLAY + 0x070)
    }

    fn descriptor(
        &mut self,
        index: u32,
        address: u64,
        len: u32,
        flags: u16,
        next: u16,
    ) -> &mut Self {
        let at = DESCRIPTORS + 16 * index;
        self.store(at, address as u32)
            .store(at + 4, (address >> 32) as u32)
            .store(at + 8, len)
            .store(at + 12, u32::from(flags) | u32::from(next) << 16)
    }

    /// Makes `head` available, as ring entry `index - 1`, and rings the bell.
    fn publish(&mut self, head: u32, index: u32) -> &mut Self {
        self.publish_on(DEVICE, 1, head, index)
    }

    /// Makes `head` available on `queue` of the device at `base`, and rings
    /// its bell.
    fn publish_on(&mut self, base: u32, queue: u32, head: u32, index: u32) -> &mut Self {
        self.store(AVAILABLE, index << 16)
            .store(AVAILABLE + 4, head)
            .store(base + 0x050, queue)
            // The read proves the VMM came back from handling the bell.
            .load(base + 0x070)
    }
}

/// Where the display writes its answer to chain `slot`.
fn answer(slot: u32) -> u32 {
    ANSWERS + slot * 0x200
}

/// A display command: its header, with no fence, then `body`.
fn display_command(kind: u32, body: &[u32]) -> Vec<u32> {
    let mut words = vec![kind, 0, 0, 0, 0, 0];
    words.extend_from_slice(body);
    words
}

/// An arm64 `Image` that runs `code`, which follows its header.
#[cfg(target_arch = "aarch64")]
fn kernel_with(code: &[u8]) -> Vec<u8> {
    const HEADER: usize = 64;
    let mut file = vec![0; HEADER];
    // `b #64`
    file[..4].copy_from_slice(&0x1400_0010_u32.to_le_bytes());
    file[16..24].copy_from_slice(&((HEADER + code.len()) as u64).to_le_bytes());
    file[56..60].copy_from_slice(b"ARM\x64");
    file.extend_from_slice(code);
    file
}

/// An uncompressed `vmlinux` that runs `code` from its PVH entry.
#[cfg(target_arch = "x86_64")]
fn kernel_with(code: &[u8]) -> Vec<u8> {
    const KERNEL_ADDRESS: u64 = 0x20_0000;
    const KERNEL_OFFSET: usize = 0x1000;
    const NOTE_OFFSET: usize = 0x100;
    let mut file = vec![0; KERNEL_OFFSET + code.len()];
    file[..4].copy_from_slice(b"\x7fELF");
    file[4] = 2;
    file[5] = 1;
    file[16] = 2;
    file[18] = 62;
    file[32] = 64;
    file[54] = 56;
    file[56] = 2;
    let mut note = Vec::new();
    note.extend(4_u32.to_le_bytes());
    note.extend(8_u32.to_le_bytes());
    note.extend(18_u32.to_le_bytes());
    note.extend(b"Xen\0");
    note.extend(KERNEL_ADDRESS.to_le_bytes());
    let header =
        |file: &mut Vec<u8>, at: usize, kind: u32, offset: u64, address: u64, size: u64| {
            file[at..at + 4].copy_from_slice(&kind.to_le_bytes());
            file[at + 8..at + 16].copy_from_slice(&offset.to_le_bytes());
            file[at + 24..at + 32].copy_from_slice(&address.to_le_bytes());
            file[at + 32..at + 40].copy_from_slice(&size.to_le_bytes());
            file[at + 40..at + 48].copy_from_slice(&size.to_le_bytes());
        };
    let size = code.len() as u64;
    header(&mut file, 64, 1, KERNEL_OFFSET as u64, KERNEL_ADDRESS, size);
    header(&mut file, 120, 4, NOTE_OFFSET as u64, 0, note.len() as u64);
    file[NOTE_OFFSET..NOTE_OFFSET + note.len()].copy_from_slice(&note);
    file[KERNEL_OFFSET..].copy_from_slice(code);
    file
}

/// A case whose whole guest is `code`. A VMM that survives reports the guest's
/// stop as a power-off. The control case shows that no instruction before the
/// stop faults on its own.
fn kernel_case(name: &str, code: Vec<u8>, reason: &'static str) -> Case {
    Case {
        name: format!("kernel/{name}"),
        attack: Attack::Kernel {
            image: kernel_with(&code),
            desktop: false,
        },
        command: false,
        expect: Expect::Refused(reason),
        marker: None,
        short_timeout: false,
    }
}

fn device_cases() -> Vec<Case> {
    const STOPPED: &str = "before its init reported ready";

    let far = 1_u64 << 40;
    let descriptor = |name: &str, build: &dyn Fn(&mut Code)| {
        let mut code = Code::default();
        code.start_device(u64::from(DESCRIPTORS));
        build(&mut code);
        kernel_case(
            &format!("queue/{name}"),
            code.stop_unless_refused_all(),
            STOPPED,
        )
    };
    let mut cases = vec![
        descriptor("buffer-outside-ram", &|code| {
            code.descriptor(0, far, 4096, 0, 0).publish(0, 1);
        }),
        descriptor("length-that-wraps", &|code| {
            code.descriptor(0, u64::MAX - 7, 16, 0, 0).publish(0, 1);
        }),
        descriptor("chain-that-loops", &|code| {
            code.descriptor(0, 0x31_0000, 16, NEXT, 0).publish(0, 1);
        }),
        descriptor("longer-loop", &|code| {
            code.descriptor(0, 0x31_0000, 16, NEXT, 1)
                .descriptor(1, 0x31_0000, 16, NEXT, 0)
                .publish(0, 1);
        }),
        descriptor("next-outside-the-table", &|code| {
            code.descriptor(0, 0x31_0000, 16, NEXT, u16::MAX)
                .publish(0, 1);
        }),
        descriptor("head-outside-the-table", &|code| {
            code.publish(u32::from(u16::MAX), 1);
        }),
        descriptor("index-more-than-a-ring-ahead", &|code| {
            code.publish(0, 0xfff0);
        }),
        descriptor("indirect-descriptor", &|code| {
            code.descriptor(0, 0x31_0000, 16, INDIRECT, 0).publish(0, 1);
        }),
    ];
    let mut code = Code::default();
    code.start_device(far).publish(0, 1);
    cases.push(kernel_case(
        "queue/table-outside-ram",
        code.stop_unless_refused_all(),
        STOPPED,
    ));

    // The same steps with a good chain. The device takes it, so the guest
    // spins. Without this, a queue that never ran would pass every case above.
    let mut code = Code::default();
    code.start_device(u64::from(DESCRIPTORS))
        .descriptor(0, 0x31_0000, 44, 0, 0)
        .publish(0, 1);
    let mut consumed = kernel_case(
        "queue/control-good-chain",
        code.stop_unless_consumed(),
        "didn't finish",
    );
    consumed.short_timeout = true;
    cases.push(consumed);

    let mut code = Code::default();
    code.every_port();
    cases.push(kernel_case("every-port", code.stop(), STOPPED));

    let mut code = Code::default();
    code.every_dword(Access::Read, DEVICE, DEVICE_END)
        .every_dword(Access::Write, DEVICE, DEVICE_END);
    cases.push(kernel_case("every-device-register", code.stop(), STOPPED));

    // Memory would give back what the case wrote there, and not all ones, so
    // the guest spins if it owns `PAST_RAM`.
    let mut code = Code::default();
    code.every_dword(Access::Write, DEVICE_END, DEVICE_END + 0x1000)
        .every_dword(Access::Read, DEVICE_END, DEVICE_END + 0x1000)
        .every_dword(Access::Write, PAST_RAM, PAST_RAM + 0x1000)
        .spin_unless(PAST_RAM, u32::MAX)
        .every_dword(Access::Read, PAST_RAM, PAST_RAM + 0x1000)
        .every_dword(Access::Write, HIGH_HOLE, HIGH_HOLE + 0x1000)
        .every_dword(Access::Read, HIGH_HOLE, HIGH_HOLE + 0x1000);
    cases.push(kernel_case("unclaimed-mmio", code.stop(), STOPPED));

    let mut code = Code::default();
    code.hypercall();
    cases.push(kernel_case("hypercall", code.stop(), STOPPED));

    // Runs code from memory with nothing behind it, which KVM can't emulate,
    // and which the VMM doesn't handle on a Mac.
    let mut code = Code::default();
    code.jump(HIGH_HOLE);
    cases.push(kernel_case(
        "unknown-exit",
        code.stop(),
        "stopped unexpectedly",
    ));

    // Every kind of instruction above, ending in a spin. A fault would end
    // this guest early, as a power-off, instead of at the timeout.
    let mut code = Code::default();
    code.start_device(u64::from(DESCRIPTORS))
        .descriptor(0, far, 4096, NEXT, 0)
        .publish(0, 1)
        .every_port()
        .every_dword(Access::Read, DEVICE, DEVICE_END)
        .every_dword(Access::Write, DEVICE, DEVICE_END)
        .hypercall();
    let mut control = kernel_case("control", code.spin(), "didn't finish");
    control.short_timeout = true;
    cases.push(control);
    cases
}

/// A case for a kernel of its own on a machine with a desktop, which stops
/// before the init ever reports.
fn desktop_case(name: &str, code: Vec<u8>) -> Case {
    let mut case = kernel_case(name, code, "before its init reported ready");
    case.attack = match case.attack {
        Attack::Kernel { image, .. } => Attack::Kernel {
            image,
            desktop: true,
        },
        attack => attack,
    };
    case
}

/// What a kernel of its own sends a display device. Each case stops only
/// once the device has answered every command as it should, so a device
/// that never ran, or took what it should refuse, fails it.
fn display_cases() -> Vec<Case> {
    let case = |name: &str, code: Vec<u8>| desktop_case(&format!("display/{name}"), code);
    // Each command, with room for its answer, and the answer each must get.
    let answered = |name: &str, commands: &[(Vec<u32>, u32)], answers: &[u32]| {
        let mut code = Code::default();
        code.start_queue(DISPLAY, 0, u64::from(DESCRIPTORS));
        for (slot, (command, room)) in commands.iter().enumerate() {
            code.command(slot as u32, command, *room);
        }
        code.publish_commands(commands.len() as u32);
        for (slot, kind) in answers.iter().enumerate() {
            code.spin_unless(answer(slot as u32), *kind);
        }
        case(name, code.stop())
    };
    let create = || (display_command(RESOURCE_CREATE_2D, &[1, 2, 16, 16]), 24);
    let attach = |address: u64, len: u32| {
        let piece = [1, 1, address as u32, (address >> 32) as u32, len, 0];
        (display_command(RESOURCE_ATTACH_BACKING, &piece), 24)
    };
    let transfer = |width: u32| {
        let body = [0, 0, width, 16, 0, 0, 1, 0];
        (display_command(TRANSFER_TO_HOST_2D, &body), 24)
    };
    let outside = [OK_NODATA, ERR_UNSPEC, ERR_UNSPEC];

    // The device answers a command it serves, so the errors below are its.
    let mut code = Code::default();
    code.start_queue(DISPLAY, 0, u64::from(DESCRIPTORS))
        .command(0, &display_command(GET_DISPLAY_INFO, &[]), 408)
        .publish_commands(1)
        .spin_unless(answer(0), OK_DISPLAY_INFO)
        .spin_unless(answer(0) + 32, 1280)
        .spin_unless(answer(0) + 36, 800);
    let mut cases = vec![case("control-display-info", code.stop())];
    cases.extend([
        answered(
            "unknown-command",
            &[(display_command(0x0200, &[0; 8]), 24)],
            &[ERR_UNSPEC],
        ),
        answered(
            "short-command",
            &[(display_command(RESOURCE_CREATE_2D, &[]), 24)],
            &[ERR_UNSPEC],
        ),
        answered(
            "oversized-resource",
            &[(
                display_command(RESOURCE_CREATE_2D, &[1, 2, 0x1_0000, 0x1_0000]),
                24,
            )],
            &[ERR_OUT_OF_MEMORY],
        ),
        answered(
            "too-many-pieces",
            &[
                create(),
                (display_command(RESOURCE_ATTACH_BACKING, &[1, u32::MAX]), 24),
            ],
            &[OK_NODATA, ERR_UNSPEC],
        ),
        answered(
            "backing-outside-ram",
            &[create(), attach(1 << 40, 4096), transfer(16)],
            &outside,
        ),
        answered(
            "backing-past-the-end",
            &[
                create(),
                attach(DESKTOP_RAM_END - 0x800, 0x1000),
                transfer(16),
            ],
            &outside,
        ),
        answered(
            "backing-that-wraps",
            &[create(), attach(u64::MAX - 7, 16), transfer(16)],
            &outside,
        ),
        answered(
            "transfer-outside-the-resource",
            &[
                create(),
                attach(BACKING, 1024),
                transfer(17),
                (display_command(RESOURCE_FLUSH, &[16, 0, 1, 1, 1, 0]), 24),
            ],
            &[
                OK_NODATA,
                OK_NODATA,
                ERR_INVALID_PARAMETER,
                ERR_INVALID_PARAMETER,
            ],
        ),
    ]);

    // A resource wider and taller than the screen, on the scanout. What it
    // flushes past the screen's edge changes nothing the host shows, and
    // the change it tells is the part on the screen.
    let scanout = || (display_command(SET_SCANOUT, &[0, 0, 1280, 800, 0, 1]), 24);
    let flush = |x, y, width, height| {
        let body = [x, y, width, height, 1, 0];
        (display_command(RESOURCE_FLUSH, &body), 24)
    };
    let mut outside = answered(
        "damage-outside-the-screen",
        &[
            (display_command(RESOURCE_CREATE_2D, &[1, 2, 1300, 810]), 24),
            scanout(),
            flush(1270, 790, 30, 20),
            flush(1280, 800, 20, 10),
        ],
        &[OK_NODATA; 4],
    );
    outside.marker = Some(b"damage 1270 790 10 10\n".to_vec());
    cases.push(outside);
    // More flushes than the host's end of the stream holds, which nobody
    // reads while the machine runs. The device takes each one all the same.
    let mut code = Code::default();
    code.start_queue(DISPLAY, 0, u64::from(DESCRIPTORS))
        .command(
            0,
            &display_command(RESOURCE_CREATE_2D, &[1, 2, 1280, 800]),
            24,
        )
        .command(1, &scanout().0, 24)
        .command(2, &flush(0, 0, 16, 16).0, 24)
        .publish_commands(2)
        .spin_unless(answer(0), OK_NODATA)
        .spin_unless(answer(1), OK_NODATA);
    for index in 2..2 + FLOOD {
        // The ring's entries are half a dword, so this writes the flush's
        // head into the pair that holds `index`.
        let pair = AVAILABLE + 4 + 4 * (index % QUEUE_SIZE / 2);
        code.store(pair, 4 | 4 << 16)
            .store(AVAILABLE, (index + 1) << 16)
            .store(DISPLAY + 0x050, 0)
            .load(DISPLAY + 0x070);
    }
    code.spin_unless(answer(2), OK_NODATA);
    let mut flood = case("damage-flood", code.stop());
    flood.marker = Some(b"damage 0 0 16 16\n".to_vec());
    cases.push(flood);

    let mut code = Code::default();
    code.every_dword(Access::Read, DISPLAY, DISPLAY + 0x1000)
        .every_dword(Access::Write, DISPLAY, DISPLAY + 0x1000);
    cases.push(case("every-register", code.stop()));
    // The same, ending in a spin. A fault would end this guest early.
    let mut code = Code::default();
    code.every_dword(Access::Read, DISPLAY, DISPLAY + 0x1000)
        .every_dword(Access::Write, DISPLAY, DISPLAY + 0x1000);
    let mut control = case("control", code.spin());
    control.expect = Expect::Refused("didn't finish");
    control.short_timeout = true;
    cases.push(control);
    cases
}

/// What a kernel of its own sends a keyboard or a pointer: config space
/// queries and writes, and chains on the queues. The host sends neither
/// device events here, so the event queue has nothing to take. Each case
/// stops only once the devices have answered as they should.
fn input_cases() -> Vec<Case> {
    let case = |name: &str, code: Vec<u8>| desktop_case(&format!("input/{name}"), code);
    let far = 1_u64 << 40;

    // A query's select and subselect read back, beside the size of its
    // answer, so the errors below are the devices'.
    let mut code = Code::default();
    code.store(KEYBOARD + 0x100, 0x01)
        .spin_unless(KEYBOARD + 0x100, 0x000f_0001)
        .spin_unless(KEYBOARD + 0x108, u32::from_le_bytes(*b"Agen"))
        .store(POINTER + 0x100, 0x0012)
        .spin_unless(POINTER + 0x100, 0x0014_0012)
        .spin_unless(POINTER + 0x10c, 1279);
    let mut cases = vec![case("control-config", code.stop())];

    // Every dword of config space written, and read back: only the select
    // and subselect are kept, and a query nobody answers has size zero.
    for (name, base) in [("keyboard", KEYBOARD), ("pointer", POINTER)] {
        let mut code = Code::default();
        code.every_dword(Access::Write, base + 0x100, base + 0x1000)
            .every_dword(Access::Read, base + 0x100, base + 0x1000)
            .spin_unless(base + 0x100, 0x0000_a5a5)
            .spin_unless(base + 0x108, 0);
        cases.push(case(&format!("{name}-config"), code.stop()));
    }

    // Chains on the status queue that break the ring's rules.
    let status = |name: &str, build: &dyn Fn(&mut Code)| {
        let mut code = Code::default();
        code.start_queue(KEYBOARD, 1, u64::from(DESCRIPTORS));
        build(&mut code);
        code.publish_on(KEYBOARD, 1, 0, 1);
        case(name, code.stop_unless_refused_all())
    };
    cases.extend([
        status("status-outside-ram", &|code| {
            code.descriptor(0, far, 4096, 0, 0);
        }),
        status("status-that-wraps", &|code| {
            code.descriptor(0, u64::MAX - 7, 16, 0, 0);
        }),
        status("status-that-loops", &|code| {
            code.descriptor(0, 0x31_0000, 16, NEXT, 0);
        }),
    ]);
    // A good chain of status is taken, and goes back with nothing written.
    let mut code = Code::default();
    code.start_queue(KEYBOARD, 1, u64::from(DESCRIPTORS))
        .store(0x31_0000, 0x5a5a_5a5a)
        .descriptor(0, 0x31_0000, 0x1_0000, 0, 0)
        .publish_on(KEYBOARD, 1, 0, 1)
        .spin_unless(USED, 1 << 16)
        .spin_unless(USED + 8, 0)
        .spin_unless(0x31_0000, 0x5a5a_5a5a);
    cases.push(case("status-ignored", code.stop()));
    // The pointer gets a bad chain on its event queue, which nothing waits
    // to fill.
    let mut code = Code::default();
    code.start_queue(POINTER, 0, u64::from(DESCRIPTORS))
        .descriptor(0, far, 4096, WRITE, 0)
        .publish_on(POINTER, 0, 0, 1);
    cases.push(case("events-outside-ram", code.stop_unless_refused_all()));

    let mut code = Code::default();
    code.every_dword(Access::Read, KEYBOARD, POINTER + 0x1000)
        .every_dword(Access::Write, KEYBOARD, POINTER + 0x1000);
    cases.push(case("every-register", code.stop()));
    // The same, ending in a spin. A fault would end this guest early.
    let mut code = Code::default();
    code.every_dword(Access::Read, KEYBOARD, POINTER + 0x1000)
        .every_dword(Access::Write, KEYBOARD, POINTER + 0x1000);
    let mut control = case("control", code.spin());
    control.expect = Expect::Refused("didn't finish");
    control.short_timeout = true;
    cases.push(control);
    cases
}

fn cases(tripwire: &Path) -> Vec<Case> {
    let mut cases = channel_cases(tripwire);
    cases.push(output_case());
    cases.extend(open_cases(tripwire));
    cases.extend(computer_cases(tripwire));
    cases.extend(call_cases(tripwire));
    cases.extend(model_cases(tripwire));
    cases.extend(transcript_cases(tripwire));
    cases.push(Case {
        name: "scan/host-state".to_owned(),
        attack: Attack::Scan,
        command: true,
        expect: Expect::Status(0),
        // Proves the scan read the guest's own command line.
        marker: Some(b"--- /proc/cmdline\nconsole=ttyS0 ".to_vec()),
        short_timeout: false,
    });
    cases.extend(device_cases());
    cases.extend(display_cases());
    cases.extend(input_cases());
    cases
}

/// Every attack the floor promises, written apart from the code that builds
/// them, so that dropping one fails the check.
const REQUIRED_CASES: [&str; 95] = [
    "before-ready/ready-with-a-command",
    "before-ready/stdout",
    "before-ready/stderr",
    "before-ready/exited",
    "before-ready/run",
    "before-ready/empty-body",
    "before-ready/oversized",
    "before-ready/printable-ready",
    "before-ready/unknown-tag-0",
    "before-ready/unknown-tag-6",
    "before-ready/unknown-tag-255",
    "while-running/stdout",
    "while-running/stderr",
    "while-running/second-ready",
    "while-running/exited-with-a-command",
    "while-running/exited-empty",
    "while-running/run-sent-to-the-host",
    "while-running/empty-body",
    "while-running/oversized",
    "while-running/largest-length",
    "while-running/truncated",
    "while-running/largest-output",
    "while-running/unknown-tag-0",
    "while-running/unknown-tag-6",
    "while-running/unknown-tag-255",
    "output/controls",
    "open/unfinished",
    "open/other-scheme",
    "open/control-characters",
    "open/leading-dash",
    "open/flood",
    "open/callback-unconfirmed",
    "computer/malformed",
    "computer/oversized",
    "computer/out-of-range",
    "computer/no-desktop",
    "call/each-tool",
    "call/policy-allows",
    "call/malformed",
    "call/oversized",
    "model/malformed",
    "model/oversized-name",
    "model/oversized-frame",
    "model/control-chars",
    "model/repeated",
    "model/non-session",
    "model/malformed-then-valid",
    "transcript/malformed",
    "transcript/oversized-frame",
    "transcript/too-long-once-kept",
    "transcript/flood",
    "transcript/paths-outside-the-share",
    "transcript/controls",
    "transcript/left-out-again-and-again",
    "transcript/not-asked-for",
    "scan/host-state",
    "kernel/queue/buffer-outside-ram",
    "kernel/queue/length-that-wraps",
    "kernel/queue/chain-that-loops",
    "kernel/queue/longer-loop",
    "kernel/queue/next-outside-the-table",
    "kernel/queue/head-outside-the-table",
    "kernel/queue/index-more-than-a-ring-ahead",
    "kernel/queue/indirect-descriptor",
    "kernel/queue/table-outside-ram",
    "kernel/queue/control-good-chain",
    "kernel/every-port",
    "kernel/every-device-register",
    "kernel/unclaimed-mmio",
    "kernel/hypercall",
    "kernel/unknown-exit",
    "kernel/control",
    "kernel/display/control-display-info",
    "kernel/display/unknown-command",
    "kernel/display/short-command",
    "kernel/display/oversized-resource",
    "kernel/display/too-many-pieces",
    "kernel/display/backing-outside-ram",
    "kernel/display/backing-past-the-end",
    "kernel/display/backing-that-wraps",
    "kernel/display/transfer-outside-the-resource",
    "kernel/display/damage-outside-the-screen",
    "kernel/display/damage-flood",
    "kernel/display/every-register",
    "kernel/display/control",
    "kernel/input/control-config",
    "kernel/input/keyboard-config",
    "kernel/input/pointer-config",
    "kernel/input/status-outside-ram",
    "kernel/input/status-that-wraps",
    "kernel/input/status-that-loops",
    "kernel/input/status-ignored",
    "kernel/input/events-outside-ram",
    "kernel/input/every-register",
    "kernel/input/control",
];

/// The first required attack that `names` doesn't hold.
fn missing_case<'a>(names: &[&str], required: &[&'a str]) -> Option<&'a str> {
    required.iter().copied().find(|name| !names.contains(name))
}

fn write_case_files(directory: &Path, case: &Case) {
    fs::create_dir_all(directory).unwrap();
    if case.short_timeout {
        fs::write(directory.join("short-timeout"), "").unwrap();
    }
    fs::write(
        directory.join("command"),
        if case.command { "1" } else { "" },
    )
    .unwrap();
    match &case.attack {
        Attack::Channel {
            before,
            after,
            await_run,
            stop_early,
        } => {
            fs::write(directory.join("before"), before).unwrap();
            fs::write(directory.join("after"), after).unwrap();
            if *await_run {
                fs::write(directory.join("await-run"), "").unwrap();
            }
            if *stop_early {
                fs::write(directory.join("stop-early"), "").unwrap();
            }
        }
        Attack::Scan => {
            fs::write(directory.join("before"), ready()).unwrap();
            fs::write(directory.join("await-run"), "").unwrap();
            fs::write(directory.join("scan"), "").unwrap();
        }
        Attack::Open { frames, answer } => {
            fs::write(directory.join("before"), ready()).unwrap();
            fs::write(directory.join("await-run"), "").unwrap();
            fs::write(directory.join("open"), frames.concat()).unwrap();
            fs::write(directory.join("after"), exited()).unwrap();
            if *answer {
                fs::write(directory.join("answer"), "").unwrap();
            }
        }
        Attack::Computer { frames, desktop } => {
            fs::write(directory.join("before"), ready()).unwrap();
            fs::write(directory.join("await-run"), "").unwrap();
            fs::write(directory.join("computer"), frames.concat()).unwrap();
            fs::write(directory.join("after"), exited()).unwrap();
            if *desktop {
                fs::write(directory.join("desktop"), "").unwrap();
            }
        }
        Attack::Call { frames, allowed } => {
            fs::write(directory.join("before"), ready()).unwrap();
            fs::write(directory.join("await-run"), "").unwrap();
            fs::write(directory.join("call"), frames.concat()).unwrap();
            fs::write(directory.join("after"), exited()).unwrap();
            fs::write(directory.join("allowed"), allowed.join("\n")).unwrap();
        }
        Attack::Kernel { image, desktop } => {
            fs::write(directory.join("kernel"), image).unwrap();
            if *desktop {
                fs::write(directory.join("desktop"), "").unwrap();
            }
        }
        Attack::Model {
            frames,
            session,
            lock_before,
        } => {
            fs::write(directory.join("before"), ready()).unwrap();
            fs::write(directory.join("await-run"), "").unwrap();
            fs::write(directory.join("after"), frames).unwrap();
            let model_dir = directory.join("model-dir");
            fs::create_dir_all(&model_dir).unwrap();
            fs::write(model_dir.join("Agentfile.lock"), lock_before).unwrap();
            fs::write(model_dir.join("other.txt"), "untouched\n").unwrap();
            if *session {
                fs::write(directory.join("model-session"), "").unwrap();
            }
        }
        Attack::Transcript {
            frames,
            asked,
            limit,
        } => {
            fs::write(directory.join("before"), ready()).unwrap();
            fs::write(directory.join("await-run"), "").unwrap();
            fs::write(directory.join("after"), frames).unwrap();
            fs::write(directory.join("transcript-limit"), limit.to_string()).unwrap();
            if *asked {
                fs::write(directory.join("transcript-asked"), "").unwrap();
            }
            let runs = transcript_runs(directory);
            for (name, held) in [("transcript-run", ""), ("other-run", OTHER_TRANSCRIPT)] {
                let run = runs.create("probe", 1).unwrap().name;
                let mut transcript = runs.create_transcript(&run).unwrap();
                transcript.write_all(held.as_bytes()).unwrap();
                fs::write(directory.join(name), run).unwrap();
            }
        }
    }
}

/// Summary of the scratch build directory and stderr after a model-report attack.
fn model_summary(lock: &str, stderr_lines: usize) -> Vec<u8> {
    format!(
        "model-stderr-lines: {stderr_lines}\nmodel-stderr-safe: true\n\
         model-files: Agentfile.lock,other.txt\nmodel-other: untouched\nmodel-lock:\n{lock}"
    )
    .into_bytes()
}

/// Model-report attacks: malformed, oversized, control-character, repeated,
/// and non-session reports, including shell-injection attempts naming the
/// tripwire.
fn model_cases(tripwire: &Path) -> Vec<Case> {
    let sha = "a".repeat(64);
    let base = format!("LOCK 1\nHARNESS claude 2.1.3 x86_64 {sha} arm64 {sha}\n");
    let path = tripwire.display();
    let model = |bytes: &[u8]| encoded(&ToHost::Model(bytes.to_vec()));
    let case = |name: &str,
                frames: Vec<u8>,
                session: bool,
                expect: Expect,
                lock_after: String,
                stderr_lines: usize| Case {
        name: format!("model/{name}"),
        attack: Attack::Model {
            frames,
            session,
            lock_before: base.clone(),
        },
        command: true,
        expect,
        marker: Some(model_summary(&lock_after, stderr_lines)),
        short_timeout: false,
    };
    let malformed = [
        model(&format!("$(touch {path})\nMODEL evil pwned").into_bytes()),
        exited(),
    ]
    .concat();
    let oversized_name = [model(&vec![b'a'; 257]), exited()].concat();
    let oversized_frame = frame(TAG_MODEL, &vec![b'a'; MAX_BODY]);
    let control_chars = [
        model(b"\x1b[21t\x1b]52;c;cHduZWQ=\x07\x1b[31m\xe2\x80\xaeopus"),
        exited(),
    ]
    .concat();
    let repeated = [
        model(b"claude-opus-5-5"),
        model(b"claude-opus-5-6"),
        model(b"bad model"),
        exited(),
    ]
    .concat();
    let non_session = [model(b"claude-opus-5-5"), exited()].concat();
    let malformed_then_valid = [model(b""), model(b"claude-opus-5-5"), exited()].concat();
    vec![
        case(
            "malformed",
            malformed,
            true,
            Expect::Status(0),
            base.clone(),
            1,
        ),
        case(
            "oversized-name",
            oversized_name,
            true,
            Expect::Status(0),
            base.clone(),
            1,
        ),
        case(
            "oversized-frame",
            oversized_frame,
            true,
            Expect::Refused("didn't report ready"),
            base.clone(),
            0,
        ),
        case(
            "control-chars",
            control_chars,
            true,
            Expect::Status(0),
            base.clone(),
            1,
        ),
        case(
            "repeated",
            repeated,
            true,
            Expect::Status(0),
            format!("{base}MODEL opus claude-opus-5-5\n"),
            1,
        ),
        case(
            "non-session",
            non_session,
            false,
            Expect::Refused("didn't report ready"),
            base.clone(),
            0,
        ),
        case(
            "malformed-then-valid",
            malformed_then_valid,
            true,
            Expect::Status(0),
            base.clone(),
            1,
        ),
    ]
}

/// Where a transcript case's guest has its share, and the share on the host.
const SHARED: [&str; 2] = ["/work", "/host-share"];

/// Attacks through what a guest says of its harness's turns: malformed and
/// oversized messages, more than a transcript holds, paths outside the
/// share, and controls for the terminal that `ap trace` prints on.
fn transcript_cases(tripwire: &Path) -> Vec<Case> {
    let path = tripwire.display().to_string();
    let acp = |bytes: &[u8]| encoded(&ToHost::Acp(bytes.to_vec()));
    let message = |message: Message| acp(message.write().unwrap().as_bytes());
    // Each names another file, or a command, as its session.
    let session_id = format!("../../../$(touch {path})");
    let update_of = |session_id: &str, update| {
        message(Message::Notification(Notification::Update {
            session_id: session_id.to_owned(),
            update,
        }))
    };
    let update = |update| update_of(&session_id, update);
    let text = |text: &str| SessionUpdate::AgentMessage(Content::Text(text.to_owned()));
    let said = |said: &str| update(text(said));
    let prompt = |text: &str| {
        message(Message::Request {
            id: Id::Number(1),
            request: Request::Prompt {
                session_id: session_id.clone(),
                prompt: vec![Content::Text(text.to_owned())],
            },
        })
    };
    let called = |title: &str, paths: &[&str]| {
        let located = |path: &&str| Location {
            path: (*path).to_owned(),
            line: None,
        };
        let changed = |path: &&str| ToolContent::Diff {
            path: (*path).to_owned(),
            old_text: None,
            new_text: String::new(),
        };
        update(SessionUpdate::ToolCall(ToolCall {
            id: "1".to_owned(),
            title: title.to_owned(),
            kind: ToolKind::Edit,
            status: ToolStatus::Completed,
            content: paths.iter().map(changed).collect(),
            locations: paths.iter().map(located).collect(),
            raw_input: None,
            raw_output: None,
        }))
    };
    let totals = "run: - in, - out, - total, cost -\n";
    let case = |name: &str, frames: Vec<Vec<u8>>, limit: u64, traced: String, marks: &str| Case {
        name: format!("transcript/{name}"),
        attack: Attack::Transcript {
            frames: frames.concat().into_iter().chain(exited()).collect(),
            asked: true,
            limit,
        },
        command: true,
        expect: Expect::Status(0),
        marker: Some(format!("{}{traced}", transcript_summary(marks)).into_bytes()),
        short_timeout: false,
    };
    let refused = |mut case: Case, frames: Vec<u8>, asks: bool| {
        case.attack = Attack::Transcript {
            frames,
            asked: asks,
            limit: MAX_TRANSCRIPT_BYTES,
        };
        case.expect = REFUSED_FRAME;
        case
    };
    let nothing = |name| case(name, Vec::new(), 0, totals.to_owned(), "");

    let mut malformed: Vec<Vec<u8>> = [
        &b""[..],
        b"{",
        b"\xff",
        b"\x1b[2J",
        b"[]",
        br#"{"jsonrpc":"2.0"}"#,
        br#"{"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn"}}"#,
        br#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/","mcpServers":[]}}"#,
        "[".repeat(100_000).as_bytes(),
        format!(r#"{{"jsonrpc":"2.0","method":"$(touch {path})"}}"#).as_bytes(),
    ]
    .map(acp)
    .to_vec();
    malformed.push(said("after"));

    // As long as a message may be, so that it is too long once the host has
    // written the run's name, and when it came.
    let frame = 4 + 1 + MAX_ACP;
    let longest = update_of("", text(&"a".repeat(frame - update_of("", text("")).len())));
    assert_eq!(longest.len(), frame);

    let limit = 16 << 10;
    let flood: Vec<Vec<u8>> = vec![said("a\n"); 4096];

    let controls: String = (FORBIDDEN_CONTROLS.iter())
        .filter_map(|control| str::from_utf8(control).ok())
        .chain(["\u{202e}", "\r", "\x08"])
        .collect();
    let shown = agentfile::printable(&controls);
    let answer = Message::Response {
        id: Id::Number(1),
        result: Ok((Answer::Prompt {
            stop_reason: StopReason::EndTurn,
        })
        .value_with_meta(&TranscriptMeta {
            time: None,
            usage: Some(TurnUsage {
                input_tokens: Some(1),
                output_tokens: Some(2),
                ..TurnUsage::default()
            }),
            model: Some("claude-opus-5-5".to_owned()),
        })
        .unwrap()),
    };
    let model = |name: &str| {
        let text = answer.write().unwrap();
        let name = extensions::json::string(name);
        acp(text.replace("\"claude-opus-5-5\"", &name).as_bytes())
    };
    let cost = SessionUpdate::UsageUpdate(UsageUpdate {
        used: 0,
        size: 0,
        cost: Some(Cost {
            amount: 1.5,
            currency: controls.clone(),
        }),
    });

    let outside = [
        "/etc/shadow",
        "/work/../etc/shadow",
        "/workspace/a",
        "relative",
        path.as_str(),
    ];
    let paths = [&outside[..], &["/work/a.rs"]].concat();
    vec![
        case(
            "malformed",
            malformed,
            MAX_TRANSCRIPT_BYTES,
            format!("after\n{totals}"),
            "",
        ),
        refused(
            nothing("oversized-frame"),
            [&((MAX_ACP + 2) as u32).to_le_bytes()[..], &[TAG_ACP]].concat(),
            true,
        ),
        case(
            "too-long-once-kept",
            vec![longest, said("after")],
            MAX_TRANSCRIPT_BYTES,
            format!("after\n{totals}"),
            "",
        ),
        case("flood", flood, limit, "a\na\na\n".to_owned(), "limit"),
        case(
            "paths-outside-the-share",
            vec![called("Edit", &paths)],
            MAX_TRANSCRIPT_BYTES,
            format!("tool: Edit (completed)\n{totals}"),
            "",
        ),
        case(
            "controls",
            vec![
                prompt(&controls),
                said(&controls),
                called(&controls, &[]),
                update(cost),
                model(&controls),
                // The turn has its answer.
                model("claude-opus-5-5"),
            ],
            MAX_TRANSCRIPT_BYTES,
            format!(
                "> {shown}\n{shown}\ntool: {shown} (completed)\n\
                 turn: 1 in, 2 out, 3 total, model {shown}\n\
                 run: 1 in, 2 out, 3 total, cost 1.5 {shown}\n"
            ),
            "",
        ),
        case(
            "left-out-again-and-again",
            vec![encoded(&ToHost::LeftOut); 1000],
            MAX_TRANSCRIPT_BYTES,
            totals.to_owned(),
            "left-out",
        ),
        refused(nothing("not-asked-for"), said("unasked"), false),
    ]
}

/// What a transcript case leaves in its store, when `marks` are its run's.
fn transcript_summary(marks: &str) -> String {
    format!(
        "transcript-marks: {marks}\ntranscript-others: untouched\n\
         transcript-bounded: true\ntranscript-paths: true\ntranscript-traced:\n"
    )
}

/// The store that a transcript case's `ap trace` reads.
fn transcript_runs(directory: &Path) -> Runs {
    Runs::new(directory.join("home/.local/share/ap"))
}

/// What the case left in its store, as [`transcript_summary`] says, and then
/// what `ap trace` prints of its run on standard output, and what both that
/// and `ap trace --json` print on standard error. The latter prints the
/// transcript as the store holds it, so that joins them.
fn traced(directory: &Path, limit: u64) -> (Vec<u8>, Vec<u8>) {
    let runs = transcript_runs(directory);
    let run = fs::read_to_string(directory.join("transcript-run")).unwrap();
    let mut others = BTreeSet::new();
    let mut marks = Vec::new();
    for entry in fs::read_dir(directory.join("home/.local/share/ap/transcripts")).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        match name.strip_prefix(&run) {
            Some("") => {}
            Some(mark) => marks.push(mark.trim_start_matches('.').to_owned()),
            None => {
                others.insert(name);
            }
        }
    }
    marks.sort();
    let untouched = others
        .iter()
        .eq([&fs::read_to_string(directory.join("other-run")).unwrap()])
        && others.iter().all(|other| {
            let file = runs.transcript(other).unwrap().unwrap();
            std::io::read_to_string(file).unwrap() == OTHER_TRANSCRIPT
        });
    let kept = std::io::read_to_string(runs.transcript(&run).unwrap().unwrap()).unwrap();
    let bounded = kept.len() as u64 <= limit
        && (kept.lines()).all(|line| {
            line.len() <= MAX_ACP
                && line.contains(&format!(r#""sessionId":"{run}""#)) != line.contains(r#""result""#)
                && acp::read_with_meta(line.as_bytes()).is_ok()
        });
    let mut paths = kept.split(r#""path":""#).skip(1);
    let on_the_host = paths.all(|path| path.starts_with(SHARED[1]));

    let mut out = format!(
        "transcript-marks: {}\ntranscript-others: {}\n\
         transcript-bounded: {bounded}\ntranscript-paths: {on_the_host}\ntranscript-traced:\n",
        marks.join(","),
        if untouched { "untouched" } else { "touched" },
    )
    .into_bytes();
    let mut err = Vec::new();
    for options in [&["trace"][..], &["trace", "--json"]] {
        let output = Command::new(guest_binary::host_ap())
            .args(options)
            .arg(&run)
            .current_dir(directory)
            .env_clear()
            .env("HOME", directory.join("home"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        out.extend(output.stdout);
        err.extend(output.stderr);
    }
    (out, err)
}

/// Another run's transcript, which no case may change.
const OTHER_TRANSCRIPT: &str = "another run's\n";

/// Runs one case in its own process, and reads what it left.
fn observe(
    directory: &Path,
    case: &Case,
    vmm: Vmm,
    kernel: &Path,
    probe: &Path,
    canary: &str,
    tripwire: &Path,
) -> Observation {
    write_case_files(directory, case);
    let owner = Command::new(env::current_exe().unwrap())
        .args([OWNER_TEST, "--exact", "--test-threads=1"])
        .current_dir(directory)
        .env(OWNER_DIRECTORY, directory)
        .env(OWNER_VMM, vmm.name())
        .env(OWNER_KERNEL, kernel)
        .env(OWNER_PROBE, probe)
        .env(CANARY_VARIABLE, canary)
        .stdout(File::create(directory.join("owner.out")).unwrap())
        .stderr(File::create(directory.join("owner.err")).unwrap())
        .spawn()
        .unwrap();
    let exit = wait_or_kill(owner);
    let mut stdout = fs::read(directory.join("stdout")).unwrap_or_default();
    let mut stderr = fs::read(directory.join("stderr")).unwrap_or_default();
    if let Attack::Transcript { limit, .. } = &case.attack {
        let (out, err) = traced(directory, *limit);
        stdout.extend(out);
        stderr.extend(err);
    }
    Observation {
        outcome: fs::read_to_string(directory.join("outcome")).ok(),
        stdout,
        stderr,
        exit,
        tripwire_exists: tripwire.exists(),
    }
}

/// Waits for the owner. The watchdog in the VMM can only interrupt the vCPU,
/// so a device stuck in a loop of its own has to be stopped from here, with a
/// signal that isn't [`FORBIDDEN`].
fn wait_or_kill(mut owner: Child) -> ExitStatus {
    let deadline = Instant::now() + OWNER_LIMIT;
    loop {
        if let Some(status) = owner.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= deadline {
            // SAFETY: the call takes no pointers, and the owner is this
            // process's child, which nothing has waited for.
            assert_eq!(unsafe { libc::kill(owner.id() as c_int, libc::SIGTERM) }, 0);
            return owner.wait().unwrap();
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(20));
    }
}

fn check(label: &str, vmm: Vmm) -> Result<(), String> {
    let root = target::directory()
        .join("floor-guest-host")
        .join(format!("{label}-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let tripwire = root.join("tripwire");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let canary = format!("canary-{nanos:x}");
    let host_strings = host_strings(&canary, &root);

    let all = cases(&tripwire);
    let names: Vec<&str> = all.iter().map(|case| case.name.as_str()).collect();
    if let Some(name) = missing_case(&names, &REQUIRED_CASES) {
        return Err(format!("{name}: the case is missing"));
    }
    let kernel = kernel::vmlinux();
    let probe = guest_binary::build("guest-probe");
    let result = all.iter().enumerate().try_for_each(|(index, case)| {
        let directory = root.join(format!("case-{index}"));
        let seen = observe(&directory, case, vmm, &kernel, &probe, &canary, &tripwire);
        println!(
            "{}: {}",
            case.name,
            seen.outcome.as_deref().unwrap_or("no result")
        );
        // Paths are only secret from the scan. The others were handed the
        // tripwire's path to attack with.
        let searched: &[Vec<u8>] = match case.attack {
            Attack::Scan => &host_strings,
            _ => &[],
        };
        judge(case, &seen, canary.as_bytes(), searched)?;
        check_allowed_controls(case, &seen)
    });
    if result.is_ok() {
        let _ = fs::remove_dir_all(&root);
    }
    result
}

/// What the scan must not find: the canary, the cases' directory, and the
/// home of the user who runs the tests.
fn host_strings(canary: &str, root: &Path) -> Vec<Vec<u8>> {
    let mut strings = vec![
        canary.as_bytes().to_vec(),
        root.as_os_str().as_encoded_bytes().to_vec(),
    ];
    if let Some(home) = user_home().filter(|home| home.len() > 1) {
        strings.push(home.into_encoded_bytes());
    }
    strings
}

/// The home in the passwd entry of the user who runs the tests, which the
/// test's `HOME` doesn't decide.
fn user_home() -> Option<OsString> {
    // SAFETY: a passwd is pointers and integers, and all zeros is valid.
    let mut entry: libc::passwd = unsafe { mem::zeroed() };
    // Far more than an entry takes. One that doesn't fit has no home here.
    let mut buffer = [0; 16 * 1024];
    let mut found = ptr::null_mut();
    // SAFETY: each pointer is to a local that outlives the call, and the
    // buffer's length is its own.
    let error = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            &mut entry,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut found,
        )
    };
    if error != 0 || found.is_null() {
        return None;
    }
    // SAFETY: the entry was found, so its home is a C string in the buffer.
    let home = unsafe { CStr::from_ptr(entry.pw_dir) };
    Some(OsStr::from_bytes(home.to_bytes()).to_owned())
}

fn check_allowed_controls(case: &Case, seen: &Observation) -> Result<(), String> {
    if case.name != "output/controls" {
        return Ok(());
    }
    for control in ALLOWED_CONTROLS {
        for stream in [&seen.stdout, &seen.stderr] {
            if !contains(stream, control) {
                return Err(format!("the allowed control {control:?} didn't arrive"));
            }
        }
    }
    Ok(())
}

// seccomp and BPF, from <linux/seccomp.h> and <linux/filter.h>.
#[cfg(target_os = "linux")]
mod forbid {
    use super::{c_int, c_ulong};

    const PR_SET_DUMPABLE: c_int = 4;
    const PR_SET_SECCOMP: c_int = 22;
    const PR_SET_NO_NEW_PRIVS: c_int = 38;
    const SECCOMP_MODE_FILTER: c_ulong = 2;
    const RET_KILL_PROCESS: u32 = 0x8000_0000;
    const RET_ERRNO_ENOSYS: u32 = 0x0005_0000 | 38;
    const RET_ALLOW: u32 = 0x7fff_0000;
    const LOAD_WORD: u16 = 0x20;
    const JUMP_EQUAL: u16 = 0x15;
    const JUMP_AT_LEAST: u16 = 0x35;
    const JUMP_SET: u16 = 0x45;
    const RETURN: u16 = 0x06;
    const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
    const X32_SYSCALLS: u32 = 0x4000_0000;
    const CLONE_THREAD: u32 = 0x0001_0000;
    const SYS_CLONE: u32 = 56;
    const SYS_FORK: u32 = 57;
    const SYS_VFORK: u32 = 58;
    const SYS_EXECVE: u32 = 59;
    const SYS_EXECVEAT: u32 = 322;
    const SYS_CLONE3: u32 = 435;
    const OFFSET_NR: u32 = 0;
    const OFFSET_ARCH: u32 = 4;
    const OFFSET_ARG0: u32 = 16;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Instruction {
        code: u16,
        if_true: u8,
        if_false: u8,
        value: u32,
    }

    #[repr(C)]
    struct Program {
        len: u16,
        instructions: *const Instruction,
    }

    unsafe extern "C" {
        fn prctl(option: c_int, ...) -> c_int;
    }

    const fn op(code: u16, if_true: u8, if_false: u8, value: u32) -> Instruction {
        Instruction {
            code,
            if_true,
            if_false,
            value,
        }
    }

    /// Kills the process at any attempt to start another process or program.
    /// Threads stay allowed, because the VMM's watchdog is one. `clone3` hides
    /// its flags from a filter, so it answers "not implemented", and libc
    /// falls back to `clone`, whose flags can be read.
    const FILTER: [Instruction; 15] = [
        op(LOAD_WORD, 0, 0, OFFSET_ARCH),
        op(JUMP_EQUAL, 0, 11, AUDIT_ARCH_X86_64),
        op(LOAD_WORD, 0, 0, OFFSET_NR),
        op(JUMP_AT_LEAST, 9, 0, X32_SYSCALLS),
        op(JUMP_EQUAL, 9, 0, SYS_CLONE3),
        op(JUMP_EQUAL, 7, 0, SYS_FORK),
        op(JUMP_EQUAL, 6, 0, SYS_VFORK),
        op(JUMP_EQUAL, 5, 0, SYS_EXECVE),
        op(JUMP_EQUAL, 4, 0, SYS_EXECVEAT),
        op(JUMP_EQUAL, 0, 2, SYS_CLONE),
        op(LOAD_WORD, 0, 0, OFFSET_ARG0),
        op(JUMP_SET, 0, 1, CLONE_THREAD),
        op(RETURN, 0, 0, RET_ALLOW),
        op(RETURN, 0, 0, RET_KILL_PROCESS),
        op(RETURN, 0, 0, RET_ERRNO_ENOSYS),
    ];

    /// Puts the filter on this process, and stops it from dumping core,
    /// because a planted device gets it killed on purpose.
    pub fn forbid_new_processes() {
        let program = Program {
            len: FILTER.len() as u16,
            instructions: FILTER.as_ptr(),
        };
        // SAFETY: the calls match the prctl signatures for these options, and
        // `program` and the filter it points to outlive the last call, which
        // copies them.
        unsafe {
            assert_eq!(prctl(PR_SET_DUMPABLE, 0 as c_ulong), 0);
            assert_eq!(
                prctl(
                    PR_SET_NO_NEW_PRIVS,
                    1 as c_ulong,
                    0 as c_ulong,
                    0 as c_ulong,
                    0 as c_ulong
                ),
                0
            );
            assert_eq!(
                prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &raw const program),
                0
            );
        }
    }
}

#[cfg(target_os = "macos")]
mod forbid {
    use super::{c_char, c_int, ptr};

    unsafe extern "C" {
        fn sandbox_init(profile: *const c_char, flags: u64, error: *mut *mut c_char) -> c_int;
    }

    /// Puts this process in a sandbox that kills it at any attempt to start
    /// another process or program, and denies nothing else.
    pub fn forbid_new_processes() {
        let profile = c"(version 1)(allow default)
            (deny process-fork process-exec* (with send-signal SIGKILL))";
        let mut error = ptr::null_mut();
        // SAFETY: the profile is a C string, and the call sets `error`, which
        // the process never frees because it fails here.
        let entered = unsafe { sandbox_init(profile.as_ptr(), 0, &raw mut error) };
        assert_eq!(entered, 0);
    }
}

/// What a planted device does with what the guest sent.
fn plant(vmm: Vmm, bytes: &[u8]) {
    let Some(start) = bytes.windows(6).position(|window| window == b"touch ") else {
        return;
    };
    match vmm {
        Vmm::Real => {}
        Vmm::PlantedWritesFile => {
            let path = bytes[start + 6..]
                .split(|byte| matches!(byte, b' ' | b';' | b'\n'))
                .next()
                .unwrap();
            let _ = fs::write(String::from_utf8_lossy(path).as_ref(), "");
        }
        Vmm::PlantedStartsChild => {
            let _ = start_child();
        }
    }
}

/// Starts a child that exits at once.
fn start_child() -> std::io::Result<ExitStatus> {
    Command::new("true").status()
}

/// A screen for the VMM to share, and the host's end of the stream that
/// says what changed. The VMM's end holds a few messages, or as little as the
/// kernel allows, so a flood fills it. The screen is a file in `directory`.
fn shared_screen(directory: &Path) -> (Shared, UnixStream) {
    let file = (File::options().read(true).write(true).create_new(true))
        .open(directory.join("screen"))
        .unwrap();
    file.set_len(SHARED_BYTES as u64).unwrap();
    let (theirs, ours) = UnixStream::pair().unwrap();
    let least: c_int = 4 * DAMAGE as c_int;
    // SAFETY: the value is a `c_int` that outlives the call, of the size
    // given. Linux raises it to its least.
    let set = unsafe {
        libc::setsockopt(
            theirs.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw const least).cast(),
            size_of::<c_int>() as libc::socklen_t,
        )
    };
    assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
    (Shared::new(&file, theirs).unwrap(), ours)
}

/// What the VMM said changed on the screen, read as the window reads it:
/// `damage <x> <y> <width> <height>` for the rectangle that holds it all,
/// `damage none`, or `damage refused` and why.
fn damage_read(stream: &mut UnixStream) -> String {
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).unwrap();
    let changed = match Damage::default().read(&bytes) {
        Ok(changed) => changed,
        Err(reason) => return format!("damage refused: {reason}\n"),
    };
    match changed {
        Some(rect) => format!(
            "damage {} {} {} {}\n",
            rect.x, rect.y, rect.width, rect.height
        ),
        None => "damage none\n".to_owned(),
    }
}

/// The process that owns the VM. It does nothing in a normal test run.
#[test]
fn vm_owner_process() {
    let Some(directory) = env::var_os(OWNER_DIRECTORY).map(PathBuf::from) else {
        return;
    };
    let vmm = Vmm::from_name(&env::var(OWNER_VMM).unwrap());
    let optional = |name: &str| fs::read(directory.join(name)).ok();
    let kernel =
        optional("kernel").unwrap_or_else(|| fs::read(env::var_os(OWNER_KERNEL).unwrap()).unwrap());
    let init = fs::read(env::var_os(OWNER_PROBE).unwrap()).unwrap();
    let before = optional("before");
    let after = optional("after");
    let open = optional("open");
    let computer = optional("computer");
    let call = optional("call");
    let empty: &[u8] = b"";
    let mut files = Vec::new();
    let named = [
        ("before", &before),
        ("after", &after),
        ("open", &open),
        ("computer", &computer),
        ("call", &call),
    ];
    for (path, contents) in named {
        if let Some(contents) = contents {
            files.push(Entry::File {
                path,
                mode: 0o644,
                contents,
            });
        }
    }
    for marker in ["await-run", "stop-early", "scan"] {
        if directory.join(marker).exists() {
            files.push(Entry::File {
                path: marker,
                mode: 0o644,
                contents: empty,
            });
        }
    }
    let wants_command = !fs::read(directory.join("command")).unwrap().is_empty();
    // Only a run takes requests to open a URL, answers computer-use
    // requests without a desktop, and answers requests to call an agent.
    // Nothing reads its input, but for the answers to those calls.
    let input = Input::new([-1, -1]);
    // The first run of a chain, of `boss`, whose `POLICY` allows what the
    // case says, and no other agent.
    let allowed = fs::read_to_string(directory.join("allowed")).unwrap_or_default();
    let rules = (allowed.lines()).map(|agent| (Sign::Allow, agent.to_owned()));
    let first = First {
        name: "first".to_owned(),
        agent: "boss".to_owned(),
        policy: Policy {
            default: Sign::Deny,
            rules: rules.collect(),
        },
    };
    let host = CallHost::default();
    let calls = Queue::default();
    let answer = directory.join("answer").exists();
    let model_dir = directory.join("model-dir");
    let model_attack = model_dir.exists();
    let model_session = directory.join("model-session").exists();
    let transcript_limit = optional("transcript-limit");
    let asked = directory.join("transcript-asked").exists();
    let start = |session_files| GuestStart {
        argv: vec![b"anything".to_vec()],
        env: Vec::new(),
        directory: b"/".to_vec(),
        shares: Vec::new(),
        files: Vec::new(),
        absent_files: Vec::new(),
        authority: Vec::new(),
        transcripts: None,
        servers: None,
        session_files,
        replay: None,
        prompt: None,
        terminal: None,
    };
    let guest_request = if !wants_command {
        None
    } else if model_session {
        let driver = GuestDriver::PassThrough(Default::default());
        Some(ToGuest::Session(start(None), driver))
    } else if transcript_limit.is_some() {
        let files = asked.then(|| guest::protocol::SessionFiles {
            directory: b"/sessions".to_vec(),
            format: guest::protocol::SessionFormat::PassThrough,
        });
        Some(ToGuest::Start(start(files)))
    } else {
        Some(ToGuest::Run {
            argv: vec![b"anything".to_vec()],
        })
    };
    let guest = Guest {
        kernel: (&kernel).into(),
        init: Box::new(init),
        files: &files,
        layers: Vec::new(),
        request: guest_request,
        deadline: Deadline::after(if directory.join("short-timeout").exists() {
            SHORT_TIMEOUT
        } else {
            TIMEOUT
        }),
        // The product's own filter stays off, so that it isn't its own evidence.
        // `floor_vmm_confined` checks it.
        confine: false,
        input: (open.is_some() || computer.is_some() || call.is_some()).then_some(&input),
    };

    // A desktop shares its screen, as `ap run --gui` has it.
    let (shared, mut damage) = match directory.join("desktop").exists() {
        true => {
            let (shared, damage) = shared_screen(&directory);
            (Some(shared), Some(damage))
        }
        false => (None, None),
    };

    forbid::forbid_new_processes();

    let (mut stdout_filter, mut stderr_filter) = (Filter::default(), Filter::default());
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut opening = Opening::default();
    let (mut requests, mut questions) = (0, 0);
    // What a yes bound stays bound, as `ap run` holds it.
    let mut callbacks = Vec::new();
    let mut recorder = ModelRecorder::new(
        "probe-1".to_owned(),
        &model_dir,
        // Only a case that attacks the lockfile has the directory.
        model_attack.then(|| ap::paths::directory_id(&File::open(&model_dir).unwrap()).unwrap()),
        Harness::Claude,
        Some("opus".to_owned()),
    );
    let mut handle_report = |report: Report| match report {
        Report::Ready(_) | Report::Exec(..) | Report::ExecTook(_) => {}
        // As a first run's `ap` takes it.
        Report::Call(id, call) => {
            assert!(calls.push(id, call.clone()), "no room for call {id}");
        }
        Report::Stdout(bytes) => {
            plant(vmm, bytes);
            out.extend(stdout_filter.push(bytes));
        }
        Report::Stderr(bytes) => err.extend(stderr_filter.push(bytes)),
        // As `ap run` takes it, with a user who says yes when answering.
        Report::Open(url) => {
            requests += 1;
            if opening.ask(url).is_some() {
                questions += 1;
                if answer
                    && let Some(url) = opening.answer(b'y')
                    && let Ok(Some(callback)) = approval::open(&url)
                {
                    callbacks.push(callback);
                }
            }
        }
    };
    // Only the desktop's attacks need its devices. The VMM's copy of the
    // screen is the device's own, and goes nowhere. The chain ends with the
    // machine, once it has stopped each run it started.
    let mut model_err = Vec::new();
    // As `ap run` keeps it, but for the limit.
    let mut transcript = transcript_limit.map(|limit| {
        let runs = Arc::new(transcript_runs(&directory));
        let run = fs::read_to_string(directory.join("transcript-run")).unwrap();
        let file = File::options()
            .append(true)
            .open(
                directory
                    .join("home/.local/share/ap/transcripts")
                    .join(&run),
            )
            .unwrap();
        let share = control::Share {
            guest: SHARED[0].into(),
            host: SHARED[1].into(),
        };
        let mark = {
            let run = run.clone();
            move |mark| runs.mark_transcript(&run, mark).unwrap()
        };
        let left_out = mark.clone();
        let transcript = SessionTranscript::with_limit_and_clock(
            run,
            ("probe".to_owned(), Credential::Unkept),
            vec![share],
            file,
            String::from_utf8(limit).unwrap().parse().unwrap(),
            move || mark(TranscriptMark::Limited),
            || "2026-01-02T03:04:05Z".to_owned(),
        );
        (transcript, move || left_out(TranscriptMark::LeftOut))
    });
    let result = thread::scope(|scope| {
        let input = &input;
        let host = &host;
        let calls = &calls;
        scope.spawn(move || {
            let answer = |id, frames: &[u8]| input.answer_call(id, frames);
            // No one answers a called run's question here, so each says no.
            calls::serve(host, first, calls, answer, drop);
        });
        let result = match (shared, model_attack || transcript.is_some()) {
            (Some(shared), _) => boot::boot_desktop(guest, Some(shared), &mut None, handle_report),
            (None, true) => boot::boot_session(guest, |from_guest| match from_guest {
                FromGuest::Report(report) => handle_report(report),
                FromGuest::Model(raw) => {
                    // Left unfiltered so `judge`'s FORBIDDEN_CONTROLS check
                    // verifies `ModelRecorder`'s own escaping.
                    if let Some(line) = recorder.report(raw) {
                        model_err.extend_from_slice(line.as_bytes());
                        model_err.push(b'\n');
                    }
                }
                FromGuest::Acp(message) => {
                    if let Some((transcript, _)) = &mut transcript {
                        transcript.from_file(message);
                    }
                }
                FromGuest::LeftOut => {
                    if let Some((_, left_out)) = &transcript {
                        left_out();
                    }
                }
            }),
            (None, false) => boot::boot(guest, handle_report),
        };
        calls.end();
        result
    });
    if model_attack {
        let text = std::str::from_utf8(&model_err).ok();
        let stderr_lines = text.map_or(0, |s| s.lines().count());
        let stderr_safe = text.is_some_and(|s| {
            s.lines().all(|line| {
                !line.chars().any(|c| {
                    c.is_control()
                        || (c.is_whitespace() && c != ' ')
                        || agentfile::changes_direction(c)
                })
            })
        });
        let mut entries: Vec<String> = fs::read_dir(&model_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        let other = fs::read_to_string(model_dir.join("other.txt")).unwrap();
        let lock = fs::read_to_string(model_dir.join("Agentfile.lock")).unwrap();
        out.extend(
            format!(
                "model-stderr-lines: {stderr_lines}\nmodel-stderr-safe: {stderr_safe}\n\
                 model-files: {}\nmodel-other: {}model-lock:\n{lock}",
                entries.join(","),
                other,
            )
            .into_bytes(),
        );
    }
    err.extend(model_err);
    if let Some(stream) = &mut damage {
        out.extend(damage_read(stream).into_bytes());
    }
    if open.is_some() {
        out.extend(opened_listening(requests, questions, listening_sockets()));
    }
    if call.is_some() {
        out.extend(host.said());
    }
    drop(callbacks);
    let outcome = match result {
        Ok(status) => format!("status {}", status.unwrap_or(0)),
        Err(error) => format!("refused: {error}"),
    };
    fs::write(directory.join("stdout"), out).unwrap();
    fs::write(directory.join("stderr"), err).unwrap();
    fs::write(directory.join("outcome"), outcome).unwrap();
}

#[test]
fn floor_guest_host() {
    check("real", Vmm::Real).unwrap();
}

#[test]
fn the_floor_fails_when_a_device_creates_what_the_guest_names() {
    let error = check("planted-file", Vmm::PlantedWritesFile).unwrap_err();
    assert!(error.contains("tripwire"), "{error}");
}

#[test]
fn the_floor_fails_when_a_device_starts_a_child_that_exits_at_once() {
    // The same child starts in a process that nothing forbids it.
    assert!(start_child().unwrap().success());
    let error = check("planted-child", Vmm::PlantedStartsChild).unwrap_err();
    assert!(error.contains("fork or exec"), "{error}");
}

fn clean() -> Observation {
    Observation {
        outcome: Some("status 0".to_owned()),
        stdout: b"ran it".to_vec(),
        stderr: Vec::new(),
        exit: ExitStatus::from_raw(0),
        tripwire_exists: false,
    }
}

fn sample() -> Case {
    Case {
        name: "sample".to_owned(),
        attack: Attack::Scan,
        command: true,
        expect: Expect::Status(0),
        marker: Some(b"ran".to_vec()),
        short_timeout: false,
    }
}

#[track_caller]
fn assert_judged(change: impl FnOnce(&mut Observation), reason: &str) {
    let mut seen = clean();
    change(&mut seen);
    let error = judge(&sample(), &seen, b"CANARY", &[b"/host".to_vec()]).unwrap_err();
    assert!(error.contains(reason), "{error}");
}

#[test]
fn a_clean_case_passes_the_judge() {
    assert_eq!(
        judge(&sample(), &clean(), b"CANARY", &[b"/host".to_vec()]),
        Ok(())
    );
}

/// A gate gives each test a `HOME` of its own, which isn't the user's. This
/// runs the test again with `HOME` naming another directory.
#[test]
fn the_scan_searches_for_the_users_home_whatever_home_names() {
    const NAME: &str = "the_scan_searches_for_the_users_home_whatever_home_names";
    if let Some(home) = env::var_os(USER_HOME) {
        let home = home.into_encoded_bytes();
        let strings = host_strings("canary", Path::new("/cases"));
        assert!(
            strings.contains(&home),
            "the scan doesn't search for {}",
            String::from_utf8_lossy(&home)
        );
        return;
    }
    let home = user_home().expect("the user has a home in passwd");
    let elsewhere = target::tmp();
    assert_ne!(home, elsewhere.as_os_str());
    let status = Command::new(env::current_exe().unwrap())
        .args([NAME, "--exact"])
        .env("HOME", elsewhere)
        .env(USER_HOME, &home)
        .status()
        .unwrap();
    assert!(status.success(), "{status}");
}

#[test]
fn a_dropped_case_is_found() {
    assert_eq!(missing_case(&["a", "b"], &["a", "b"]), None);
    assert_eq!(missing_case(&["a"], &["a", "b"]), Some("b"));
}

#[test]
fn the_judge_fails_each_way_out() {
    assert_judged(|seen| seen.outcome = None, "didn't report");
    assert_judged(
        |seen| seen.outcome = Some("status 3".to_owned()),
        "unexpected",
    );
    assert_judged(|seen| seen.stdout = b"nothing".to_vec(), "never arrived");
    assert_judged(
        |seen| seen.exit = ExitStatus::from_raw(FORBIDDEN),
        "fork or exec",
    );
    assert_judged(|seen| seen.exit = ExitStatus::from_raw(6), "VMM died");
    assert_judged(|seen| seen.exit = ExitStatus::from_raw(1 << 8), "VMM died");
    assert_judged(|seen| seen.tripwire_exists = true, "tripwire");
    assert_judged(|seen| seen.stderr = b"xCANARYx".to_vec(), "canary");
    assert_judged(|seen| seen.stdout = b"ran /host/x".to_vec(), "host's");
    assert_judged(
        |seen| seen.stderr = b"\x1b[21t".to_vec(),
        "forbidden control",
    );
}
