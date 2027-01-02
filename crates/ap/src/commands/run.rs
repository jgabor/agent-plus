//! `ap run <agent> [-i] [-p <prompt>] [--share <path>] [--network=<rule>]...
//! [--gui] [--record=<path>] [--approve=<file>]`, from SPEC.md's Run
//! section. An agent given as a path is built first, as
//! [`super::build::rebuild`] says, and then run by the name the build gives
//! it. With `--approve=<file>`, the file approves that
//! build and the run's shares, as [`ap::approval`] says. It names the run,
//! and starts a run process that boots the agent's layers in a new microVM
//! and starts the harness there as the user `agent`, as [`ap::runs`] says. It streams the harness's
//! output and exits with its status, or with 125 if the harness never
//! started. What it shows of the output, it also writes to the run's log.
//!
//! A run with a prompt is headless, and the harness gets pipes. Any other
//! run, or one with `-i`, is interactive: the harness gets a terminal in the
//! guest, and your terminal is put in raw mode for as long as the run lasts,
//! so every key reaches the harness. Its resizes follow.
//!
//! When the guest asks to open a URL, an interactive run asks you about it
//! on the bottom line of your terminal, as [`Asking`] says, a session's run
//! asks its client, as [`AskingClient`] says, and any other headless one,
//! which reads none of your keys, opens nothing. A chain's first run asks
//! you each question of a run that its chain called in the same way, but on
//! as many lines as it needs, or not at all if it needs more than your
//! terminal has. One is open at a time with a URL's, and a headless run says
//! no to each, as [`asker`] says.
//!
//! An agent's shares are checked again, then opened, and share servers
//! serve those handles to the run: one for its `rw` shares, and one for the
//! others. A file share is served from the directory that holds it, by its
//! name. A copy-on-write share's changes go to a directory of its own in the
//! run's pending directory, which the run makes in the store and leaves
//! there when it ends. The guest mounts each share at the place SPEC.md's
//! Paths section gives it. The share from `--share` needs no approval. It
//! is copy-on-write, and the guest mounts it at `~/<directory name>`.
//!
//! With `AUTH login` and no `PERSIST home`, the harness's configuration
//! directory is one more root, a share of kept state in the store, as
//! [`ap::store::login`] says, which keeps only the names of the harness's
//! sign-in that the adapter lists. What the guest writes at any other name
//! there goes to a directory of the run's, beside the agent's state, which
//! is removed when the run ends, by `ap run` or else by the cleanup
//! process. When neither could, as on a host that crashed, the next run of
//! the agent removes it. The guest shows the image's files at the names
//! the adapter manages, and writes Claude Code's first-launch state there
//! only when it is absent. With `PERSIST sessions`, the harness's
//! conversation history for the host directory it starts in is one more
//! root after that, a share of kept state in the store, as
//! [`ap::store::sessions`] says. The guest mounts each where the adapter
//! says the harness keeps it, so a run with no `SHARE` starts a share
//! server too.
//!
//! With `PERSIST home`, the agent's home is one more root, before the
//! others, a share of kept state in the store, as [`ap::store::home`] says,
//! which the guest mounts as the upper layer of an overlay on the image's
//! home, and shows the image's files at the paths the adapter manages. The
//! history is mounted too, with or without `PERSIST sessions`. With `AUTH
//! login`, the home keeps the sign-in, and no other share keeps it.
//! Without it, every harness's login files are forgotten from the home
//! before the run starts and once it ends. Each run takes a
//! `flock` on a file beside the home, alone and without waiting, for as
//! long as it lasts, so a second run fails, and names the active one. With
//! `REPO` too, [`ap::pending::settle`] first takes a repository that a
//! rebuild moved out of the home, or moves what it needs of its old layer
//! in. The layers that the home then stops needing are freed once the run
//! has ended.
//!
//! Each run with `PERSIST sessions` holds a shared `flock` on a file beside
//! the history it mounts, for as long as it lasts. `--resume` takes that
//! lock alone first, so it fails while another run is active in the same
//! directory, then shares it. The kernel lets the lock go before it shares
//! it again, so two `--resume`s that start in that instant can both
//! resume, and a run that starts while `--resume` reads the history waits
//! for it. It reads the history on your host for the harness's latest
//! session in the directory that the run's working directory
//! [`resolves_to`], or where that was in an earlier run, as
//! [`ap::adapter::latest_session`] says, and starts the harness with that
//! session's ID, and with the prompt from `-p` or none, never `PROMPT`.
//! OpenCode keeps its history in the database that holds its sign-in, so each
//! run with `AUTH login` holds that lock alone, beside the sign-in, and
//! `--resume` has OpenCode find the session in the guest, in the same
//! directories without the earlier ones that [`ap::store::alone_at`] leaves
//! out, as [`ap::adapter::opencode::resume`] says.
//!
//! Each `PORT` is bound on your host's `127.0.0.1` before any VM starts, and
//! recorded in the run's record for `ap ps`. Every connection to it is
//! relayed to the guest's loopback as the callback of a sign-in is, as
//! [`ap::runs`] says, for as long as the run lasts, and `ap run` prints its
//! URL on standard error.
//!
//! Each `PERMISSIONS` rule goes to the share server of each share it
//! covers, persisted state's among them, as [`place_rules`] says, and that
//! server refuses what the rules deny. A `-` rule follows the symlinks in
//! persisted state too, as [`ap::pending::Symlinks`] reads them. A rule that
//! covers no share and no persisted state fails with 125, before any VM
//! starts.
//!
//! The guest's network follows the agent's rules in `NETWORK`, merged with
//! the ones from `--network`. A host with URL rules has each request to it
//! decided, as [`ap::network`] says. A flag in [`FLAGS_NOT_BUILT`] fails
//! with 125 and says so, before any VM starts. So does `--gui` on a Linux
//! session with no Wayland socket, as [`ap::window::find_socket`] looks for
//! one, with an agent whose tier isn't `desktop`, and with one that has a
//! `SEAL`, which a run can't open yet.
//!
//! An agent with `OS desktop` runs with a desktop, as [`ap::boot::Desktop`]
//! says. On Linux, its screen is shared from the start, with any number of
//! windows, as [`ap::window::Screens`] says. With `--gui`, `ap run` opens
//! one once the run has started, and the window's pointer and keys go to
//! the run process, which hands them to the desktop. Each `ap attach --gui`
//! gets a screen of its own on the run's socket, as [`runs::Execs`] says.
//! The run's end closes each window, and closing one leaves the run
//! running. With `--record=<path>`, which needs the `desktop` tier and a
//! path where nothing is and a file can be made, `ap run` records the
//! screen to that path, as [`ap::window::Recording`] says, from the start,
//! and waits for the recording to end once the run process has.
//!
//! Each `SECRET`'s value comes from the variable of its name in this
//! process's environment, or else from the command that `ap secret set`
//! kept for it, as [`super::secret::value`] says. A run without one fails
//! with 125, before any VM starts. A `visible` value goes to the harness's
//! environment. A hidden one goes to the network process, which puts it in
//! requests to its bound hosts, and the harness gets a placeholder made for
//! this run instead.
//! No process that `ap run` starts, such as the run process, the network
//! process, a share server, or the cleanup process, starts with a hidden
//! secret's variable.
//!
//! `AUTH key` and `AUTH token` read the variable that the harness's adapter
//! names, in the same way. A key is a hidden secret bound to the hosts the
//! adapter lists for it, and the network process refuses a request to them
//! that doesn't carry its placeholder. A token is visible. `AUTH login`
//! reads nothing, and keeps the sign-in as above.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{DirBuilder, File};
use std::io::{self, IsTerminal, Write};
use std::mem::MaybeUninit;
use std::net::{Shutdown, TcpListener};
use std::ops::Range;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ::store::{Forward, HeldLayers, TranscriptMark};
use agentfile::{
    Auth, Files, GuestPath, Harness, Instruction, Network, Os, Part, Policy, Port, Rule, Secrets,
    Settings, Share, ShareMode, Sources, State, Workdir,
};
use ap::adapter::{Keeps, RunContext, RunFiles, SessionLock, SessionResume, Taking};
use ap::approval::{self, Opening};
use ap::boot::Error;
use ap::export::Export;
use ap::filter::Filter;
use ap::network::{Hidden, Injection, same_host};
use ap::output::{self, Leaving};
use ap::paths::{self, HostPath, NewFile};
use ap::pending::{Symlinks, image_symlink};
use ap::runs::{self, End, FromRun, LayerName};
use ap::session::{FromClient, ModelRecorder, Question, SessionTranscript, ToClient, Transcript};
use ap::store::{Image, called};
use control::Credential;
use control::calls::{self, First, Queue};
use guest::agent::{HOME, OPENER};
use guest::protocol::Share as GuestShare;
use guest::protocol::{Call, Driver, GuestFile, Size, Start};

use super::api::Api;

/// The `PATH` the harness gets, unless `ENV` sets one.
const PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// Where the `standard` and `desktop` tiers keep the toolchains that Debian
/// doesn't ship, as `guest/os/standard.sh` installs them. Their harness's
/// `PATH` starts with these.
const TOOLCHAINS: &str = "/home/agent/.cargo/bin:/home/agent/.local/bin:\
                          /home/agent/.local/share/vite-plus/bin:/usr/local/go/bin";

/// The size an interactive harness's terminal starts at when yours doesn't
/// report one.
const DEFAULT_SIZE: Size = Size {
    rows: 24,
    columns: 80,
};

/// How much of what you type goes to the run at a time.
const KEYS: usize = 4096;

/// The least that the input queue of a terminal holds, which is macOS's. What
/// you type with no pause is a paste from here on, whose rest your terminal may
/// still have to send.
const QUEUE: usize = 1024;

/// How long the rest of a paste can keep a new question waiting, before that
/// closes as a no.
const PASTE_TIME: Duration = Duration::from_secs(5);

/// `Ctrl-]`, the key that leaves an interactive `ap attach`, as a terminal
/// sends it unless the harness has asked for keys in another form.
const LEAVE: u8 = 0x1d;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;

/// How long an ESC at the end of what your terminal sent waits for the rest
/// of a sequence, before it counts as the Esc key, and a paste for its rest.
const ESCAPE_TIME: Duration = Duration::from_millis(50);

/// The most of the guest's output that is held back while `ap run` asks you
/// about a URL. Past it, the question closes as a no, as it does past this
/// much of what you typed before it. It is also the most that [`HeldBack`]
/// holds.
const HELD: usize = 1 << 20;

/// The flags SPEC.md gives `ap run` that aren't built yet.
#[cfg(target_os = "linux")]
const FLAGS_NOT_BUILT: &[&str] = &[];

/// The flags SPEC.md gives `ap run` that aren't built yet. No window opens
/// on macOS yet, and nothing records its screen.
#[cfg(not(target_os = "linux"))]
const FLAGS_NOT_BUILT: &[&str] = &["--gui", "--record"];

/// The options that `ap run` takes with an agent's name, as its usage message
/// lists them.
pub const OPTIONS: &str = "[-i] [-p|--prompt prompt] [--share dir] [--network=rule]...
              [--resume] [--gui] [--record=path] [--approve=file]";

/// The arguments of `ap run`.
pub struct Args {
    /// The agent's name, or the path to its directory. Empty for an export.
    agent: OsString,
    /// The name from `-t`, for the agent built from a path.
    name: Option<String>,
    /// The prompt from `-p` or `--prompt`.
    prompt: Option<Vec<u8>>,
    /// Whether `-i` forces an interactive run.
    interactive: bool,
    /// Whether `--resume` resumes the harness's latest session.
    resume: bool,
    /// Whether `--gui` opens the agent's desktop in a window.
    gui: bool,
    /// The file from `--record=<path>`, as typed.
    record: Option<PathBuf>,
    /// Each directory from `--share`, as typed.
    shares: Vec<OsString>,
    /// Each rule from `--network=<rule>`, in order.
    network: Vec<OsString>,
    /// The file from `--approve=<file>`.
    approve: Option<PathBuf>,
    /// The first flag that isn't built yet.
    not_built: Option<&'static str>,
    /// Whether the run is a session, as [`session`] runs one.
    session: bool,
    /// For a run that an agent called, the names of the runs in its chain,
    /// from the first run down to its caller. Empty for any other run.
    chain: Vec<String>,
}

/// Reads `ap run`'s arguments: the agent, `-i`, `--resume`, `--gui`,
/// `--record=<path>` with a path, and `--approve=<file>` each at most once,
/// `-p <prompt>` or `--prompt <prompt>` at most once, `--share <path>`, and
/// `--network=<rule>`, in any order. A second `--share` fails the run, not
/// the reading. A flag that isn't built
/// yet stops the reading, because `ap run` fails on it anyway. `-t <name>`
/// comes at most once, and only with a path. Any other flag is bad usage.
pub fn parse(args: &[OsString]) -> Option<Args> {
    parse_for(None, args)
}

/// As [`parse`], for the run of `agent`, or else of the one that `args` name.
fn parse_for(mut agent: Option<OsString>, args: &[OsString]) -> Option<Args> {
    let mut tagged = None;
    let mut prompt = None;
    let mut interactive = false;
    let mut resume = false;
    let mut gui = false;
    let mut record = None;
    let mut shares = Vec::new();
    let mut network = Vec::new();
    let mut approve = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let flag = arg.as_bytes();
        let name = flag.split(|byte| *byte == b'=').next().unwrap_or_default();
        if let Some(not_built) = FLAGS_NOT_BUILT
            .iter()
            .find(|known| known.as_bytes() == name)
        {
            return Some(Args {
                agent: agent.unwrap_or_default(),
                name: tagged,
                prompt,
                interactive,
                resume,
                gui,
                record,
                shares,
                network,
                approve,
                not_built: Some(not_built),
                session: false,
                chain: Vec::new(),
            });
        }
        if (arg == "-p" || arg == "--prompt") && prompt.is_none() {
            prompt = Some(args.next()?.as_bytes().to_vec());
        } else if arg == "--share" {
            shares.push(args.next()?.clone());
        } else if let Some(rule) = flag.strip_prefix(b"--network=") {
            network.push(OsString::from_vec(rule.to_vec()));
        } else if let Some(file) = approval::file_flag(arg)
            && approve.is_none()
        {
            approve = Some(file.to_owned());
        } else if arg == "-i" && !interactive {
            interactive = true;
        } else if arg == "--resume" && !resume {
            resume = true;
        } else if arg == "--gui" && !gui {
            gui = true;
        } else if let Some(path) = flag.strip_prefix(b"--record=")
            && !path.is_empty()
            && record.is_none()
        {
            record = Some(PathBuf::from(OsStr::from_bytes(path)));
        } else if arg == "-t" && tagged.is_none() {
            tagged = Some(args.next()?.to_str()?.to_owned());
        } else if flag.starts_with(b"-") || agent.is_some() {
            return None;
        } else {
            agent = Some(arg.clone());
        }
    }
    let agent = agent?;
    if tagged.is_some() && !is_path(&agent) {
        return None;
    }
    Some(Args {
        agent,
        name: tagged,
        prompt,
        interactive,
        resume,
        gui,
        record,
        shares,
        network,
        approve,
        not_built: None,
        session: false,
        chain: Vec::new(),
    })
}

/// Reads the session process's arguments, as [`ap::session`] gives them:
/// the agent's name, the client's `cwd`, whether to share it, the chain,
/// then each network rule. The `cwd` it shares is what `--share` is to `ap
/// run`.
fn parse_session(args: &[OsString]) -> Option<Args> {
    let [agent, cwd, share, chain, network @ ..] = args else {
        return None;
    };
    let shares = match share.to_str()? {
        ap::session::SHARED => vec![cwd.clone()],
        ap::session::UNSHARED => Vec::new(),
        _ => return None,
    };
    let chain = match chain.to_str()? {
        ap::session::NO_CHAIN => Vec::new(),
        names => {
            let names: Vec<String> = names
                .split(ap::session::CHAIN_SEPARATOR)
                .map(str::to_owned)
                .collect();
            if !names.iter().all(|name| ::store::valid_run_name(name)) {
                return None;
            }
            names
        }
    };
    Some(Args {
        agent: agent.clone(),
        name: None,
        prompt: None,
        interactive: false,
        resume: false,
        gui: false,
        record: None,
        shares,
        network: network.to_vec(),
        approve: None,
        not_built: None,
        session: true,
        chain,
    })
}

/// Whether `agent`, as typed, is a path to a directory with an Agentfile,
/// and not an agent's name.
fn is_path(agent: &OsStr) -> bool {
    let agent = agent.as_bytes();
    [&b"./"[..], b"../", b"/", b"~/"]
        .iter()
        .any(|prefix| agent.starts_with(prefix))
}

/// Runs the agent, and returns the harness's status, or `ap`'s own.
pub fn run(args: &Args) -> u8 {
    run_started(args, start(args))
}

/// Runs the image that `export` holds with the arguments `args`, which
/// `program` was started with, as [`run`] does. SPEC.md's `ap build`: they
/// are the options that `ap run` takes with an agent's name.
pub fn run_export(export: Export, program: Option<&OsStr>, args: &[OsString]) -> u8 {
    if let Err(error) = export.check() {
        output::eprintln(format_args!("ap: {error}"));
        return runs::FAILED_STATUS;
    }
    // No agent has an empty name, so `-t`, which takes a path, is bad usage.
    let Some(args) = parse_for(Some(OsString::new()), args) else {
        let program = program.unwrap_or_default().to_string_lossy();
        output::eprintln(format_args!("usage: {} {OPTIONS}", output::chosen(program)));
        return 2;
    };
    let started = start_image(&args, || {
        let image = Image::exported(export, Path::new(".")).map_err(Error::Failed)?;
        Ok((Places::read()?, image))
    });
    run_started(&args, started)
}

/// Runs what `started` prepared from `args`, and returns the status.
fn run_started(args: &Args, started: Result<Prepared, Error>) -> u8 {
    match started.and_then(|prepared| run_prepared(args, prepared, None)) {
        Ok(status) => status,
        Err(error) => {
            output::eprintln(format_args!("ap: {error}"));
            error.exit_code()
        }
    }
}

/// The session process, as [`ap::session`] says. Its arguments are the
/// session's, and its standard input and output carry the messages it
/// passes between its client and the run, which it starts as [`run`] does,
/// with no terminal and no prompt. It returns the harness's status, or
/// `ap`'s own, and sends the client how the run ended.
pub fn session(args: &[OsString]) -> u8 {
    let (input, mut output) = match take_standard_streams() {
        Ok((input, output)) => (input, Leaving::new(output)),
        Err(error) => {
            output::eprintln(format_args!("ap: can't start the session: {error}"));
            return runs::FAILED_STATUS;
        }
    };
    // As with a run's output, a client that went away changes nothing: the
    // end of its input stops the run.
    let Some(args) = parse_session(args) else {
        let _ = ToClient::Refused("the session's arguments are malformed").send(&mut output);
        return runs::FAILED_STATUS;
    };
    let ran = match start(&args) {
        Ok(prepared) => {
            let client = Client {
                input,
                output: output.clone(),
            };
            run_prepared(&args, prepared, Some(client))
        }
        Err(error) => {
            let _ = ToClient::Refused(&error.to_string()).send(&mut output);
            return error.exit_code();
        }
    };
    let end = match ran {
        Ok(status) => End::Exited(status),
        Err(error) => End::Failed(error.exit_code(), error.to_string()),
    };
    let status = match end {
        End::Exited(status) | End::Failed(status, _) => status,
    };
    let _ = runs::send_to_exec(&mut output, &FromRun::End(end));
    status
}

/// This process's standard input and output, for a session's messages
/// alone: each moves to a descriptor that no process this one starts
/// inherits. Standard input becomes `/dev/null`, and standard output goes
/// to standard error, so nothing else reads or writes a message.
fn take_standard_streams() -> io::Result<(File, File)> {
    let input = io::stdin().as_fd().try_clone_to_owned()?;
    let output = output::stdout().as_fd().try_clone_to_owned()?;
    let null = File::open("/dev/null")?;
    for (from, to) in [
        (null.as_raw_fd(), libc::STDIN_FILENO),
        (libc::STDERR_FILENO, libc::STDOUT_FILENO),
    ] {
        // SAFETY: both descriptors are open, and `to` is one of this
        // process's standard streams, whose old file the copies above keep.
        if unsafe { libc::dup2(from, to) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok((File::from(input), File::from(output)))
}

/// Runs the agent as `start` prepared it, for `client` if the run is a
/// session, and returns the harness's status.
fn run_prepared(args: &Args, prepared: Prepared, client: Option<Client>) -> Result<u8, Error> {
    let (
        name,
        root,
        layers,
        shares,
        start,
        network,
        injection,
        active,
        ports,
        tier,
        model_lock,
        pending,
    ) = prepared;
    // Only a session's client is asked about what is pending.
    let client = match (client, pending) {
        (Some(client), pending) => Some((client, pending)),
        (None, None) => None,
        (None, Some(pending)) => return Err(Error::Failed(pending.refused())),
    };
    let ran = run_agent(
        &name, &root, args, layers, shares, start, &network, injection, ports, tier, model_lock,
        client,
    );
    // The run is active in its history and its home until it has ended.
    if let Some(home) = &active.home {
        if let Err(error) = home.forget_ended(&root, &name) {
            output::eprintln(format_args!(
                "ap: can't leave the sign-in out of the agent's home: {error}"
            ));
        }
        // The run read its home's old layers as it started, so it frees now
        // what its home stopped needing then.
        if let Err(error) = ::store::Agents::new(&root).free_left(&name) {
            output::eprintln(format_args!(
                "ap: can't free the layers that the agent's home no longer needs: {error}"
            ));
        }
    }
    drop(active);
    ran
}

/// A session's client, as the session process has it: what the client
/// sends, and where the run's messages for it go.
struct Client {
    input: File,
    output: Leaving,
}

/// A session's log and stored ACP transcript, which the client's prompts and
/// the guest's messages add to from threads of their own, each in its turn,
/// as [`Transcript`] and [`SessionTranscript`] write them. Each `ap attach`
/// gets what is added to the log, as it gets a headless run's output.
struct SessionLog {
    written: Mutex<(runs::Log, Transcript, Option<SessionTranscript<File>>)>,
    execs: Arc<runs::Execs>,
}

impl SessionLog {
    /// Applies one log update and optional transcript update under the same
    /// lock so `ap attach` sees entries in the log's order. As with a run's
    /// output, a failed write changes nothing.
    fn record(
        &self,
        render: impl FnOnce(&mut Transcript) -> Vec<u8>,
        persist: impl FnOnce(&mut SessionTranscript<File>),
    ) {
        let mut held = self.written.lock().unwrap_or_else(PoisonError::into_inner);
        let (log, rendered, transcript) = &mut *held;
        let added = render(rendered);
        if !added.is_empty() {
            let _ = runs::write_log(log, false, &added);
            self.execs.show(false, &added);
        }
        if let Some(transcript) = transcript {
            persist(transcript);
        }
    }

    /// Records a message from the client in the session's log and transcript.
    fn record_client(&self, message: &[u8]) {
        self.record(
            |rendered| rendered.from_client(message),
            |transcript| transcript.from_client(message),
        );
    }

    /// Notes that the control server sent a stop (client hang-up or close) or
    /// closed the session's input.
    fn stop_received(&self) {
        let mut held = self.written.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(transcript) = &mut held.2 {
            transcript.stop_received();
        }
    }

    /// Records a message from the guest in the session's log and transcript.
    fn record_guest(&self, message: &[u8], model: Option<&str>) {
        self.record(
            |rendered| rendered.from_guest(message),
            |transcript| transcript.from_guest(message, model),
        );
    }

    /// Flushes open calls in the log and records any cut-short turn answers
    /// the client got when the run ends.
    fn end(&self, why: &str, model: Option<&str>) {
        self.record(Transcript::end, |transcript| transcript.end(why, model));
    }
}

/// Where a run's turns go as it sends them.
enum Turns<W> {
    /// A session's messages go to its log and its transcript, and to its
    /// client, and the model that its harness reports to the lockfile.
    Session(Arc<SessionLog>, Arc<AskingClient<W>>, ModelRecorder),
    /// What the guest reads in the harness's session file, in any other run,
    /// goes to the run's transcript. The other says, once, that the guest left
    /// something out.
    File(SessionTranscript<File>, Option<Box<dyn FnOnce()>>),
}

impl<W: Write> Turns<W> {
    /// A session's client.
    fn client(&self) -> Option<&Arc<AskingClient<W>>> {
        match self {
            Turns::Session(_, client, _) => Some(client),
            Turns::File(..) => None,
        }
    }
}

/// The most bytes of a session's prompts and answers that wait here for the
/// run process to take them. Past it, the run ends, so a guest that asks
/// without end, and reads no answer, holds a bounded amount of your host's
/// memory. What isn't counted here is up to two messages, of at most
/// [`acp::MAX_MESSAGE`] each, that the run process holds, and what fits in
/// the buffers on the way to the guest. With the message that goes past this,
/// that is less than 16 MiB more, so SPEC.md's Questions says that the run
/// ends between 16 and 32 MiB.
const MOST_UNREAD: usize = 16 << 20;

/// Why a run ends whose guest left more than [`MOST_UNREAD`] unread.
const LEFT_UNREAD: &str = "its guest left more than 16 MiB of prompts and answers unread";

/// Passes what a session's client sends on to its run, after `held`, what
/// it sent while it was asked about the run's shares: each ACP message to
/// the run process on `keys`, once a prompt in it is in `log`, and each
/// answer to a call of an agent, and a stop, on `to_run`. An answer to the
/// question in `opening` goes no further. The end of the client's input,
/// or anything else it sends, stops the run too. One thread reads the
/// client until its input ends, and another writes to the run, so the
/// client never waits for the guest, even once the run is stopping, and
/// what the guest hasn't read yet waits in memory. Once that is more than
/// [`MOST_UNREAD`], the run stops, and no message goes further.
fn pass_client(
    mut input: File,
    held: Vec<Vec<u8>>,
    (keys, to_run): (Arc<Mutex<UnixStream>>, Arc<Mutex<UnixStream>>),
    log: Arc<SessionLog>,
    opening: Arc<AskingClient>,
) {
    let (messages, received) = mpsc::channel::<Vec<u8>>();
    let unread = Arc::new(AtomicUsize::new(0));
    let waiting = Arc::clone(&unread);
    thread::spawn(move || {
        while let Ok(message) = received.recv() {
            let mut keys = keys.lock().unwrap_or_else(PoisonError::into_inner);
            // Once the run process has stopped reading, a message goes
            // nowhere, and waits no more.
            let _ = runs::send_acp(&mut *keys, &message);
            waiting.fetch_sub(message.len(), Ordering::Relaxed);
        }
    });
    let stop = {
        let to_run = Arc::clone(&to_run);
        move || {
            let mut to_run = to_run.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = runs::send_stop(&mut *to_run);
        }
    };
    let client = Arc::clone(&opening);
    let pass = {
        let (log, stop) = (Arc::clone(&log), stop.clone());
        move |message: Vec<u8>| {
            log.record_client(&message);
            if client.left_unread.load(Ordering::SeqCst) {
                return;
            }
            let len = message.len();
            if unread.fetch_add(len, Ordering::Relaxed) + len > MOST_UNREAD {
                client.left_unread.store(true, Ordering::SeqCst);
                stop();
                return;
            }
            let _ = messages.send(message);
        }
    };
    held.into_iter().for_each(&pass);
    thread::spawn(move || {
        loop {
            match FromClient::read(&mut input) {
                Some(FromClient::Acp(message)) if opening.answer(&message) => {}
                Some(FromClient::Acp(message)) => pass(message),
                // As with a message, once the run process has stopped
                // reading, an answer goes nowhere.
                Some(FromClient::Answer(id, frames)) => {
                    let mut to_run = to_run.lock().unwrap_or_else(PoisonError::into_inner);
                    let _ = runs::send_answer(&mut *to_run, id, &frames);
                }
                other => {
                    log.stop_received();
                    stop();
                    if other.is_none() {
                        return;
                    }
                }
            }
        }
    });
}

/// Asks a session's client to approve `pending`, the grants of its run's
/// shares, in its first turn, before the run's VM starts, as SPEC.md's
/// Questions says, and keeps them on yes. Returns what the client sent until
/// it answered, for the run. A no fails with the grants it didn't approve,
/// and a stop, or the end of the client's input, fails too.
fn approve_in_turn(
    client: &mut Client,
    session: &str,
    pending: approval::Shares,
    root: &Path,
) -> Result<Vec<Vec<u8>>, Error> {
    let mut held = Vec::new();
    let mut asked: Option<Question> = None;
    loop {
        let Some(FromClient::Acp(message)) = FromClient::read(&mut client.input) else {
            return Err(Error::Failed(
                "the session ended before its run started".to_owned(),
            ));
        };
        match asked
            .as_ref()
            .and_then(|question| question.answer(&message))
        {
            Some(true) => {
                pending
                    .keep(&::store::Approvals::new(root))
                    .map_err(failed_with_prefix)?;
                return Ok(held);
            }
            Some(false) => return Err(Error::Failed(pending.refused())),
            None => {}
        }
        let prompt = matches!(
            acp::read(&message),
            Ok(acp::Message::Request {
                request: acp::Request::Prompt { .. },
                ..
            })
        );
        held.push(message);
        if prompt && asked.is_none() {
            let cant = || Error::Failed("can't ask the session's client".to_owned());
            let yes_and_no = Question::yes_and_no(acp::OptionKind::AllowAlways);
            let (question, message) =
                ask_client(session, pending.question(), yes_and_no).ok_or_else(cant)?;
            runs::send_to_exec(&mut client.output, &FromRun::Acp(message)).map_err(|_| cant())?;
            asked = Some(question);
        }
    }
}

/// A question about `title`, with `options`, for the client of the session
/// `session`, as [`Question::new`] makes one, with random IDs, unless it
/// can't be made.
fn ask_client(
    session: &str,
    title: String,
    options: Vec<acp::PermissionOption>,
) -> Option<(Question, Vec<u8>)> {
    let random = random_placeholder().ok()?;
    Question::new(session, title, options, &String::from_utf8_lossy(&random))
}

/// Names the run of the agent `name`, starts its processes, and relays its
/// output, filtered, until it ends. `layers` are its layers, with the lock
/// that keeps them, which the run process holds until it has opened them.
/// `shares` are its shares, opened, in share order, and `ports` its
/// forwards, bound. A run on the `desktop` tier `os` shares its screen,
/// from the start, so that a window can show it whenever one opens: with
/// `--gui`, from once the request is sent until the run ends, and with
/// each `ap attach --gui`. A session's run, which `driver` drives, tells
/// `client` that it started, and passes the session's messages between
/// them. If the client must approve its shares, it is asked first, as
/// [`approve_in_turn`] says.
#[expect(clippy::too_many_arguments, reason = "each is one part of the run")]
fn run_agent(
    name: &str,
    root: &Path,
    args: &Args,
    (layers, held_layers): (Vec<LayerName>, HeldLayers),
    shares: Vec<Opened>,
    (mut start, driver): (Start, Option<Driver>),
    network: &[OsString],
    injection: Injection,
    ports: Vec<(TcpListener, Forward)>,
    (os, policy, credential, record_to): (Os, Policy, Credential, Option<NewFile>),
    model_lock: ModelLock,
    client: Option<(Client, Option<approval::Shares>)>,
) -> Result<u8, Error> {
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let runs = ::store::Runs::new(root);
    let run = runs
        .create(name, started)
        .map_err(fail("can't record the run"))?;
    // Only this process adds to the run's record. The processes that read
    // what the guest sends hold it only to read.
    let adding = runs
        .appending(&run.name)
        .map_err(fail("can't record the run"))?;
    // Recorded before the run is active, so `ap ps` shows them with it.
    if !ports.is_empty() {
        let forwards: Vec<Forward> = ports.iter().map(|(_, forward)| *forward).collect();
        ::store::record_ports(&adding, &forwards).map_err(fail("can't record the run"))?;
    }
    if !args.chain.is_empty() {
        ::store::record_chain(&adding, &args.chain).map_err(fail("can't record the run"))?;
    }
    // A session's client says a file's host path by these. Kept state is no
    // part of the agent's workspace.
    let workspace: Vec<control::Share> = (start.shares.iter().zip(&shares))
        .filter(|(_, opened)| !opened.mode.keeps())
        .map(|(guest, opened)| control::Share {
            guest: PathBuf::from(OsStr::from_bytes(&guest.path)),
            host: opened.host.clone(),
        })
        .collect();
    // SPEC.md's Questions: a session whose shares need approval starts
    // before its VM does. Until its client says yes, the run isn't active,
    // so `ap ps` doesn't list it. What the client sent meanwhile is held.
    let client = match client {
        Some((mut client, Some(pending))) => {
            // As with a run's output, a client that went away changes
            // nothing: the end of its input stops the run.
            let _ = ToClient::Started(&run.name, &policy, &credential, &workspace)
                .send(&mut client.output);
            let held = approve_in_turn(&mut client, &run.name, pending, root);
            // A run that never started leaves no record behind.
            let held = held.inspect_err(|_| {
                let _ = runs.remove(&run.name);
            })?;
            Some((client, Some(held)))
        }
        Some((client, None)) => Some((client, None)),
        None => None,
    };
    // The run is active from here until the run process and the share
    // server that keeps pending changes have exited, because each holds a
    // copy of what this locked. A copy can only read the record. It is
    // active before it makes its directories in the store, so that another
    // run never takes one for an ended run's.
    let record = runs
        .lock(&run.name)
        .map_err(fail("can't lock the run's record"))?;
    ap::store::remove_ended_run_states(root, name);
    let (shares, run_states) = keep_pending(root, name, &runs, &run.name, shares)?;
    // No process this one starts gets a hidden value, not even through the
    // environment it would inherit.
    let names: Vec<String> = (injection.secrets.iter())
        .map(|secret| secret.name.clone())
        .collect();

    let dir = runs::runtime_dir(std::env::var_os("XDG_RUNTIME_DIR").as_deref(), root);
    // The cleanup process starts before the socket exists, so that it
    // removes the socket however this process ends. The name is the run's
    // alone, so there's no other socket it could remove.
    let (lifeline, held) = io::pipe().map_err(fail("can't start the run"))?;
    let exe = &ap::own_program().map_err(fail("can't start the run"))?;
    let mut cleanup = Command::new(exe);
    for secret in &names {
        cleanup.env_remove(secret);
    }
    cleanup
        .arg0(runs::CLEANUP)
        .args(runs::socket_paths(&dir, root, &run.name))
        .args(&run_states.0)
        .stdin(lifeline)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    runs::spawn_past_stops(&mut cleanup).map_err(fail("can't start the run's cleanup"))?;
    let listener =
        runs::bind(&dir, root, &run.name).map_err(fail("can't create the run's socket"))?;
    // What the run's other processes say shows through this process. Dropped
    // after each of their sockets, however this ends, it shows what they said
    // before this process says why the run failed.
    let (shown, mut shown_errors) = output::run_streams();
    let (said, stderr) =
        runs::Said::start(shown_errors.clone()).map_err(fail("can't start the run"))?;
    let (mut stream, theirs) = UnixStream::pair().map_err(fail("can't start the run"))?;
    // The network process and the share servers end once the run process,
    // which holds the only other end of each one's socket, does.
    let ap::network::Started {
        process: network_process,
        link: network_link,
        lookups,
        authority,
    } = ap::network::start(exe, network, &injection, stderr.as_fd())
        .map_err(fail("can't start the network process"))?;
    start.authority = authority;
    // The values live in the network process alone from here.
    drop(injection);
    let roots: Vec<_> = shares.iter().map(share::Root::as_fd).collect();
    let share::Servers { started, serving } =
        share::start(exe, &roots, &names, Some(record.as_fd()), stderr.as_fd())
            .map_err(fail("can't start the share server"))?;
    let mut command = Command::new(exe);
    let share_sockets = (started.iter())
        .map(|server| share::inheritable(&mut command, server.socket.as_fd()))
        .collect::<io::Result<Vec<_>>>()
        .map_err(fail("can't start the share server"))?;
    let mut servers: Vec<Child> = started.into_iter().map(|server| server.process).collect();
    for server in &servers {
        runs::pauses_with(server.id());
    }
    let link = share::inheritable(&mut command, network_link.as_fd())
        .map_err(fail("can't start the network process"))?;
    drop(network_link);
    // Your keys have a pair of their own, so a harness that doesn't read
    // them holds back nothing else. The run process says on it that the VM is
    // off.
    let (keys, keys_end) = UnixStream::pair().map_err(fail("can't start the run"))?;
    let vm_off = keys.try_clone().map_err(fail("can't start the run"))?;
    let their_keys =
        share::inheritable(&mut command, keys_end.as_fd()).map_err(fail("can't start the run"))?;
    drop(keys_end);
    let their_layers = share::inheritable(&mut command, held_layers.layers.as_fd())
        .map_err(fail("can't start the run"))?;
    drop(held_layers);
    let their_record =
        share::inheritable(&mut command, record.as_fd()).map_err(fail("can't start the run"))?;
    drop(record);
    // The screen that windows show, which the run process shares with the
    // VMM's display. The run process maps it before it is confined, so a
    // window that opens later can show it only if it is shared now.
    let (screens, their_screen) = match os {
        Os::Desktop => {
            let (screens, argument, fds) =
                share_screen(&mut command).map_err(fail("can't share the desktop's screen"))?;
            (screens, (argument, fds))
        }
        Os::Minimal | Os::Standard => (None, ("-".to_owned(), Vec::new())),
    };
    // From the start, so that the recording hears the screen's first change.
    let recording = match (&screens, record_to) {
        (Some(screens), Some(to)) => Some(
            screens
                .record(to, |message| {
                    output::eprintln(format_args!("ap: {message}"));
                })
                .map_err(fail("can't record the desktop"))?,
        ),
        _ => None,
    };
    // Never reaped, so its id stays its own until `ap run` exits.
    runs::pauses_with(network_process.id());
    drop(network_process);
    for secret in &names {
        command.env_remove(secret);
    }
    command
        .arg0(runs::RUN_PROCESS)
        .arg(std::process::id().to_string())
        .arg(link.as_raw_fd().to_string())
        .arg(their_keys.as_raw_fd().to_string())
        .arg(their_layers.as_raw_fd().to_string())
        .arg(their_record.as_raw_fd().to_string())
        .arg(&their_screen.0)
        .arg(if policy.allows_any() {
            runs::CALLS
        } else {
            "-"
        });
    for server in serving {
        command.arg(share_sockets[server].as_raw_fd().to_string());
    }
    // In this process's group, as the share servers and the network process
    // are, so that job control pauses the whole run with `ap run`.
    let mut process = command
        .stdin(OwnedFd::from(theirs))
        .stdout(held.try_clone().map_err(fail("can't start the run"))?)
        .stderr(stderr)
        .spawn()
        .map_err(fail("can't start the run process"))?;
    runs::pauses_with(process.id());
    runs::tell_cleanup(&held);
    // The command holds this process's copy of the run process's end of the
    // socket, which must close so that the run's end reads as an end.
    drop(command);
    drop(link);
    drop(their_keys);
    drop(their_layers);
    drop(their_screen);
    drop(share_sockets);
    // The log is made only once the run process runs, so `ap ps -a` never
    // lists a run that couldn't start.
    let mut log = runs
        .create_log(&run.name)
        .and_then(runs::Log::new)
        .map_err(fail("can't create the run's log"))?;
    let mut recorded = RecordedExit {
        record: &adding,
        status: runs::FAILED_STATUS,
    };
    let transcript_file = runs
        .create_transcript(&run.name)
        .map_err(fail("can't create the run's transcript"))?;
    // `ap trace` takes the last message for one that is still being written
    // while this is locked, because the run can end before then. The run is
    // active until it is locked, whatever the run process does.
    let unfinished = transcript_file
        .try_clone()
        .and_then(|file| file.lock().map(|()| file))
        .map_err(fail("can't lock the run's transcript"))?;
    drop(their_record);
    // The guest starts only once the request is sent, so the network
    // process decides nothing before its decisions have a log to go to.
    let keeper = ap::network::Keeper::new(network, log.clone());
    let lookups = ap::network::answer_lookups(lookups, ap::network::asks(network), Some(keeper));

    let terminal = start.terminal;
    let interactive = terminal.is_some();
    runs::send_request(&mut stream, &layers, (start, driver)).map_err(fail("lost the run"))?;
    let writer = stream.try_clone().map_err(fail("can't start the run"))?;
    let writer = Arc::new(Mutex::new(writer));
    let window = match (&screens, args.gui) {
        (Some(screens), true) => open_window(name, &run.name, screens.screen(), &writer),
        _ => None,
    };
    let keys = Arc::new(Mutex::new(keys));
    let execs = runs::Execs::serve(
        listener,
        Arc::clone(&writer),
        terminal.map(|size| (Arc::clone(&keys), size)),
        vm_off,
        share_with_attach(name, os, screens),
        has_desktop("ap mcp", name, os),
    );
    // SPEC.md's PORT: each one is forwarded for as long as the run lasts,
    // and its URL is printed before your terminal is in raw mode.
    for (listener, forward) in ports {
        execs.forward_all(listener, forward.guest);
        output::eprintln(format_args!(
            "ap: forwarding http://127.0.0.1:{}/ to port {} in the guest",
            forward.host, forward.guest
        ));
    }
    let asking = interactive.then(|| {
        let forwarding = Arc::clone(&execs);
        Arc::new(Asking::new(
            shown,
            shown_errors.clone(),
            Some(forwarding),
            || {
                // In this order, a size that is new since counts as one.
                let resizes = RESIZES.load(Ordering::SeqCst);
                (terminal_size(libc::STDIN_FILENO), resizes)
            },
        ))
    });
    let marks = |mark| {
        let (runs, run) = (::store::Runs::new(root), run.name.clone());
        move || drop(runs.mark_transcript(&run, mark))
    };
    let transcript = SessionTranscript::new(
        run.name.clone(),
        (name.to_owned(), credential.clone()),
        workspace.clone(),
        transcript_file,
        marks(TranscriptMark::Limited),
    );
    let mut turns = match client {
        None => Turns::File(transcript, Some(Box::new(marks(TranscriptMark::LeftOut)))),
        Some((Client { input, mut output }, held)) => {
            // Unless it was told before it was asked.
            if held.is_none() {
                let _ = ToClient::Started(&run.name, &policy, &credential, &workspace)
                    .send(&mut output);
            }
            let log = Arc::new(SessionLog {
                written: Mutex::new((log.clone(), Transcript::default(), Some(transcript))),
                execs: Arc::clone(&execs),
            });
            // From here, each thread writes to the client through this.
            let client = Arc::new(AskingClient::new(
                &run.name,
                Some(Arc::clone(&execs)),
                output,
            ));
            pass_client(
                input,
                held.unwrap_or_default(),
                (Arc::clone(&keys), Arc::clone(&writer)),
                Arc::clone(&log),
                Arc::clone(&client),
            );
            let models = session_model_recorder(args, &run.name, model_lock)
                .expect("a session run has args.session");
            Turns::Session(log, client, models)
        }
    };
    // A guest's calls are answered even when `POLICY` allows none.
    let (held_back, called_stderr) = (asking.as_ref())
        .map(|asking| HeldBack::start(asking.lock().warned.clone()))
        .transpose()
        .map_err(fail("can't start the run"))?
        .unzip();
    let raw = match &asking {
        Some(asking) => {
            // Raw mode comes first, so a signal taken from here on finds the
            // modes to put back, and nothing changes them after.
            let raw = RawMode::start().map_err(fail("can't set up your terminal"))?;
            pass_keys(keys, false, Some(Arc::clone(asking)), None);
            let (asking, resizing) = (Arc::clone(asking), Arc::clone(&execs));
            let redraw = move |_| {
                asking.redraw();
                Ok(())
            };
            let resize = move |size| resizing.resize(size);
            take_signals(vec![Box::new(redraw), Box::new(resize)], || {});
            Some(raw)
        }
        None => None,
    };
    // A called run's client answers its calls. A first run answers its
    // chain's, and asks you its questions.
    let mut calls = Calls {
        first: args.chain.is_empty().then(|| {
            let first = First {
                name: run.name.clone(),
                agent: name.to_owned(),
                policy,
            };
            let host = Api {
                root: root.to_owned(),
                stderr: called_stderr,
            };
            let asker = asker(asking.as_ref(), turns.client());
            (first, host, Arc::clone(&writer), asker)
        }),
        chain: None,
    };
    let end = relay(
        &mut stream,
        &execs,
        &mut log,
        asking.as_deref(),
        &mut turns,
        &mut calls,
        |line| output::eprintln(line),
    )
    .map_err(fail("lost the run"));
    calls.end();
    // SPEC.md's Run, under **Desktop**: the run's end closes the window.
    close_window(window);
    // A question still open goes with the run, and what it held back shows.
    if let Some(asking) = &asking {
        asking.end();
    }
    drop(raw);
    // The run process exits once it has reported, so this doesn't wait long.
    let exited = runs::reap(&mut process);
    // The screen's stream ends with the run process, and the recording
    // ends with it, once its file is whole.
    if let Some(recording) = recording {
        recording.wait();
    }
    // A VM that `ap stop` powered off ends the run with no report.
    let killed = exited.is_ok_and(|status| status.code() == Some(runs::KILLED.into()));
    let left_unread =
        (turns.client()).is_some_and(|client| client.left_unread.load(Ordering::SeqCst));
    let ended = match end {
        // The stop that followed says less.
        _ if left_unread => Err(Error::Failed(LEFT_UNREAD.to_owned())),
        Err(_) if killed => Ok(runs::KILLED),
        Err(error) => Err(error),
        Ok(end) => status_of(end),
    };
    // A call still open when the run ends shows the status it has, and any
    // cut-short session turn gets the answer its client receives before the
    // client hears that the run ended.
    if let Turns::Session(log, _, models) = &turns {
        let why = match &ended {
            Ok(status) => format!("the harness exited with status {status}"),
            Err(error) => error.to_string(),
        };
        log.end(&why, models.model());
    }
    // The transcript is whole. This unlocks each copy of the file.
    let _ = unfinished.unlock();
    // Recorded as soon as it is known.
    recorded.status = ended.as_ref().copied().unwrap_or_else(Error::exit_code);
    drop(recorded);
    // Each share server ends once it has answered what the run process
    // sent and synced its records, and the run is active until then, so
    // `ap run` exits after it.
    let deadline = Instant::now() + SERVER_WAIT;
    for server in &mut servers {
        if !wait_or_kill(server, deadline) {
            output::eprintln(
                "ap: a share server didn't end within a minute, so a power loss can still take what the agent changed last",
            );
        }
    }
    // No server writes the agent's files now. An `ap apply` that starts
    // meanwhile syncs them itself. The run ended as it did, whatever this
    // says.
    if let Err(error) = ap::pending::sync_run(&runs, &run.name) {
        output::eprintln(format_args!(
            "ap: can't sync the run's pending changes: {error}"
        ));
    }
    // The run's record holds its status now.
    execs.finish(runs::ATTACH_WAIT);
    // No server writes in them now.
    drop(run_states);
    drop(held);
    // SPEC.md's Run, under **Blocked hosts**. The network process ends once
    // the run process has, and its reports end with it.
    let reports = lookups.reports(REPORTS_WAIT);
    // What the network process said comes before its report.
    drop(said);
    let blocked = ap::network::report(network, &reports);
    let terminal = output::stderr().is_terminal();
    say_last(blocked, held_back, terminal, &mut shown_errors);
    ended
}

/// The harness's status, or why the run process says that the run failed.
fn status_of(end: End) -> Result<u8, Error> {
    match end {
        End::Exited(status) => Ok(status),
        End::Failed(status, _) if status == Error::TimedOut.exit_code() => Err(Error::TimedOut),
        End::Failed(_, reason) => Err(Error::Failed(reason)),
    }
}

/// Writes the hosts that a run `blocked`, then what its called runs wrote,
/// to `stderr`, as [`output::after_guest`] writes them. `terminal` says
/// whether it is one. It writes nothing if there is neither. As with the
/// run's own output, a failed write doesn't change how the run ends.
fn say_last(
    blocked: Option<String>,
    held_back: Option<HeldBack>,
    terminal: bool,
    stderr: &mut impl Write,
) {
    let mut last = blocked.unwrap_or_default().into_bytes();
    // Last, so that nothing of this run's own reads as a called run's.
    if let Some(held_back) = held_back {
        held_back.show(&mut last);
    }
    let _ = stderr.write_all(&output::after_guest(&last, terminal));
}

/// The status that `ap run` exits with, which goes in the run's record when
/// this drops, however early `ap run` gives up on the run. Without it, `ap
/// ps -a` shows `?`. A panic exits with a status of its own, so it records
/// none.
struct RecordedExit<'a> {
    record: &'a File,
    status: u8,
}

impl Drop for RecordedExit<'_> {
    fn drop(&mut self) {
        if !thread::panicking() {
            let _ = ::store::record_exit(self.record, self.status);
        }
    }
}

/// Where a run's calls of agents go, as SPEC.md's `Agents calling agents`
/// says. A chain's first run answers every call in its chain, with
/// [`control::calls::serve`] on a thread that starts with the first call,
/// so a run that calls no agent starts nothing more. A called run sends
/// each of its calls to its client, the first run's `ap`.
struct Calls {
    /// For a first run whose chain hasn't started: the run, your host, where
    /// its answers go, to the run process, and who its called runs'
    /// questions go to.
    first: Option<(First, Api, Arc<Mutex<UnixStream>>, Asker)>,
    /// The first run's chain, once it started.
    chain: Option<Chain>,
}

/// Who a called run's questions go to.
type Asker = Box<dyn Fn(calls::Question) + Send + Sync>;

/// Who a called run's questions go to, by SPEC.md's `Agents calling
/// agents`: your terminal, which `asking` asks on, or the session's
/// `client`. A headless run reads none of your keys, so it drops each one,
/// which says no.
fn asker(asking: Option<&Arc<Asking>>, client: Option<&Arc<AskingClient>>) -> Asker {
    match (asking, client) {
        (Some(asking), _) => {
            let asking = Arc::clone(asking);
            Box::new(move |question| asking.ask_called(question))
        }
        (None, Some(client)) => {
            let client = Arc::clone(client);
            Box::new(move |question| client.ask_called(question))
        }
        (None, None) => Box::new(drop),
    }
}

/// A first run's chain: where its calls go, and the thread that answers
/// them.
type Chain = (Arc<Queue>, thread::JoinHandle<()>);

impl Calls {
    /// Passes on the call with this id, or with `None`, that the guest gave
    /// up on it: to the chain, or to `client`. Returns whether the chain had
    /// room for it, as [`Queue::push`] says.
    fn call<W: Write>(
        &mut self,
        id: u32,
        call: Option<Call>,
        client: Option<&AskingClient<W>>,
    ) -> bool {
        if let Some((first, host, to_run, asker)) = self.first.take() {
            let calls = Arc::new(Queue::default());
            let taken = Arc::clone(&calls);
            let served = thread::spawn(move || {
                let answer = |id, frames: &[u8]| {
                    let mut to_run = to_run.lock().unwrap_or_else(PoisonError::into_inner);
                    // A run process that has gone needs no answer.
                    let _ = runs::send_answer(&mut *to_run, id, frames);
                };
                calls::serve(&host, first, &taken, answer, asker);
            });
            self.chain = Some((calls, served));
        }
        match (&self.chain, client) {
            (Some((calls, _)), _) => return calls.push(id, call),
            (None, Some(client)) => client.send(&FromRun::Call(id, call)),
            // Only a session's run is a called run.
            (None, None) => {}
        }
        true
    }

    /// Ends a first run's chain, which stops each run that it called, and
    /// returns once each one has ended.
    fn end(self) {
        if let Some((calls, served)) = self.chain {
            calls.end();
            let _ = served.join();
        }
    }
}

/// The file that a recording to `path` makes once the desktop starts, if
/// nothing is there and a file can be made there.
fn recordable(path: &Path) -> Result<NewFile, String> {
    NewFile::check(path).map_err(|error| match error.kind() {
        io::ErrorKind::AlreadyExists => {
            format!("can't record to {}, which already exists", path.display())
        }
        _ => format!("can't record to {}: {error}", path.display()),
    })
}

/// The screen that a window shows.
#[cfg(target_os = "linux")]
pub(super) type Gui = ap::window::Screen;

/// No window opens on macOS yet, so no run has a screen for one.
#[cfg(not(target_os = "linux"))]
pub(super) enum Gui {}

#[cfg(not(target_os = "linux"))]
impl From<Gui> for [OwnedFd; 2] {
    fn from(screen: Gui) -> Self {
        match screen {}
    }
}

/// A desktop's screen, which any number of windows show.
#[cfg(target_os = "linux")]
type Screens = ap::window::Screens;

#[cfg(not(target_os = "linux"))]
enum Screens {}

#[cfg(not(target_os = "linux"))]
impl Screens {
    fn screen(&self) -> io::Result<Gui> {
        match *self {}
    }

    fn record(&self, _to: NewFile, _tell: impl Fn(&str)) -> io::Result<Recording> {
        match *self {}
    }
}

/// Nothing records a screen on macOS yet.
#[cfg(not(target_os = "linux"))]
enum Recording {}

#[cfg(not(target_os = "linux"))]
impl Recording {
    fn wait(self) {
        match self {}
    }
}

#[cfg(target_os = "linux")]
pub(super) type Window = ap::window::Window;

#[cfg(not(target_os = "linux"))]
pub(super) enum Window {}

/// The desktop's screen, which windows show, the run process's argument
/// for it, and the descriptors `command` inherits for it: the file that
/// holds the screen, and the VMM's end of the stream that says what
/// changed.
#[cfg(target_os = "linux")]
fn share_screen(command: &mut Command) -> io::Result<(Option<Screens>, String, Vec<OwnedFd>)> {
    let (screen, sharing) = ap::window::Screen::new()?;
    let file = share::inheritable(command, sharing.file.as_fd())?;
    let damage = share::inheritable(command, sharing.damage.as_fd())?;
    let argument = format!("{}:{}", file.as_raw_fd(), damage.as_raw_fd());
    let screens = Screens::new(screen, |reason| {
        output::eprintln(format_args!(
            "ap: the run sent its screen a bad change: {reason}"
        ));
    })?;
    Ok((Some(screens), argument, vec![file, damage]))
}

/// No window opens on macOS yet, so the desktop shares no screen.
#[cfg(not(target_os = "linux"))]
fn share_screen(_command: &mut Command) -> io::Result<(Option<Screens>, String, Vec<OwnedFd>)> {
    Ok((None, "desktop".to_owned(), Vec::new()))
}

/// What each `ap attach --gui` gets of the run's `screens`: a screen for
/// its window. With none, it is told why: the image that `name` names has the
/// tier `os`, which has no desktop.
fn share_with_attach(name: &str, os: Os, screens: Option<Screens>) -> runs::ShareScreen {
    let Some(screens) = screens else {
        let refused = match has_desktop("ap attach --gui", name, os) {
            // No window opens on macOS yet.
            Ok(()) => "`ap attach --gui` is not built yet".to_owned(),
            Err(refused) => refused,
        };
        return Box::new(move || Err(refused.clone()));
    };
    Box::new(move || {
        let shared = screens.screen().map(<[OwnedFd; 2]>::from);
        shared.map_err(|error| format!("can't share the desktop's screen: {error}"))
    })
}

/// Why `command` can't use the desktop of a run, if it can't: the image that
/// `name` names has the tier `os`, which has no desktop.
fn has_desktop(command: &str, name: &str, os: Os) -> Result<(), String> {
    match os {
        Os::Desktop => Ok(()),
        Os::Minimal | Os::Standard => Err(format!(
            "`{command}` needs `OS {}`, and {} has `OS {}`",
            Os::Desktop.name(),
            called(name),
            os.name()
        )),
    }
}

/// Opens a window that shows `screen`, titled with the agent's name and the
/// run's, which sends the desktop its pointer and keys on `writer`. A
/// window that can't open says why, and the run goes on without it.
#[cfg(target_os = "linux")]
pub(super) fn open_window(
    agent: &str,
    run: &str,
    screen: io::Result<Gui>,
    writer: &Arc<Mutex<UnixStream>>,
) -> Option<Window> {
    let title = format!("{agent} {run}");
    let desktop = ToDesktop(Arc::clone(writer));
    match screen.and_then(|screen| ap::window::Window::open(&title, &screen, desktop)) {
        Ok(window) => Some(window),
        Err(error) => {
            output::eprintln(format_args!("ap: can't open the window: {error}"));
            None
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn open_window(
    _agent: &str,
    _run: &str,
    screen: io::Result<Gui>,
    _writer: &Arc<Mutex<UnixStream>>,
) -> Option<Window> {
    match screen {
        Ok(screen) => match screen {},
        Err(error) => {
            output::eprintln(format_args!("ap: can't open the window: {error}"));
            None
        }
    }
}

/// Closes the window, if one is open.
#[cfg(target_os = "linux")]
pub(super) fn close_window(window: Option<Window>) {
    if let Some(window) = window
        && let Err(error) = window.close()
    {
        output::eprintln(format_args!("ap: can't close the window: {error}"));
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn close_window(window: Option<Window>) {
    if let Some(window) = window {
        match window {}
    }
}

/// The desktop a window shows, which its messages reach on a stream: `ap
/// run`'s to the run process, or `ap attach`'s to `ap run`, which passes
/// them on.
#[cfg(target_os = "linux")]
struct ToDesktop(Arc<Mutex<UnixStream>>);

#[cfg(target_os = "linux")]
impl ap::window::Desktop for ToDesktop {
    fn open_display(&self) {
        // A run that is gone has ended, which closes the window.
        let mut writer = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = runs::send_open_display(&mut *writer);
    }

    fn keymap(&self, keymap: &[u8]) {
        let mut writer = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = runs::send_keymap(&mut *writer, keymap);
    }

    fn select_layout(&self, index: u32, locked: u32) {
        let mut writer = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = runs::send_layout(&mut *writer, index, locked);
    }

    fn send(&self, device: vmm::input::Kind, events: &[vmm::input::Event]) {
        let mut writer = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = runs::send_events(&mut *writer, device, events);
    }
}

/// How long a run that has ended waits for the network process to end, for
/// the hosts it blocked.
const REPORTS_WAIT: Duration = Duration::from_secs(2);

/// How long a run whose run process has exited waits for its share servers
/// to answer what it sent and sync the records of its copy-on-write shares,
/// before it kills them. A server answers one request at most by then, and
/// syncs a thousand copies of your files in a second or so, or in 10 on a
/// slow disk. So one that takes this long is most likely hung.
const SERVER_WAIT: Duration = Duration::from_secs(60);

/// Waits for `child` to exit, and kills it if it hasn't by `deadline`.
/// Returns whether it exited by itself. Where the kernel can't time the
/// wait, as Linux can't without pidfds, it waits as long as `child` takes.
fn wait_or_kill(child: &mut Child, deadline: Instant) -> bool {
    let hung = matches!(runs::wait_for_exit(child.id(), Some(deadline)), Ok(false));
    if hung {
        // Nothing has reaped it, so its process id is still its own.
        let _ = child.kill();
    }
    let _ = runs::reap(child);
    !hung
}

/// An error from `ap run`'s own work, in this context.
fn fail(context: &str) -> impl Fn(io::Error) -> Error + '_ {
    move |error| Error::Failed(format!("{context}: {error}"))
}

/// Your terminal's modes before `ap` changed them, for the thread that puts
/// them back if a signal ends `ap`.
static SAVED_MODES: OnceLock<libc::termios> = OnceLock::new();

/// How many times your terminal has changed size, which counts one that is
/// back at the size it had.
static RESIZES: AtomicUsize = AtomicUsize::new(0);

/// The signals that end `ap run`, which an interactive run takes itself so
/// that it can put your terminal back first. `SIGKILL` can't be taken.
const ENDING: [libc::c_int; 4] = [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM];

/// Your terminal in raw mode, until this drops: every key goes to the run as
/// it is typed, and nothing turns a key into a signal. A run that `ap stop`
/// reaches while `ap run` waits in the background of your terminal leaves
/// its modes as they are, and holds none. One that ends in the background
/// after `ap stop` leaves them too.
pub(super) struct RawMode(Option<libc::termios>);

impl RawMode {
    pub(super) fn start() -> io::Result<RawMode> {
        while !foreground() && !runs::stopping() {
            // From the background, this waits as setting the modes would:
            // job control suspends `ap run` until it is in the foreground,
            // or until it ignores job control, and it changes nothing.
            // SAFETY: `tcdrain` takes and returns plain integers.
            if unsafe { libc::tcdrain(libc::STDIN_FILENO) } == 0 {
                // `ap run` is in the foreground now, or ignores job control
                // for a stop, or job control doesn't hold it, as when it
                // started with `SIGTTOU` ignored, and waiting again would
                // never end.
                break;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        if runs::stopping() {
            return Ok(RawMode(None));
        }
        let mut saved = MaybeUninit::uninit();
        // SAFETY: `tcgetattr` fills the whole struct when it returns 0.
        let saved = unsafe {
            if libc::tcgetattr(libc::STDIN_FILENO, saved.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            saved.assume_init()
        };
        let _ = SAVED_MODES.set(saved);
        let mut raw = saved;
        // SAFETY: both calls take a valid struct, which outlives them.
        unsafe {
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(RawMode(Some(saved)))
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        if let Some(saved) = &self.0 {
            restore(saved);
        }
    }
}

/// Whether `ap run` is in the foreground of your terminal, or of one with no
/// job control, which isn't its controlling terminal.
fn foreground() -> bool {
    // SAFETY: both calls take and return plain integers.
    let (terminal, ours) = unsafe { (libc::tcgetpgrp(libc::STDIN_FILENO), libc::getpgrp()) };
    terminal == -1 || terminal == ours
}

/// Puts your terminal's modes back. A terminal that went away has nothing to
/// restore, and neither does one where a run that `ap stop` reached ends in
/// the background: the modes there are your shell's, which keeps a stopped
/// job's modes, and sets them again when it brings the job back.
///
/// It doesn't wait for the terminal to take the output before it, as
/// `TCSADRAIN` would, because a signal ends `ap` even while another thread is
/// blocked in a write there. That output shows the same, because the kernel
/// applies the modes to it as it is written.
fn restore(modes: &libc::termios) {
    if runs::stopping() && !foreground() {
        return;
    }
    // SAFETY: the struct is one that `tcgetattr` filled.
    unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, modes) };
}

/// Passes what you type to the run, until your input ends. The run goes on,
/// and ends when the harness does. With `end`, the end of your input is
/// passed on too. While `asking` has a question open, the first key that you
/// type after it showed answers it instead, as [`Asking::read`] says, and so
/// does the end of your input, as a no. That key's repeats and release, which
/// come after it, aren't passed on either. With `left`, `Ctrl-]` passes on
/// what you typed before it, sets `left`, and hangs up on the run.
pub(super) fn pass_keys(
    writer: Arc<Mutex<UnixStream>>,
    end: bool,
    asking: Option<Arc<Asking>>,
    left: Option<&'static AtomicBool>,
) {
    // SAFETY: nothing closes standard input while `ap` runs.
    let input = unsafe { BorrowedFd::borrow_raw(libc::STDIN_FILENO) };
    if let Some(asking) = &asking {
        asking.lock().input = Some(input);
    }
    thread::spawn(move || {
        let mut leaving = Keys::default();
        loop {
            let typed = match &asking {
                Some(asking) => asking.read(input),
                None => read(input),
            };
            let typed = match typed {
                Ok(typed) if typed.is_empty() => {
                    if end {
                        let mut writer = writer.lock().unwrap_or_else(PoisonError::into_inner);
                        let _ = runs::send_end_of_input(&mut *writer);
                    }
                    break;
                }
                Ok(typed) => typed,
                Err(_) => break,
            };
            let leave = left.and_then(|left| Some((left, leaving.read(&typed).leave?)));
            let typed = leave.map_or(&typed[..], |(_, at)| &typed[..at]);
            let mut writer = writer.lock().unwrap_or_else(PoisonError::into_inner);
            if !typed.is_empty() && runs::send_input(&mut *writer, typed).is_err() {
                break;
            }
            if let Some((left, _)) = leave {
                left.store(true, Ordering::Relaxed);
                let _ = writer.shutdown(Shutdown::Both);
                break;
            }
        }
        // Nothing answers a question from here on.
        if let Some(asking) = asking {
            asking.end();
        }
    });
}

/// Reads what comes next from `input`, up to [`KEYS`] bytes, and nothing at
/// its end. No buffer of `ap`'s keeps more, so all that waits is in `input`.
fn read(input: BorrowedFd) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; KEYS];
    loop {
        // SAFETY: `bytes` is valid for its whole length.
        let count =
            unsafe { libc::read(input.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) };
        if let Ok(count) = usize::try_from(count) {
            bytes.truncate(count);
            return Ok(bytes);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Whether a [`read`] of `input` has something to return within `time`, or
/// waits until it has. This is `select`, because on macOS, `poll` can't wait
/// for `/dev/tty`.
fn comes(input: BorrowedFd, time: Option<Duration>) -> bool {
    let fd = input.as_raw_fd();
    loop {
        let mut time = time.map(|time| libc::timeval {
            tv_sec: time.as_secs() as _,
            tv_usec: time.subsec_micros() as _,
        });
        let time = (time.as_mut()).map_or(std::ptr::null_mut(), std::ptr::from_mut);
        // SAFETY: a set of zeros is an empty one. `FD_SET` panics past its end,
        // and `select` takes it, and a time that may be null. Both outlive it.
        let count = unsafe {
            let mut ready = MaybeUninit::<libc::fd_set>::zeroed().assume_init();
            libc::FD_SET(fd, &mut ready);
            let none = std::ptr::null_mut();
            libc::select(fd + 1, &mut ready, none, none, time)
        };
        if count >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return count != 0;
        }
    }
}

/// Tells what you type from what your terminal sends on its own, which is its
/// replies to queries, and its reports of the focus and the mouse. Both come
/// in the same reads, and a guest chooses the queries, so this reads every
/// byte, and a reply that goes on in the next read is still a reply there.
/// Some terminals repeat what the guest sent in a reply, so only what a
/// terminal ends a string with ends one here.
#[derive(Default)]
struct Keys {
    reading: Reading,
    /// The start of a UTF-8 character: its first byte, and how many more it
    /// takes.
    character: Option<(u8, u8)>,
    /// What has come of an escape sequence, but for the text of a string, up
    /// to [`Self::MAX_SEQUENCE`].
    sequence: Vec<u8>,
    /// Where in this read the sequence starts, unless it started before.
    start: Option<usize>,
    /// Whether any of it came since the last question opened.
    since_asked: bool,
    /// Whether it started before the last question was drawn.
    before_asked: bool,
    /// Whether the sequence started with an 8-bit control.
    eight_bit: bool,
    /// Whether a question is open, which the next key that you press answers.
    asking: bool,
    /// The key that answered the last question, until you release it.
    answered: Option<Pressed>,
    /// What this read holds.
    typed: Typed,
}

/// What a read holds of what you typed.
#[derive(Default)]
struct Typed {
    /// The first key that you pressed, as the byte it sends. One that sends a
    /// sequence is `y` if it types that, and ESC otherwise.
    key: Option<u8>,
    /// Where `Ctrl-]` starts, or 0 if it started before.
    leave: Option<usize>,
    /// Where the repeats and the release of the key that answered the last
    /// question are. One that started in an earlier read isn't here: its
    /// start has gone on, or was dropped with the read that answered.
    answered: Vec<Range<usize>>,
}

/// Which key you pressed, as far as what it sent tells.
#[derive(Clone, Copy, PartialEq)]
enum Pressed {
    /// One that every sequence of it names in the same way, by its last byte
    /// and the key's number.
    Named(u8, u32),
    /// One that sent a character, or Esc, which may not be the one that its
    /// release names: `?` is `/` with Shift on a US keyboard.
    Unnamed,
}

impl Pressed {
    fn by(character: u8) -> Self {
        match character.is_ascii_alphabetic() {
            true => Pressed::Named(b'u', character.to_ascii_lowercase().into()),
            false => Pressed::Unnamed,
        }
    }
}

/// What [`Keys`] is in the middle of.
#[derive(Clone, Copy, Default)]
enum Reading {
    #[default]
    Ground,
    /// After ESC, which ends the string that it is in with a `\`.
    Escape {
        string: bool,
    },
    Csi,
    /// After what starts an OSC, a DCS, or an APC, until [`reply_starts`]
    /// tells whether it is a reply.
    Introducer,
    /// In one of those.
    String {
        osc: bool,
        eight_bit: bool,
    },
    /// In a mouse report with no parameters, before this many characters.
    Mouse(u8),
}

impl Keys {
    /// More than any key takes.
    const MAX_SEQUENCE: usize = 64;

    /// Reads the next bytes from your terminal.
    fn read(&mut self, bytes: &[u8]) -> &Typed {
        self.typed = Typed::default();
        self.start = None;
        for (at, &byte) in bytes.iter().enumerate() {
            if byte == LEAVE {
                self.typed.leave.get_or_insert(at);
            }
            self.decode(byte, at);
        }
        &self.typed
    }

    /// Whether all that has come of a sequence is what a key also sends: Esc,
    /// or Alt with a character that starts a sequence.
    fn may_be_key(&self) -> bool {
        match self.reading {
            Reading::Escape { .. } | Reading::Introducer => true,
            Reading::Csi => self.sequence.len() == 2,
            _ => false,
        }
    }

    /// Takes a UTF-8 character as its first byte, and an 8-bit control, alone
    /// or in UTF-8, as the ESC and the letter that it stands for.
    fn decode(&mut self, byte: u8, at: usize) {
        let first = match (self.character.take(), byte) {
            (Some((0xc2, _)), 0x80..=0x9f) if self.takes_controls() => {
                self.control(byte, at);
                // It starts at the byte before, if that came in this read.
                self.start = at.checked_sub(1);
                return;
            }
            (Some((first, more @ 2..)), 0x80..=0xbf) => {
                self.character = Some((first, more - 1));
                return;
            }
            (Some((first, _)), 0x80..=0xbf) => first,
            (cut_short, _) => {
                if let Some((first, _)) = cut_short {
                    self.byte(first, at);
                }
                let more = match byte {
                    0xc2..=0xdf => 1,
                    // A mouse report has none this long, so it isn't UTF-8.
                    0xe0..=0xf4 if matches!(self.reading, Reading::Mouse(_)) => {
                        return self.byte(byte, at);
                    }
                    0xe0..=0xef => 2,
                    0xf0..=0xf4 => 3,
                    0x80..=0x9f if self.takes_controls() => return self.control(byte, at),
                    _ => return self.byte(byte, at),
                };
                self.character = Some((byte, more));
                return;
            }
        };
        self.byte(first, at);
    }

    /// Whether an 8-bit control is one here. In a mouse report, it is a
    /// coordinate, and in a string that started with ESC, it is text.
    fn takes_controls(&self) -> bool {
        !matches!(
            self.reading,
            Reading::Mouse(_)
                | Reading::String {
                    eight_bit: false,
                    ..
                }
        )
    }

    fn control(&mut self, control: u8, at: usize) {
        self.byte(ESC, at);
        self.eight_bit = true;
        self.byte(control - 0x40, at);
    }

    fn byte(&mut self, byte: u8, at: usize) {
        if byte == ESC {
            self.end_key(Pressed::Unnamed);
            self.reading = Reading::Escape {
                string: matches!(self.reading, Reading::String { .. }),
            };
            self.sequence.clear();
            self.sequence.push(ESC);
            self.start = Some(at);
            self.eight_bit = false;
            self.since_asked = true;
            self.before_asked = false;
            return;
        }
        match self.reading {
            Reading::Ground => self.key(byte, Pressed::by(byte)),
            Reading::Escape { string: true } if byte == b'\\' => self.reading = Reading::Ground,
            Reading::Escape { .. } => {
                self.reading = match byte {
                    b'[' => Reading::Csi,
                    b']' | b'P' | b'_' => Reading::Introducer,
                    _ => return self.key_after(byte),
                };
                self.sequence.push(byte);
                self.since_asked = true;
            }
            Reading::Csi => self.csi(byte, at),
            Reading::Introducer => {
                self.sequence.push(byte);
                match reply_starts(&self.sequence[1..]) {
                    Some(false) => self.key_after(byte),
                    None if self.sequence.len() < Self::MAX_SEQUENCE => self.since_asked = true,
                    _ => {
                        self.reading = Reading::String {
                            osc: self.sequence[1] == b']',
                            eight_bit: self.eight_bit,
                        };
                    }
                }
            }
            Reading::String { osc, .. } => {
                if osc && byte == BEL {
                    self.reading = Reading::Ground;
                }
            }
            Reading::Mouse(more) => {
                self.reading = match more {
                    ..=1 => Reading::Ground,
                    _ => Reading::Mouse(more - 1),
                };
            }
        }
    }

    fn csi(&mut self, byte: u8, at: usize) {
        let bare = self.sequence.len() == 2;
        match byte {
            b'M' if bare => self.reading = Reading::Mouse(3),
            // What xterm sends at the end of its highlight tracking.
            b't' if bare => self.reading = Reading::Mouse(2),
            b'T' if bare => self.reading = Reading::Mouse(6),
            b'I' | b'O' | b'm' if bare => self.reading = Reading::Ground,
            0x20..=0x3f => {
                if self.sequence.len() < Self::MAX_SEQUENCE {
                    self.sequence.push(byte);
                }
            }
            0x40..=0x7e if !bare => {
                self.reading = Reading::Ground;
                // Only a reply has a private mark, or a character between its
                // parameters and its end. F3 with a modifier looks like the
                // cursor's position, and counts as that.
                let reply = matches!(self.sequence[2], b'<'..=b'?')
                    || (self.sequence.iter()).any(|byte| matches!(byte, 0x20..=0x2f))
                    || b"MRcmntx".contains(&byte);
                if reply {
                    return;
                }
                let key = SentKey::read(&self.sequence[2..], byte);
                if key.is_leave() {
                    self.typed.leave.get_or_insert(self.start.unwrap_or(0));
                }
                if key.is_modifier() {
                    return;
                }
                if key.event == Event::Press {
                    // One that started before the question can't say yes.
                    let yes = key.types_y() && !self.before_asked;
                    self.key(if yes { b'y' } else { ESC }, key.pressed);
                } else if self.has_answered(key.pressed) {
                    (self.typed.answered).extend(self.start.map(|start| start..at + 1));
                    if key.event == Event::Release {
                        self.answered = None;
                    }
                }
            }
            _ => self.key_after(byte),
        }
    }

    fn key(&mut self, key: u8, pressed: Pressed) {
        self.typed.key.get_or_insert(key);
        if std::mem::take(&mut self.asking) {
            self.answered = Some(pressed);
        } else if self.has_answered(pressed) {
            // You pressed it again, so its next release isn't the answer's.
            self.answered = None;
        }
    }

    /// Whether the key that answered the last question, which you haven't
    /// released, is or may be `pressed`.
    fn has_answered(&self, pressed: Pressed) -> bool {
        (self.answered).is_some_and(|key| key == pressed || key == Pressed::Unnamed)
    }

    /// Ends a sequence that no reply goes on from as `byte` does, so it was a
    /// key, and `byte` is another, or the end of the same one.
    fn key_after(&mut self, byte: u8) {
        let pressed = match self.reading {
            // A key such as an arrow, whose release is `CSI 1;1:3A`.
            Reading::Csi => Pressed::Named(byte, 1),
            _ => Pressed::Unnamed,
        };
        if !self.end_key(pressed) {
            self.key(byte, Pressed::by(byte));
        }
        self.reading = Reading::Ground;
    }

    /// Counts what [`Self::may_be_key`] as the key `pressed`, unless you
    /// typed it before the question, and returns whether it did.
    fn end_key(&mut self, pressed: Pressed) -> bool {
        let ends = self.may_be_key() && self.since_asked;
        if ends {
            self.key(ESC, pressed);
        }
        ends
    }
}

/// Whether `string`, from the character that says what it is, starts as a
/// reply can, or `None` until that is known. You can type the same characters
/// after Esc, so it takes more than one of them. This goes by the form of a
/// reply, and not by a list of the known ones, because the text of one that
/// it took for keys could say yes: an OSC has a number and a `;`, a DCS has a
/// mark after its parameters, and an APC of the kitty graphics protocol has
/// keys with values, or a `;`. Another APC starts with a hexadecimal number
/// and a `;`, as kitty's glyph protocol does.
fn reply_starts(string: &[u8]) -> Option<bool> {
    let (&kind, text) = string.split_first()?;
    let digits = text.iter().take_while(|byte| byte.is_ascii_digit()).count();
    match (kind, text) {
        (b']', _) => text.get(digits).map(|byte| digits > 0 && *byte == b';'),
        (b'P', _) => (text.iter())
            .find(|byte| !matches!(byte, b'0'..=b'9' | b';'))
            .map(|mark| matches!(mark, b'!' | b'$' | b'+' | b'<'..=b'?')),
        // No reply has a key `y` or `n`, so it can be your answer.
        (_, [b'G', key]) if key.is_ascii_alphabetic() && !b"yYnN".contains(key) => None,
        (_, [b'G', key]) => Some(b",;".contains(key)),
        (_, [b'G', _, value]) => Some(*value == b'='),
        (_, [] | [b'G']) => None,
        (_, [first, ..]) if first.is_ascii_hexdigit() => {
            (text.iter().find(|byte| !byte.is_ascii_hexdigit())).map(|byte| *byte == b';')
        }
        _ => Some(false),
    }
}

/// A key that your terminal sent as a sequence. The harness's keyboard modes,
/// which your terminal takes too, make most keys one: `CSI 121:89;2:1;89u` in
/// the kitty keyboard protocol, where only the first number is always there,
/// and `CSI 27;2;89~` with modifyOtherKeys. Any other sequence is a key that
/// types nothing, but can still say what happened to it, as `CSI 1;1:3A` does.
struct SentKey {
    /// The key, as the character it types without modifiers, or as a number
    /// of its own.
    key: Option<u32>,
    /// The key at its place on a US keyboard, if the sequence says it.
    us: Option<u32>,
    /// What it typed, if that is one character.
    text: Option<u32>,
    /// The modifiers held, whatever Caps Lock and Num Lock are.
    held: Option<u16>,
    event: Event,
    pressed: Pressed,
}

#[derive(PartialEq)]
enum Event {
    Press,
    Repeat,
    Release,
}

impl SentKey {
    const SHIFT: u16 = 1;
    const CTRL: u16 = 4;
    const LOCKS: u16 = 64 | 128;

    /// Reads the sequence that has `parameters` and ends with `last`.
    fn read(parameters: &[u8], last: u8) -> Self {
        let parameters = String::from_utf8_lossy(parameters);
        let mut fields = parameters.split(';');
        let mut field = || fields.next().unwrap_or_default();
        let (first, second, third) = (field(), field(), field());
        // A sequence with no `key` starts with the key's number, or 1.
        let number = first.parse().unwrap_or(1);
        let (key, text) = match (last, first) {
            (b'u', key) => (key, third),
            (b'~', "27") => (third, ""),
            _ => ("", ""),
        };
        // The key's other forms can follow it: with Shift, and then on a US
        // keyboard.
        let mut keys = key.split(':').map(|key| key.parse().ok());
        let key = keys.next().flatten();
        // What happened to the key follows the modifiers.
        let (modifiers, event) = second.split_once(':').unwrap_or((second, ""));
        let modifiers = match modifiers {
            "" => Some(1),
            modifiers => modifiers.parse::<u16>().ok(),
        };
        SentKey {
            key,
            us: keys.nth(1).flatten(),
            text: match text {
                "" => key,
                text => text.parse().ok(),
            },
            held: modifiers
                .and_then(|modifiers| modifiers.checked_sub(1))
                .map(|held| held & !Self::LOCKS),
            event: match event {
                "2" => Event::Repeat,
                "3" => Event::Release,
                _ => Event::Press,
            },
            pressed: match key {
                Some(key) => Pressed::Named(b'u', key),
                None => Pressed::Named(last, number),
            },
        }
    }

    /// Whether it is `Ctrl-]`, pressed or repeated. The key at its place on a
    /// US keyboard counts for a letter that isn't ASCII, as `Ctrl` with it
    /// does in the form without a sequence.
    fn is_leave(&self) -> bool {
        let key = match (self.key, self.us) {
            (Some(0x80..), Some(us)) => Some(us),
            (key, _) => key,
        };
        key == Some(b']'.into()) && self.held == Some(Self::CTRL) && self.event != Event::Release
    }

    /// Whether it is a modifier or a lock key, which the kitty keyboard
    /// protocol has these numbers for.
    fn is_modifier(&self) -> bool {
        matches!(self.key, Some(57358..=57360 | 57441..=57454))
    }

    /// Whether it types `y` or `Y`.
    fn types_y(&self) -> bool {
        matches!(self.text.and_then(char::from_u32), Some('y' | 'Y'))
            && self.held.is_some_and(|held| held & !Self::SHIFT == 0)
    }
}

/// What takes your terminal's new size, until it fails.
type Resize = Box<dyn Fn(Size) -> io::Result<()> + Send>;

/// Takes the signals of [`taken_signals`], which are blocked already, so
/// this thread is the one that gets them. A signal that ends `ap run` runs
/// `ending`, which must return even while your terminal takes no output, and
/// puts your terminal's modes back first, then ends it as it would have. Your
/// terminal's new size goes to each of `resizes`, from a thread of its own,
/// because sending it can wait behind your keys, and neither the others nor
/// this thread, which must stay free to take the next signal, may wait too.
pub(super) fn take_signals(resizes: Vec<Resize>, ending: impl Fn() + Send + 'static) {
    let follow = |resize: Resize| {
        let (sender, resized) = mpsc::channel();
        thread::spawn(move || {
            while resized.recv().is_ok() {
                // Only the latest size matters.
                while resized.try_recv().is_ok() {}
                if resize(terminal_size(libc::STDIN_FILENO)).is_err() {
                    return;
                }
            }
        });
        sender
    };
    let resizes: Vec<_> = resizes.into_iter().map(follow).collect();
    thread::spawn(move || {
        let set = taken_signals();
        loop {
            let mut signal = 0;
            // SAFETY: both pointers are valid for the whole call.
            if unsafe { libc::sigwait(&set, &mut signal) } != 0 {
                return;
            }
            if signal != libc::SIGWINCH {
                ending();
                end_by(signal);
            }
            RESIZES.fetch_add(1, Ordering::SeqCst);
            for resize in &resizes {
                let _ = resize.send(());
            }
        }
    });
}

/// Puts your terminal back, if `ap run` set it, and ends this process with
/// `signal`'s own action.
pub(super) fn end_by(signal: libc::c_int) {
    if let Some(modes) = SAVED_MODES.get() {
        restore(modes);
    }
    let mut only = MaybeUninit::uninit();
    // SAFETY: the set is initialized before it is used, and each call takes
    // only valid pointers. With its default action and unblocked on this
    // thread, the signal ends the process.
    unsafe {
        libc::sigemptyset(only.as_mut_ptr());
        libc::sigaddset(only.as_mut_ptr(), signal);
        libc::signal(signal, libc::SIG_DFL);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, only.as_ptr(), std::ptr::null_mut());
        libc::raise(signal);
    }
}

/// `SIGWINCH`, and the signals that end `ap run`.
pub(super) fn taken_signals() -> libc::sigset_t {
    let mut set = MaybeUninit::uninit();
    // SAFETY: `sigemptyset` initializes the set, and `sigaddset` takes it
    // initialized.
    unsafe {
        libc::sigemptyset(set.as_mut_ptr());
        for signal in ENDING.into_iter().chain([libc::SIGWINCH]) {
            libc::sigaddset(set.as_mut_ptr(), signal);
        }
        set.assume_init()
    }
}

/// The size of your `terminal`, or [`DEFAULT_SIZE`] if it reports none.
pub(super) fn terminal_size(terminal: RawFd) -> Size {
    let mut window = MaybeUninit::<libc::winsize>::zeroed();
    // SAFETY: `TIOCGWINSZ` writes one `struct winsize` through this pointer,
    // which is valid for the whole call.
    let read = unsafe { libc::ioctl(terminal, libc::TIOCGWINSZ, window.as_mut_ptr()) };
    // SAFETY: the struct started zeroed, which is a valid `winsize`.
    let window = unsafe { window.assume_init() };
    if read != 0 || window.ws_row == 0 || window.ws_col == 0 {
        return DEFAULT_SIZE;
    }
    Size {
        rows: window.ws_row,
        columns: window.ws_col,
    }
}

/// The model recorder for a session (including a called run, whose chain is
/// non-empty), or `None` for an interactive or headless `ap run`.
fn session_model_recorder(args: &Args, run: &str, model_lock: ModelLock) -> Option<ModelRecorder> {
    args.session.then(|| {
        ModelRecorder::new(
            run.to_owned(),
            &model_lock.directory,
            model_lock.directory_id,
            model_lock.harness,
            model_lock.configured,
        )
    })
}

/// Writes the run's output, filtered, to the run's log and then to this
/// process's, as [`show`] does, and hands each `ap exec` what is for it,
/// until the run ends. An interactive run shows its output through `asking`,
/// which asks you about each URL the guest asks to open. Each message of the
/// run's `turns` goes where [`Turns`] says, and a session's client is asked
/// about each URL, as [`AskingClient`] says. Each call of an agent goes where
/// `calls` says. Write errors are ignored: a reader that went away, or a full
/// disk, shouldn't change what the harness does or how it ends.
fn relay<W: Write>(
    stream: &mut UnixStream,
    execs: &runs::Execs,
    log: &mut runs::Log,
    asking: Option<&Asking>,
    turns: &mut Turns<W>,
    calls: &mut Calls,
    mut on_model_line: impl FnMut(&str),
) -> io::Result<End> {
    let malformed = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "a message from the run is malformed",
        )
    };
    let mut stdout_filter = Filter::default();
    let mut stderr_filter = Filter::default();
    let (mut stdout, mut errors) = output::run_streams();
    loop {
        let (stderr, shown) = match runs::read_from_run(stream)? {
            Some(FromRun::Stdout(bytes)) => (false, stdout_filter.push(&bytes)),
            Some(FromRun::Stderr(bytes)) => (true, stderr_filter.push(&bytes)),
            Some(FromRun::Open(url)) => {
                if let Some(asking) = asking {
                    asking.ask(&url);
                } else if let Some(client) = turns.client() {
                    client.ask(&url);
                }
                continue;
            }
            Some(FromRun::ForExec(id, tag, body)) => {
                execs.deliver(id, tag, body);
                continue;
            }
            Some(FromRun::Acp(message)) => {
                match turns {
                    Turns::Session(log, client, models) => {
                        log.record_guest(&message, models.model());
                        client.send(&FromRun::Acp(message));
                    }
                    Turns::File(transcript, _) => transcript.from_file(&message),
                }
                continue;
            }
            // No session's run sends one.
            Some(FromRun::LeftOut) => {
                if let Turns::File(_, left_out) = turns
                    && let Some(say) = left_out.take()
                {
                    say();
                }
                continue;
            }
            // Only a session's run sends one.
            Some(FromRun::Model(raw)) => {
                if let Turns::Session(_, _, models) = turns
                    && let Some(line) = models.report(&raw)
                {
                    on_model_line(&line);
                }
                continue;
            }
            Some(FromRun::Call(id, call)) => {
                // A run process passes on no more calls than its guest has
                // connections, so only one that is broken gets here.
                if !calls.call(id, call, turns.client().map(|client| &**client)) {
                    return Err(malformed());
                }
                continue;
            }
            Some(FromRun::End(end)) => return Ok(end),
            // Only `ap attach` reads this, from `ap run`.
            Some(FromRun::Attached(_)) => return Err(malformed()),
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the run process ended before the run did",
                ));
            }
        };
        execs.show(stderr, &shown);
        match (asking, stderr) {
            (Some(asking), _) => {
                let _ = runs::write_log(log, stderr, &shown);
                asking.show(stderr, &shown);
            }
            (None, false) => show(log, false, &shown, &mut stdout),
            (None, true) => show(log, true, &shown, &mut errors),
        }
    }
}

/// What the called runs of an interactive run write to standard error, and
/// what `ap` warns of as it answers a call, held back while the agent has
/// your terminal, as SPEC.md's `Agents calling agents` says.
struct HeldBack {
    said: runs::Said,
    lines: Holding,
}

impl HeldBack {
    /// Holds back in `lines` what is written to the pipe this returns, which
    /// each called run takes as its standard error.
    fn start(lines: Holding) -> io::Result<(HeldBack, io::PipeWriter)> {
        let (said, saying) = runs::Said::start(lines.clone())?;
        Ok((HeldBack { said, lines }, saying))
    }

    /// Shows on `terminal` what it holds, once your terminal is back as it
    /// was, and each called run has ended.
    fn show(self, terminal: &mut impl Write) {
        // Nothing writes any more, so this waits only for the rest to be read.
        drop(self.said);
        let _ = self.lines.lock().show(terminal);
    }
}

/// The lines that [`HeldBack`] shows. Each line that [`runs::Said`] shows, in
/// one write, is added to them, and so is each that [`Asked::draw`] warns of.
#[derive(Clone, Default)]
struct Holding(Arc<Mutex<LastLines>>);

impl Holding {
    fn lock(&self) -> MutexGuard<'_, LastLines> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Write for Holding {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        self.lock().add(line);
        Ok(line.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The last lines of some output, up to [`HELD`] bytes.
#[derive(Default)]
struct LastLines {
    kept: VecDeque<u8>,
    /// How many bytes the older lines held.
    left_out: usize,
}

impl LastLines {
    /// Adds `line`, which ends with a line feed, and leaves out the oldest
    /// lines past [`HELD`].
    fn add(&mut self, line: &[u8]) {
        self.kept.extend(line);
        let Some(past) = self.kept.len().checked_sub(HELD + 1) else {
            return;
        };
        let end = (self.kept.iter().skip(past)).position(|byte| *byte == b'\n');
        let left_out = end.map_or(self.kept.len(), |end| past + end + 1);
        self.kept.drain(..left_out);
        self.left_out += left_out;
    }

    /// Writes the lines on `terminal`, if there are any, after one that says
    /// what they are.
    fn show(&self, terminal: &mut impl Write) -> io::Result<()> {
        if self.kept.is_empty() {
            return Ok(());
        }
        let left_out = match self.left_out {
            0 => String::new(),
            bytes => format!(", less the first {bytes} bytes"),
        };
        writeln!(
            terminal,
            "ap: held back while the agent had your terminal{left_out}:"
        )?;
        let (first, rest) = self.kept.as_slices();
        terminal.write_all(first)?;
        terminal.write_all(rest)
    }
}

/// The question about a URL that the guest asked to open, or a called run's
/// question, as [`Opening`] decides it, on the bottom line of your
/// terminal, and for a called run's, on as many above it as it needs. While
/// it is open, the guest's output is held back, so that nothing draws over
/// it, and the first key you type answers it and reaches nothing else, as
/// [`Keys`] tells it from what your terminal sends on its own, which is
/// dropped. Output past [`HELD`] bytes closes it as a no, so that the run
/// never waits for you, and so does the end of your keys. Write errors are
/// ignored, as [`relay`] says.
pub(super) struct Asking<O = Leaving, E = Leaving>(Mutex<Asked<O, E>>);

struct Asked<O, E> {
    opening: Opening,
    /// What has come from your terminal, whether or not a question was open.
    keys: Keys,
    /// Your terminal, once [`pass_keys`] reads it, which it does only under
    /// this lock.
    input: Option<BorrowedFd<'static>>,
    /// How many bytes you typed with no pause of [`ESCAPE_TIME`], and when that
    /// has passed since the last of them.
    pasted: (usize, Instant),
    /// Whether [`pass_keys`] waits for your terminal, and not for the harness.
    idle: bool,
    /// Whether it is to take what you typed before the open question, which
    /// waited in your terminal when that showed.
    waits: bool,
    /// What you typed before a question showed, until [`pass_keys`] passes it
    /// on.
    before: VecDeque<u8>,
    /// What forwards the callback of a URL you said yes to.
    forwarding: Option<Arc<runs::Execs>>,
    stdout: O,
    stderr: E,
    /// Reads your terminal's size, and how many times it changed, as
    /// [`RESIZES`] counts. [`Asking::redraw`] follows each change.
    terminal: Box<dyn Fn() -> (Size, usize) + Send>,
    /// What the open question says.
    question: String,
    /// What `ap` warns of when it denies the open question because your
    /// terminal has no room for all of it, or `None` if the question is about
    /// a URL, which shows only what fits on one line.
    too_long: Option<String>,
    /// Where that warning is held back until the run has ended.
    warned: Holding,
    /// What `terminal` read as the open question was drawn.
    drawn_for: (Size, usize),
    /// How many of the bottom rows of that size it is on, or 0 if none was
    /// drawn.
    rows: u16,
    /// Output held back, in the order it came, and whether each is for
    /// standard error.
    held: Vec<(bool, Vec<u8>)>,
    held_bytes: usize,
    /// Nothing reads your keys any more, so nothing is asked.
    ended: bool,
}

impl<O: Write, E: Write> Asking<O, E> {
    fn new(
        stdout: O,
        stderr: E,
        forwarding: Option<Arc<runs::Execs>>,
        terminal: impl Fn() -> (Size, usize) + Send + 'static,
    ) -> Self {
        Asking(Mutex::new(Asked {
            opening: Opening::default(),
            keys: Keys::default(),
            input: None,
            pasted: (0, Instant::now()),
            idle: false,
            waits: false,
            before: VecDeque::new(),
            forwarding,
            stdout,
            stderr,
            terminal: Box::new(terminal),
            question: String::new(),
            too_long: None,
            warned: Holding::default(),
            drawn_for: (DEFAULT_SIZE, 0),
            rows: 0,
            held: Vec::new(),
            held_bytes: 0,
            ended: false,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, Asked<O, E>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What is asked, once a called run's question whose run has ended is
    /// closed, because no answer reaches it, so that it holds back nothing.
    fn open(&self) -> MutexGuard<'_, Asked<O, E>> {
        let mut asked = self.lock();
        if asked.opening.is_gone() {
            asked.close(0);
        }
        asked
    }

    /// Shows output, filtered, on standard error if `stderr`, or holds it
    /// back while a question is open.
    fn show(&self, stderr: bool, bytes: &[u8]) {
        let mut asked = self.open();
        if asked.opening.is_open() && asked.held_bytes + bytes.len() > HELD {
            asked.close(0);
        }
        match asked.opening.is_open() {
            true => {
                asked.held_bytes += bytes.len();
                // Each stream's run is one piece, so pieces are bounded as
                // bytes are.
                match asked.held.last_mut() {
                    Some((last, held)) if *last == stderr => held.extend_from_slice(bytes),
                    _ if bytes.is_empty() => {}
                    _ => asked.held.push((stderr, bytes.to_vec())),
                }
            }
            false => asked.write(stderr, bytes),
        }
    }

    /// Asks you about `url`, unless [`Opening`] refuses it or drops it, or
    /// nothing reads your keys.
    fn ask(&self, url: &[u8]) {
        let mut asked = self.open();
        if asked.ended {
            return;
        }
        if let Some(shown) = asked.opening.ask(url) {
            asked.draw_new(format!("{} [y/N] {shown}", approval::OPEN), None);
        }
    }

    /// Asks you a called run's question, unless one is open, or nothing reads
    /// your keys, which drops it, so it says no.
    fn ask_called(&self, question: calls::Question) {
        let mut asked = self.open();
        if asked.ended {
            return;
        }
        let too_long = approval::too_long(&question.agent, &question.run);
        if let Some((asks, what)) = asked.opening.ask_called(question) {
            asked.draw_new(format!("{asks} [y/N] {what}"), Some(too_long));
        }
    }

    /// Draws the open question, if there is one, again once your terminal has
    /// changed size, which can move what it shows, or cut it off, even when
    /// the size is the same again by now.
    fn redraw(&self) {
        let mut asked = self.open();
        if asked.opening.is_open() {
            asked.draw();
        }
    }

    /// Reads what comes next from your terminal, `input`, for the harness, and
    /// nothing at its end. Answers the open question, if there is one, with
    /// the first key that you type after it showed. What you typed before that
    /// answers nothing, and goes to the harness.
    fn read(&self, input: BorrowedFd) -> io::Result<Vec<u8>> {
        loop {
            let mut asked = self.lock();
            asked.idle = false;
            if std::mem::take(&mut asked.waits) {
                asked.take_before(Instant::now() + PASTE_TIME);
            }
            if !asked.before.is_empty() {
                let count = asked.before.len().min(KEYS);
                return Ok(asked.before.drain(..count).collect());
            }
            if !comes(input, Some(Duration::ZERO)) {
                asked.idle = true;
                drop(asked);
                comes(input, None);
                continue;
            }
            let bytes = read(input)?;
            if bytes.is_empty() {
                return Ok(bytes);
            }
            match Self::take(asked, &bytes) {
                Some(passes) if passes.is_empty() => {}
                Some(passes) => return Ok(passes),
                // A full read can have more behind it.
                None => {
                    if self.may_have_key() && bytes.len() < KEYS && !comes(input, Some(ESCAPE_TIME))
                    {
                        self.answer_no();
                    }
                }
            }
        }
    }

    /// Takes the next `bytes` from your terminal, and returns what of them goes
    /// to the harness, or `None` if a question was open. Then the first key in
    /// them answers it, and the rest is dropped. Between a new size of your
    /// terminal and [`Self::redraw`], any key is a no, because you may not have
    /// seen all of the question.
    fn take(mut asked: MutexGuard<'_, Asked<O, E>>, bytes: &[u8]) -> Option<Vec<u8>> {
        let open = asked.opening.is_open();
        asked.keys.asking = open;
        let key = asked.reads(bytes);
        if !open {
            return Some(asked.passes(bytes));
        }
        if let Some(key) = key {
            let shown = asked.drawn_for == (asked.terminal)();
            if !shown {
                // The answer then clears it from where it is now.
                asked.draw();
            }
            Self::close(asked, if shown { key } else { ESC });
        }
        None
    }

    /// Whether a question is open, and what your terminal sent last, since it
    /// opened, can be a key or the start of a reply.
    fn may_have_key(&self) -> bool {
        let asked = self.lock();
        asked.opening.is_open() && asked.keys.since_asked && asked.keys.may_be_key()
    }

    /// Counts what your terminal sent last as the key, which is a no, unless
    /// another question has opened since.
    fn answer_no(&self) {
        let mut asked = self.lock();
        // It is counted, so what comes next doesn't count it again.
        if std::mem::take(&mut asked.keys.since_asked) && asked.opening.is_open() {
            asked.keys.answered = Some(Pressed::Unnamed);
            Self::close(asked, ESC);
        }
    }

    /// Answers the open question, if there is one, with `key`. On yes, the
    /// URL opens, and the callback it names is forwarded to the guest.
    fn close(mut asked: MutexGuard<'_, Asked<O, E>>, key: u8) {
        if !asked.opening.is_open() {
            return;
        }
        let url = asked.close(key);
        let forwarding = asked.forwarding.clone();
        drop(asked);
        if let Some(url) = url {
            open_and_forward(&url, forwarding.as_ref());
        }
    }

    /// Closes any open question as a no, and asks nothing from now on,
    /// because nothing reads your keys.
    fn end(&self) {
        let mut asked = self.lock();
        asked.ended = true;
        if asked.opening.is_open() {
            asked.close(0);
        }
    }
}

impl<O: Write, E: Write> Asked<O, E> {
    /// Draws the question that was just opened, which says `question`. What
    /// waits in your terminal once it shows is what you typed before it, and so
    /// is the rest of a paste. A thread that waits for your terminal takes it,
    /// and one that waits for the harness can't.
    fn draw_new(&mut self, question: String, too_long: Option<String>) {
        self.question = question;
        self.too_long = too_long;
        self.keys.since_asked = false;
        self.draw();
        match self.input {
            Some(input) if self.idle => self.waits = comes(input, Some(self.rest_comes())),
            _ => self.take_before(Instant::now() + PASTE_TIME),
        }
    }

    /// Takes what waits in your terminal, and the rest of a paste, as what you
    /// typed before the open question. It still reads every byte, so that a
    /// reply which goes on after it is a reply. Past [`HELD`] bytes, or when
    /// more still comes at `end`, the question closes as a no.
    fn take_before(&mut self, end: Instant) {
        while let Some(input) = self.input
            && self.opening.is_open()
        {
            if self.before.len() > HELD {
                self.close(0);
                break;
            }
            if !comes(input, Some(self.rest_comes())) {
                break;
            }
            if Instant::now() >= end {
                self.close(0);
                break;
            }
            // The end of your input, or an error, comes again after this.
            let bytes = read(input).unwrap_or_default();
            if bytes.is_empty() {
                break;
            }
            self.keys.asking = false;
            self.reads(&bytes);
            self.before.extend(self.passes(&bytes));
        }
        self.keys.since_asked = false;
        self.keys.before_asked = true;
    }

    /// Reads the next `bytes` from your terminal, and returns the first key in
    /// them, as [`Typed::key`] says it. What your terminal sends on its own
    /// isn't a part of a paste, and answers nothing whenever it comes.
    fn reads(&mut self, bytes: &[u8]) -> Option<u8> {
        let key = self.keys.read(bytes).key;
        if key.is_some() {
            let now = Instant::now();
            let (pasted, pause) = self.pasted;
            let pasted = if now < pause { pasted } else { 0 };
            self.pasted = (pasted + bytes.len(), now + ESCAPE_TIME);
        }
        key
    }

    /// How long the rest of a paste can still take to come, which is no time
    /// unless you are pasting.
    fn rest_comes(&self) -> Duration {
        match self.pasted {
            (QUEUE.., pause) => pause.saturating_duration_since(Instant::now()),
            _ => Duration::ZERO,
        }
    }

    /// What of `bytes`, which [`Self::keys`] read last, goes to the harness:
    /// all but the repeats and the release of the key that answered the last
    /// question.
    fn passes(&self, bytes: &[u8]) -> Vec<u8> {
        let mut passes = Vec::with_capacity(bytes.len());
        let mut from = 0;
        for answered in &self.keys.typed.answered {
            passes.extend_from_slice(&bytes[from..answered.start]);
            from = answered.end;
        }
        passes.extend_from_slice(&bytes[from..]);
        passes
    }

    /// Draws the open question on the bottom rows of your terminal, for the
    /// size it has now, with as much of a URL as fits on one. A called run's
    /// that has more lines than the terminal is closed as a no, because a yes
    /// would approve what you can't see, and `ap` warns how to approve it.
    fn draw(&mut self) {
        let mut drawn = self.cleared();
        self.drawn_for = (self.terminal)();
        let (size, _) = self.drawn_for;
        let mut lines = wrapped(&self.question, size.columns);
        if self.too_long.is_none() {
            lines.truncate(1);
        }
        if lines.len() > size.rows.into() {
            // What was drawn of it for another size can be on any row now.
            if self.rows > 0 {
                self.rows = size.rows;
            }
            // Before the run has its answer, because the run can end then.
            if let Some(warning) = self.too_long.take()
                && !self.opening.is_gone()
            {
                let line = format!("ap: {}\n", agentfile::printable(&warning));
                self.warned.lock().add(line.as_bytes());
            }
            self.close(0);
            return;
        }
        self.rows = lines.len() as u16;
        self.keys.before_asked = true;
        drawn.extend((self.on_rows().zip(&lines)).map(|(row, line)| line_on(row, line)));
        self.write(false, drawn.as_bytes());
    }

    /// The rows that the open question is on, from the top.
    fn on_rows(&self) -> impl Iterator<Item = u16> + use<O, E> {
        let bottom = self.drawn_for.0.rows;
        (0..self.rows).rev().map(move |above| bottom - above)
    }

    /// What clears those rows.
    fn cleared(&self) -> String {
        self.on_rows().map(|row| line_on(row, "")).collect()
    }

    /// Closes the open question with `key` as the answer: clears its lines,
    /// and shows what it held back. Returns the URL to open on yes.
    fn close(&mut self, key: u8) -> Option<String> {
        let url = self.opening.answer(key);
        let cleared = self.cleared();
        self.rows = 0;
        self.write(false, cleared.as_bytes());
        for (stderr, bytes) in std::mem::take(&mut self.held) {
            self.write(stderr, &bytes);
        }
        self.held_bytes = 0;
        url
    }

    fn write(&mut self, stderr: bool, bytes: &[u8]) {
        let _ = match stderr {
            true => (self.stderr.write_all(bytes)).and_then(|()| self.stderr.flush()),
            false => (self.stdout.write_all(bytes)).and_then(|()| self.stdout.flush()),
        };
    }
}

/// A session's client, as the run's threads reach it: each sends its
/// messages through this, one at a time. The client answers the question
/// that is open for it, about a URL that the guest asked the run to open,
/// or a called run's, as [`Opening`] decides it. The thread that relays the
/// run asks about a URL, a thread of the chain asks a called run's
/// question, and the one that reads the client answers it.
struct AskingClient<W = Leaving> {
    session: String,
    /// What forwards the callback of a URL the client said yes to.
    forwarding: Option<Arc<runs::Execs>>,
    output: Mutex<W>,
    /// The question open for the client. A called run's stays open after
    /// its run ends, because the client still shows it, and its answer must
    /// go no further than this.
    asked: Mutex<(Opening, Option<Question>)>,
    /// Whether the guest left more than [`MOST_UNREAD`] unread, which ends
    /// the run.
    left_unread: AtomicBool,
}

impl<W: Write> AskingClient<W> {
    fn new(session: &str, forwarding: Option<Arc<runs::Execs>>, output: W) -> Self {
        AskingClient {
            session: session.to_owned(),
            forwarding,
            output: Mutex::new(output),
            asked: Mutex::new((Opening::default(), None)),
            left_unread: AtomicBool::new(false),
        }
    }

    /// Sends `message` to the client. A client that went away has stopped
    /// the run, so an error changes nothing.
    fn send(&self, message: &FromRun) {
        let mut output = self.output.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = runs::send_to_exec(&mut *output, message);
    }

    /// Asks the client about `url`, unless [`Opening`] refuses it or drops
    /// it.
    fn ask(&self, url: &[u8]) {
        let mut asked = self.asked.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(shown) = asked.0.ask(url) else {
            return;
        };
        let title = format!("{} {shown}", approval::OPEN);
        let yes_and_no = Question::yes_and_no(acp::OptionKind::AllowOnce);
        self.put(asked, title, yes_and_no);
    }

    /// Asks the client a called run's question, with the run's own options,
    /// unless one is open, which drops it, so it says no.
    fn ask_called(&self, question: calls::Question) {
        let options = question.options.clone();
        let mut asked = self.asked.lock().unwrap_or_else(PoisonError::into_inner);
        let Some((asks, what)) = asked.0.ask_called(question) else {
            return;
        };
        self.put(asked, format!("{asks} {what}"), options);
    }

    /// Sends the client the question that `asked` just opened, about `title`
    /// with `options`, or closes it as a no if it can't be made. It is sent
    /// once `asked` is let go, so that a client slow to read holds up no
    /// answer.
    fn put(
        &self,
        mut asked: MutexGuard<'_, (Opening, Option<Question>)>,
        title: String,
        options: Vec<acp::PermissionOption>,
    ) {
        let Some((question, message)) = ask_client(&self.session, title, options) else {
            asked.0.close(false);
            return;
        };
        asked.1 = Some(question);
        drop(asked);
        self.send(&FromRun::Acp(message));
    }

    /// Takes `message`, from the client, as the answer to the open question,
    /// if it is one, and returns whether it was. On yes to a URL, the URL
    /// opens, and the callback it names is forwarded to the guest. A called
    /// run's question gets the option that the client chose.
    fn answer(&self, message: &[u8]) -> bool {
        let mut asked = self.asked.lock().unwrap_or_else(PoisonError::into_inner);
        let chosen = (asked.1.as_ref()).and_then(|question| question.outcome(message));
        let Some(chosen) = chosen else {
            return false;
        };
        asked.1 = None;
        let url = asked.0.choose(chosen);
        drop(asked);
        if let Some(url) = url {
            open_and_forward(&url, self.forwarding.as_ref());
        }
        true
    }
}

/// Opens `url`, which you said yes to, and forwards the callback it names to
/// the guest with `forwarding`. Nothing is shown if your opener can't start,
/// because the harness has the terminal, or the session has none.
fn open_and_forward(url: &str, forwarding: Option<&Arc<runs::Execs>>) {
    if let Ok(Some((listener, port))) = approval::open(url)
        && let Some(forwarding) = forwarding
    {
        forwarding.forward_one(listener, port, runs::CALLBACK_WAIT);
    }
}

/// `text` in lines that each end before column `columns`, the last, so that a
/// terminal never wraps or scrolls them. A character past ASCII counts as 2
/// columns, the most that a terminal draws one in.
fn wrapped(text: &str, columns: u16) -> Vec<String> {
    let most = usize::from(columns.saturating_sub(1));
    let mut lines = vec![String::new()];
    let mut used = 0;
    for c in text.chars() {
        let width = if c.is_ascii() { 1 } else { 2 };
        if used > 0 && used + width > most {
            lines.push(String::new());
            used = 0;
        }
        lines.last_mut().expect("never empty").push(c);
        used += width;
    }
    lines
}

/// The row `row` of a terminal, cleared, with `line`, from [`wrapped`], on
/// it. It first ends what the guest left open. Next it saves the cursor and how
/// text is drawn, and puts them back after. In between, the cursor's position
/// counts from the top of the screen, and text is drawn plain, but in
/// [`output::EXACT_COLORS`]. A Linux console doesn't save the font with the
/// cursor, so [`output::PLAIN`]'s isn't put back. Left and right margins, which
/// `line` would wrap in, go off. Then, before the row is cleared, `ESC # 5`
/// makes it single-width and single-height, because on a row that the guest made
/// double, only half of `line` fits. xterm ignores that while the margins are
/// on. Neither is put back.
fn line_on(row: u16, line: &str) -> String {
    let (end_open, plain) = (output::END_OPEN, output::PLAIN);
    let exact = output::EXACT_COLORS;
    format!("{end_open}\x1b7\x1b[?6l\x1b[?69l{plain}\x1b[{row};1H\x1b#5\x1b[2K{exact}{line}\x1b8")
}

/// Writes output to the run's log, then shows it on `terminal`, so that
/// `ap logs` has all you saw. Errors are ignored, as [`relay`] says.
fn show(log: &mut impl Write, stderr: bool, shown: &[u8], terminal: &mut impl Write) {
    let _ = runs::write_log(log, stderr, shown);
    let _ = terminal.write_all(shown);
    let _ = terminal.flush();
}

/// A share of a run, opened: its root, as [`share::Root`] has it, the
/// path on your host of what it shares, and the names in its root
/// that the guest shows from the image.
struct Opened {
    directory: File,
    file: Option<CString>,
    mode: share::Mode<()>,
    host: PathBuf,
    from_image: Vec<Vec<u8>>,
    /// Whether the guest mounts it as the upper layer of an overlay.
    overlay: bool,
    /// The `PERMISSIONS` rules that cover it.
    rules: Vec<share::Rule>,
}

/// The directories of a run in the agent's state, which last only as long
/// as the run, and are removed when this drops.
struct RunStates(Vec<PathBuf>);

impl Drop for RunStates {
    fn drop(&mut self) {
        for dir in &self.0 {
            let _ = ::store::remove_tree(dir);
        }
    }
}

/// The roots of the run `run` of `agent`'s shares, in share order, in the
/// store at `root`. Each copy-on-write share gets a directory of its own in
/// the run's pending directory, which this makes first, if the run has one.
/// A share of kept state that keeps only some names gets a directory of the
/// run's in the agent's state, which it returns too.
fn keep_pending(
    root: &Path,
    agent: &str,
    runs: &::store::Runs,
    run: &str,
    shares: Vec<Opened>,
) -> Result<(Vec<share::Root<File>>, RunStates), Error> {
    let kept = fail("can't keep the run's changes");
    let mut made = false;
    let mut roots = Vec::new();
    let mut run_states = RunStates(Vec::new());
    let names_shares = shares
        .iter()
        .filter(|opened| matches!(opened.mode, share::Mode::Names(_)))
        .count();
    let mut run_dir: Option<PathBuf> = None;
    let mut names_slot = 0usize;
    for opened in shares {
        let mode = match opened.mode {
            share::Mode::ReadOnly => share::Mode::ReadOnly,
            share::Mode::ReadWrite => share::Mode::ReadWrite,
            share::Mode::State => share::Mode::State,
            share::Mode::Overlay(work) => share::Mode::Overlay(work),
            share::Mode::Names(names) => {
                let beside = fail("can't keep the run's files beside the agent's state");
                let base = match &run_dir {
                    Some(dir) => dir.clone(),
                    None => {
                        let dir = ap::store::run_state(root, agent, run).map_err(&beside)?;
                        run_states.0.push(dir.clone());
                        run_dir = Some(dir.clone());
                        dir
                    }
                };
                let dir = if names_shares > 1 {
                    let sub = base.join(names_slot.to_string());
                    names_slot += 1;
                    DirBuilder::new()
                        .mode(0o700)
                        .create(&sub)
                        .map_err(&beside)?;
                    sub
                } else {
                    base
                };
                let directory = File::open(&dir);
                let (names, ()) = names.into_parts();
                let names = share::Names::new(names, directory.map_err(&beside)?);
                share::Mode::Names(names.map_err(&beside)?)
            }
            share::Mode::CopyOnWrite(()) => {
                if !made {
                    runs.create_pending(run).map_err(&kept)?;
                    made = true;
                }
                let dir = (runs.create_pending_share(run, &opened.host)).map_err(&kept)?;
                if opened.file.is_some() {
                    ap::pending::mark_file(&dir).map_err(&kept)?;
                }
                share::Mode::CopyOnWrite(File::open(dir).map_err(&kept)?)
            }
        };
        roots.push(share::Root {
            directory: opened.directory,
            file: opened.file,
            mode,
            rules: opened.rules,
        });
    }
    Ok((roots, run_states))
}

/// What a session's [`ModelRecorder`] needs to read and update `Agentfile.lock`.
struct ModelLock {
    directory: PathBuf,
    directory_id: Option<String>,
    harness: Harness,
    configured: Option<String>,
}

/// The agent's name, the store's root, the agent's layers with what
/// [`::store::Agents::hold_layers`] holds to keep them, its shares' roots, how
/// to start its harness, the network process's arguments, what it puts in
/// requests, what the run holds while it is active, its ports, bound, its
/// tier, the `POLICY` approved for its image, and the file that `--record`
/// makes, what its lockfile needs to record a model, and what a session's
/// client must approve before its VM starts.
type Prepared = (
    String,
    PathBuf,
    (Vec<LayerName>, HeldLayers),
    Vec<Opened>,
    // A session's run has a driver.
    (Start, Option<Driver>),
    Vec<OsString>,
    Injection,
    Active,
    Vec<(TcpListener, Forward)>,
    (Os, Policy, Credential, Option<NewFile>),
    ModelLock,
    Option<approval::Shares>,
);

/// What a run holds while it is active: the lock that marks it active in
/// its history, from [`hold_state`], and the agent's home, from
/// [`KeptHome::hold`].
struct Active {
    history: Option<File>,
    home: Option<KeptHome>,
}

/// The agent's home from `PERSIST home`, held for one run: the directory in
/// the store that keeps it, the `flock` that makes the run the agent's only
/// active one, and the paths beneath the home that the run leaves out.
struct KeptHome {
    host: PathBuf,
    lock: File,
    left_out: Vec<String>,
}

impl KeptHome {
    /// Takes the `flock` on the file beside `host` that marks a run of
    /// `agent` active in its home, from [`hold_state`], and fails with the
    /// name of the run that holds it. Then forgets what the run leaves
    /// out, in case an earlier run ended before it could. `ap run` forgets
    /// it again once the run has ended, with [`KeptHome::forget_ended`].
    fn hold(root: &Path, agent: &str, host: &Path, left_out: Vec<String>) -> Result<Self, Error> {
        let failed =
            |error: io::Error| Error::Failed(format!("can't keep the agent's home: {error}"));
        let Some(lock) = hold_state(host, true).map_err(failed)? else {
            return Err(only_one(root, agent, "`PERSIST home`"));
        };
        let home = KeptHome {
            host: host.to_owned(),
            lock,
            left_out,
        };
        home.forget().map_err(failed)?;
        Ok(home)
    }

    /// Forgets what the run leaves out of the home's upper layer, as SPEC.md's
    /// `PERSIST` says: every harness's login files, without `AUTH login`.
    fn forget(&self) -> io::Result<()> {
        let paths: Vec<Vec<u8>> = (self.left_out.iter())
            .map(|path| format!("{}/{path}", guest::share::UPPER).into_bytes())
            .collect();
        let paths: Vec<&[u8]> = paths.iter().map(Vec::as_slice).collect();
        share::records::forget(&self.host, &paths)
    }

    /// Forgets it once the run of `agent` has ended, if the home is still
    /// the run's. The run isn't active any more, so `ap reset`, `ap rm`, or
    /// `ap build` can have removed the home, and a later run made its own at
    /// the same path. Each removes a home, and the file of its `flock` with
    /// it, only while it holds the agent's lock, so this holds that too. A
    /// later run shares that lock while it starts, which can take long, so
    /// this doesn't wait for one that made a home of its own, or if the run
    /// leaves nothing out.
    fn forget_ended(&self, root: &Path, agent: &str) -> io::Result<()> {
        let lock = ap::store::state_lock(&self.host);
        let ours = || ::store::names(&lock, &self.lock);
        if self.left_out.is_empty() || !ours()? {
            return Ok(());
        }
        let _removing = ::store::Agents::new(root).lock(agent)?;
        match ours()? {
            true => self.forget(),
            false => Ok(()),
        }
    }
}

/// The error of a second run of `agent`, whose `line` lets one be active at a
/// time, with the name of the run that is.
fn only_one(root: &Path, agent: &str, line: &str) -> Error {
    let runs = ::store::Runs::new(root);
    let active = super::rm::runs_where(&runs, agent, |run| runs.active(run));
    let agent = called(agent);
    let other = match active.ok().and_then(|active| active.into_iter().next()) {
        Some(run) => format!("run {run} of {agent}"),
        None => format!("another run of {agent}"),
    };
    Error::Failed(format!(
        "{other} is active, and only one run of an agent with {line} can be active at a time"
    ))
}

/// How many random bytes a placeholder has. It holds them in hex.
const PLACEHOLDER_BYTES: usize = 16;

/// A new placeholder: random bytes from the kernel, in lowercase hex.
fn random_placeholder() -> io::Result<Vec<u8>> {
    let mut bytes = [0u8; PLACEHOLDER_BYTES];
    graviola::random::fill(&mut bytes).map_err(io::Error::other)?;
    Ok(bytes
        .iter()
        .flat_map(|byte| format!("{byte:02x}").into_bytes())
        .collect())
}

/// Builds the agent in `dir` for the run, as `ap build` does, and returns
/// its name.
fn rebuild(dir: PathBuf, args: &Args) -> Result<String, Error> {
    super::build::rebuild(dir, args.name.clone(), args.approve.clone()).map_err(failed_with_prefix)
}

/// The run's error for `message`, from the build or the approval. The run
/// says `ap: ` before its errors, as most of theirs do.
fn failed_with_prefix(message: String) -> Error {
    let message = message.strip_prefix("ap: ").unwrap_or(&message);
    Error::Failed(message.to_owned())
}

/// Your home, if `HOME` gives one, and the store's root.
#[derive(Clone)]
struct Places {
    home: Option<PathBuf>,
    root: PathBuf,
}

impl Places {
    /// Reads them from this process's environment.
    fn read() -> Result<Places, Error> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let root = ap::store::default_root(
            std::env::var_os("XDG_DATA_HOME").as_deref(),
            home.as_deref().map(Path::as_os_str),
        )
        .ok_or_else(|| {
            Error::Failed(
                "HOME isn't an absolute path, so there's no place for the store".to_owned(),
            )
        })?;
        Ok(Places { home, root })
    }
}

/// Everything the run of the agent that `args` names needs before its VM
/// starts.
fn start(args: &Args) -> Result<Prepared, Error> {
    start_image(args, || {
        let places = Places::read()?;
        let image = local(args, &places)?;
        Ok((places, image))
    })
}

/// The image of the agent that `args` names. SPEC.md's Run: a path is built
/// as `ap build` builds it, then run by the name the build gives it. A session
/// names its agent.
fn local(args: &Args, Places { home, root }: &Places) -> Result<Image, Error> {
    let fail = |message: String| Error::Failed(message);
    let name = match args.agent.as_bytes().strip_prefix(b"~/") {
        _ if args.session || !is_path(&args.agent) => args.agent.to_string_lossy().into_owned(),
        None => rebuild(PathBuf::from(&args.agent), args)?,
        Some(rest) => {
            let home = (home.as_deref().filter(|home| home.is_absolute())).ok_or_else(|| {
                fail(format!(
                    "HOME isn't an absolute path, so there's no {}",
                    output::chosen(args.agent.to_string_lossy())
                ))
            })?;
            // `~//dir` stays under the home, as in `HostPath::resolve`.
            let start = rest.iter().position(|byte| *byte != b'/');
            let rest = OsStr::from_bytes(&rest[start.unwrap_or(rest.len())..]);
            rebuild(home.join(rest), args)?
        }
    };
    let missing = || {
        fail(format!(
            "no agent is named {name}. Build one with `ap build`"
        ))
    };
    if !::store::valid_name(&name) {
        return Err(missing());
    }
    ::store::Agents::new(root)
        .get(&name)
        .map_err(|error| fail(error.to_string()))?
        .map(Image::local)
        .ok_or_else(missing)
}

/// Everything a run of the image that `find` finds needs before its VM
/// starts. It finds the image only once `args` can start a run, because that
/// can take a build. The store must already hold the image's layers, unless the
/// image has an export, which brings them.
fn start_image(
    args: &Args,
    find: impl FnOnce() -> Result<(Places, Image), Error>,
) -> Result<Prepared, Error> {
    let fail = |message: String| Error::Failed(message);
    if let Some(flag) = args.not_built {
        return Err(fail(format!("`ap run {flag}` is not built yet")));
    }
    // SPEC.md's Run, under **Desktop**: on Linux, the window needs a
    // Wayland socket.
    #[cfg(target_os = "linux")]
    if args.gui && ap::window::find_socket().is_err() {
        return Err(fail(
            "`ap run --gui` needs a Wayland socket, and this session has none".to_owned(),
        ));
    }
    let typed = match &args.shares[..] {
        [] => None,
        [only] => Some(only),
        _ => {
            return Err(fail("`ap run --share` can appear only once".to_owned()));
        }
    };
    let (Places { home, root }, image) = &find()?;
    let record = &image.record;
    let name = &record.name;
    let agent = called(name);
    let instructions = ap::store::declared(record).map_err(fail)?;
    let unreadable = |errors: Vec<agentfile::Error>| {
        let messages: Vec<String> = errors.into_iter().map(|error| error.message).collect();
        let messages = output::chosen(messages.join("; "));
        fail(format!("{agent} can't run: {messages}"))
    };
    let files = Files::read(&instructions).map_err(unreadable)?;
    let home_dir = home.clone().unwrap_or_default();
    let check = || {
        let approver = approval::Approver::from(args.approve.as_deref());
        let by = (approver, args.session);
        check_shares(root, image, &instructions, &files.share, &home_dir, by)
    };
    // No build here approved the secrets of an image with no local Agentfile,
    // so you do before `ap` reads one, which can run its command.
    let approved = match image.is_elsewhere() {
        true => Some(check()?),
        false => None,
    };
    // Its session would have to wait for its client here, which no command
    // needs yet.
    if let Some((_, Some(pending))) = &approved {
        return Err(fail(pending.refused()));
    }
    // SPEC.md's SECRET: each value comes from the host environment variable
    // of the secret's name, or else from its command, once for each name,
    // and a built agent's run without one fails before it asks anything.
    let secrets = Secrets::read(&instructions).map_err(unreadable)?;
    if let Some(seal) = secrets.seals.first() {
        return Err(fail(format!(
            "{agent} can't run: opening `SEAL {}` is not built yet",
            seal.name
        )));
    }
    let mut given = Vec::new();
    let mut hidden = Vec::new();
    for secret in &secrets.secrets {
        let shown = format!("`SECRET {}`", secret.name);
        let value = super::secret::value(&secret.name, &shown).map_err(fail)?;
        if secret.visible {
            given.push((secret.name.as_bytes().to_vec(), value));
            continue;
        }
        let placeholder = random_placeholder()
            .map_err(|error| fail(format!("can't make a placeholder: {error}")))?;
        given.push((secret.name.as_bytes().to_vec(), placeholder.clone()));
        hidden.push(Hidden {
            name: secret.name.clone(),
            value,
            placeholder,
            hosts: secret.hosts.clone(),
            required: false,
        });
    }
    // SPEC.md's AUTH: `key` and `token` read their variable as a secret
    // does. A key is hidden, and every request to its hosts must carry its
    // placeholder. A token is visible.
    let mut placeholder_given = None;
    let settings = Settings::read(&instructions).map_err(unreadable)?;
    let harness = settings.agent.harness;
    let login = secrets.auth == Some(Auth::Login);
    let credential = match secrets.auth {
        None => Credential::Unkept,
        Some(Auth::Login) => Credential::Login,
        Some(auth) => {
            let method = auth.name();
            let sign_in = ap::adapter::sign_in(harness, settings.provider(), auth)
                .ok_or_else(|| fail(format!("{agent} can't run: `AUTH {method}`")))?;
            let variable = sign_in.variable;
            let value =
                super::secret::value(variable, &format!("`AUTH {method}`")).map_err(fail)?;
            if sign_in.hosts.is_empty() {
                given.push((variable.as_bytes().to_vec(), value));
            } else {
                let placeholder = random_placeholder()
                    .map_err(|error| fail(format!("can't make a placeholder: {error}")))?;
                given.push((variable.as_bytes().to_vec(), placeholder.clone()));
                // Only a key has hosts.
                placeholder_given = Some(placeholder.clone());
                hidden.push(Hidden {
                    name: variable.to_owned(),
                    value,
                    placeholder,
                    hosts: sign_in.hosts.iter().map(|host| host.to_string()).collect(),
                    required: true,
                });
            }
            Credential::Variable(variable.to_owned())
        }
    };
    let kept = |state: State| (files.persist.iter()).any(|persist| persist.state == state);
    let (sessions, keeps_home) = (kept(State::Sessions), kept(State::Home));
    if args.resume && !sessions && !keeps_home {
        return Err(fail(format!(
            "{agent} keeps no sessions to resume. `ap run --resume` needs `PERSIST sessions` or `PERSIST home`"
        )));
    }
    let (checked, pending) = match approved {
        Some(approved) => approved,
        None => check()?,
    };
    let mut roots = Vec::new();
    for (share, (host, directory)) in files.share.iter().zip(&checked) {
        let shown = format!("`SHARE {}`", agentfile::print_argument(&share.source));
        let mode = match share.mode {
            ShareMode::CopyOnWrite => share::Mode::CopyOnWrite(()),
            ShareMode::ReadOnly => share::Mode::ReadOnly,
            ShareMode::ReadWrite => share::Mode::ReadWrite,
        };
        let opened = |error: io::Error| fail(format!("{shown}: {}", output::chosen(error)));
        // The share server serves this handle, so a symlink swapped in
        // since the check fails the run instead of being followed. A file
        // is served from the directory that holds it, by its name.
        let (directory, file) = match directory {
            true => (host.open().map_err(opened)?, None),
            false => {
                let (parent, name) = host.open_parent().map_err(opened)?;
                (parent, Some(name))
            }
        };
        roots.push(Opened {
            directory,
            file,
            mode,
            host: host.path().to_owned(),
            from_image: Vec::new(),
            overlay: false,
            rules: Vec::new(),
        });
    }
    let placed =
        GuestPath::read(&instructions, ap::store::directory_name(record)).map_err(unreadable)?;
    // Each share's guest path, in share order.
    let mut shares: Vec<String> = (files.share.iter())
        .map(|share| {
            (placed.iter())
                .find(|placed| placed.line == share.line)
                .map(|placed| placed.path.clone())
                .ok_or_else(|| fail(format!("line {} has no guest path", share.line)))
        })
        .collect::<Result<_, _>>()?;
    let sources = Sources::read(&instructions).map_err(unreadable)?;
    // SPEC.md's MODE: every `REPO` joins the harness's workspace too.
    let repos: Vec<String> = (sources.repo.iter())
        .map(|repo| {
            (placed.iter())
                .find(|placed| placed.line == repo.line)
                .map(|placed| placed.path.clone())
                .ok_or_else(|| fail(format!("line {} has no guest path", repo.line)))
        })
        .collect::<Result<_, _>>()?;
    // SPEC.md's `SHARE`: the share from `ap run --share` is copy-on-write,
    // needs no approval, and maps to `~/<directory name>`. SPEC.md's
    // Sessions: a session's `cwd` is that share, but where one of the
    // Agentfile's directory shares holds it already, the harness starts in
    // that share.
    let mut typed_host = None;
    let mut inside = None;
    let typed = match typed {
        None => None,
        Some(typed) => 'typed: {
            // It can be the build context, whose name you may not have chosen.
            let shown = output::chosen(typed.to_string_lossy());
            let shown = match args.session {
                true => format!("the session's cwd {shown}"),
                false => format!("`--share {shown}`"),
            };
            let opened = |error: io::Error| fail(format!("{shown}: {}", output::chosen(error)));
            let host = HostPath::resolve_typed(Path::new(typed)).map_err(opened)?;
            if !host.is_dir().map_err(opened)? {
                return Err(fail(format!("{shown}: it isn't a directory")));
            }
            if args.session {
                let directory_shares: Vec<(&Path, &str)> = (checked.iter().zip(&shares))
                    .filter(|((_, directory), _)| *directory)
                    .map(|((host, _), guest)| (host.path(), guest.as_str()))
                    .collect();
                inside = starts_inside(host.path(), &directory_shares)
                    .map_err(|message| fail(format!("{shown}: {message}")))?;
                if inside.is_some() {
                    break 'typed None;
                }
            }
            let name = (host.path().file_name())
                .ok_or_else(|| fail(format!("{shown}: it has no name to map to")))?
                .to_str()
                .ok_or_else(|| fail(format!("{shown}: its name isn't UTF-8")))?;
            let path = GuestPath::for_run_share(name, &placed)
                .map_err(|message| fail(format!("{shown}: {}", output::chosen(message))))?;
            roots.push(Opened {
                directory: host.open().map_err(opened)?,
                file: None,
                mode: share::Mode::CopyOnWrite(()),
                host: host.path().to_owned(),
                from_image: Vec::new(),
                overlay: false,
                rules: Vec::new(),
            });
            typed_host = Some(host.path().to_owned());
            Some(path)
        }
    };
    // SPEC.md's POLICY: from the `POLICY` approved for the agent's image.
    let policy = Policy::read(&instructions).map_err(unreadable)?;
    let calls = policy.allows_any();
    if args.gui && settings.os != Os::Desktop {
        return Err(fail(format!(
            "`ap run --gui` needs `OS {}`, and {agent} has `OS {}`",
            Os::Desktop.name(),
            settings.os.name()
        )));
    }
    // SPEC.md's Run, under **Recording**.
    let mut record_to = None;
    if let Some(path) = &args.record {
        if settings.os != Os::Desktop {
            return Err(fail(format!(
                "`ap run --record` needs `OS {}`, and {agent} has `OS {}`",
                Os::Desktop.name(),
                settings.os.name()
            )));
        }
        record_to = Some(recordable(path).map_err(fail)?);
    }
    // SPEC.md's NETWORK: rules from `--network` are for this run only, and
    // need no approval.
    let rules: Vec<String> = (args.network.iter())
        .map(|rule| {
            rule.to_str().map(str::to_owned).ok_or_else(|| {
                fail(format!(
                    "`--network={}` isn't UTF-8",
                    rule.to_string_lossy()
                ))
            })
        })
        .collect::<Result<_, _>>()?;
    let merged = agentfile::with_typed_network(&instructions, &rules).map_err(unreadable)?;
    Network::read(&merged).map_err(unreadable)?;
    // The build checked the rules against the harness's own hosts and the
    // resolver's pool, and so does the run, with the rules it adds.
    let reserved = ap::adapter::reserved(harness, settings.provider());
    let mut errors = agentfile::reserved(&merged, &reserved);
    errors.extend(ap::network::no_pool(&merged));
    if !errors.is_empty() {
        return Err(unreadable(errors));
    }
    // A build records that the agent has a `PROMPT`, though not the text,
    // which only the guest reads.
    let built_prompt = record
        .declared
        .iter()
        .any(|declared| declared.name == "PROMPT");
    // SPEC.md's PERSIST: a resumed session gets no `PROMPT`. SPEC.md's
    // Sessions: a session is neither headless nor interactive.
    let interactive = !args.session
        && (args.interactive
            || args
                .prompt
                .as_ref()
                .map_or(args.resume || !built_prompt, |prompt| prompt.is_empty()));
    let taking = match (args.session, interactive) {
        (true, _) => Taking::Session,
        (false, true) => Taking::Interactive,
        (false, false) => Taking::Headless,
    };
    let terminal = match interactive {
        true if !io::stdin().is_terminal() => {
            return Err(fail(
                "an interactive run needs a terminal on standard input. Give a prompt with `-p` to run headless"
                    .to_owned(),
            ));
        }
        true => {
            // Blocked before the size is read, a resize from here on waits
            // for the thread that takes it, as does a signal that ends
            // `ap run`.
            // SAFETY: the set is valid, and a null old set is allowed.
            unsafe {
                libc::pthread_sigmask(libc::SIG_BLOCK, &taken_signals(), std::ptr::null_mut())
            };
            Some(terminal_size(libc::STDIN_FILENO))
        }
        false => None,
    };
    let mut env = BTreeMap::new();
    let path = match settings.os {
        Os::Minimal => PATH.to_owned(),
        Os::Standard | Os::Desktop => format!("{TOOLCHAINS}:{PATH}"),
    };
    env.insert(b"PATH".to_vec(), path.into_bytes());
    // Where the guest puts the program that asks `ap run` to open a URL.
    env.insert(b"BROWSER".to_vec(), OPENER.as_bytes().to_vec());
    for variable in &secrets.env {
        let value = expand(&variable.value).map_err(|unset| {
            fail(format!(
                "`ENV {}` reads ${unset}, which isn't set",
                variable.key
            ))
        })?;
        env.insert(variable.key.as_bytes().to_vec(), value);
    }
    // A visible secret's value, and a hidden one's placeholder.
    env.extend(given);
    // SPEC.md fixes these, so `ENV` can't change them.
    for (key, value) in [("HOME", HOME), ("USER", "agent"), ("LOGNAME", "agent")] {
        env.insert(key.as_bytes().to_vec(), value.as_bytes().to_vec());
    }
    // Where the Agentfile alone starts the harness. A relative
    // `PERMISSIONS` rule holds there too when `--share`, or a session's
    // `cwd`, moves the working directory.
    let own_directory = working_directory(
        files.workdir.as_ref(),
        (shares.iter().zip(&checked))
            .map(|(path, (_, directory))| (path.as_str(), *directory))
            .chain(repos.iter().map(|repo| (repo.as_str(), true))),
    );
    let directory = (inside.as_deref().or(typed.as_deref()))
        .unwrap_or(&own_directory)
        .to_owned();
    // SPEC.md's PERSIST: one history for each host directory, which is the
    // directory share the harness starts in, or one it starts beneath, or
    // else one for the agent. Its guest path comes with it.
    let started_in = typed_host.zip(typed.clone()).or_else(|| {
        (shares.iter().zip(&checked))
            .filter(|(_, (_, directory))| *directory)
            .find(|(path, _)| Path::new(&directory).starts_with(path))
            .map(|(path, (host, _))| (host.path().to_owned(), path.clone()))
    });
    let RunFiles {
        mut written,
        absent,
    } = ap::adapter::run_files(harness, &directory, placeholder_given.as_deref(), login);
    // SPEC.md's SECRET: git signs in to `github.com` with a token bound to
    // it, as the proxy reads the host.
    let bound = |token: &&str| {
        (secrets.secrets.iter())
            .filter(|secret| secret.name == *token)
            .any(|secret| (secret.hosts.iter()).any(|host| same_host(host, "github.com")))
    };
    if let Some(token) = ap::adapter::GIT_TOKENS.into_iter().find(bound) {
        let placeholder = (hidden.iter())
            .find(|secret| secret.name == token)
            .map(|secret| secret.placeholder.as_slice());
        written.push((
            ap::adapter::GIT_CONFIG,
            ap::adapter::git_config(token, placeholder),
        ));
    }
    shares.extend(typed);
    // The harness layer is named for the version the build locked.
    let version = (record.layers.iter())
        .find_map(|layer| ap::lock::labeled_version(&layer.instruction, harness))
        .ok_or_else(|| {
            let shown = ap::adapter::name(harness);
            fail(format!("{agent} has no {shown} layer"))
        })?;
    // The adapter's variables come after `ENV`'s, so they win.
    for (key, value) in ap::adapter::environment(&settings, version) {
        env.insert(key.into_bytes(), value.into_bytes());
    }
    // The share from `--share` is a directory.
    let kinds = (checked.iter().map(|(_, directory)| *directory)).chain(std::iter::repeat(true));
    // Owned, because the shares of kept state join `shares` below.
    let shared: Vec<(String, bool)> = (shares.iter().cloned().zip(kinds))
        .chain(repos.iter().map(|repo| (repo.clone(), true)))
        .collect();
    let directories = ap::adapter::workspace(
        shared
            .iter()
            .map(|(path, directory)| (path.as_str(), *directory)),
    );
    // A build records each `MCP` line, which the adapter wrote a file for.
    let mcp = (record.declared.iter()).any(|declared| declared.name == "MCP");
    let layers: Vec<LayerName> = (record.layers.iter())
        .map(|layer| LayerName {
            digest: layer.digest.clone(),
            instruction: layer.instruction.clone(),
        })
        .collect();
    // Held from before the run makes and opens the agent's persisted state
    // until its record is locked and its run process has opened the layers,
    // so `ap rm` and rebuilds of the agent wait, and never remove the state
    // it serves, find the run finished, or free a layer it is about to read.
    let digests: Vec<&str> = layers.iter().map(|layer| layer.digest.as_str()).collect();
    let held_layers = loop {
        if let Some(export) = &image.export {
            (export.bring(&::store::Layers::new(root))).map_err(|error| fail(error.to_string()))?;
        }
        let held = ::store::Agents::new(root).hold_layers(name, &digests);
        match held.map_err(|error| fail(format!("can't read the agent: {error}")))? {
            Some(held) => break held,
            // Another `ap` freed a layer before the run held it.
            None if image.export.is_some() => {}
            None => {
                return Err(fail(format!(
                    "{agent} was removed or rebuilt while the run started"
                )));
            }
        }
    };
    // The sign-in, the history, and the home aren't part of the harness's
    // workspace.
    let (persisted, variables) = ap::adapter::persisted(harness, login, sessions, keeps_home);
    let sign_in_shares = persisted
        .iter()
        .filter(|kept| matches!(kept.keeps, Keeps::SignIn(_)))
        .count();
    let mut history = None;
    let mut kept_home = None;
    for kept in persisted {
        let named = harness.name();
        let overlay = matches!(kept.keeps, Keeps::Home(_));
        let (what, host, mode) = match kept.keeps {
            Keeps::SignIn(names) => {
                let names =
                    (names.iter()).map(|name| CString::new(*name).map_err(io::Error::other));
                let names = names.collect::<io::Result<_>>();
                let mode = names.and_then(|names| share::Names::new(names, ()));
                let mut host = ap::store::login(root, name, named);
                if sign_in_shares > 1 {
                    let sub = kept
                        .path
                        .strip_prefix("/home/agent/")
                        .unwrap_or(kept.path)
                        .trim_start_matches(['/', '.'])
                        .replace('/', "-");
                    host = host.and_then(|dir| {
                        let sub = dir.join(sub);
                        ::store::create_private_dir(&sub)?;
                        Ok(sub)
                    });
                }
                ("sign-in", host, mode.map(share::Mode::Names))
            }
            Keeps::Sessions => {
                let host = started_in.as_ref().map(|(host, _)| host.as_path());
                let host = ap::store::sessions(root, name, named, host);
                ("sessions", host, Ok(share::Mode::State))
            }
            Keeps::Home(left_out) => {
                let host = ap::store::home(root, name);
                if let Ok(host) = &host {
                    kept_home = Some(KeptHome::hold(root, name, host, left_out)?);
                    // Each `REPO` line has one layer, in the lines' order.
                    let digests = (record.layers.iter())
                        .filter(|layer| layer.instruction.starts_with("REPO "))
                        .map(|layer| layer.digest.clone());
                    ap::pending::settle(root, name, repos.iter().cloned().zip(digests).collect())
                        .map_err(|error| fail(format!("can't keep the agent's home: {error}")))?;
                }
                let work = CString::new(guest::share::WORK).map_err(io::Error::other);
                ("home", host, work.map(share::Mode::Overlay))
            }
        };
        let failed = |error: io::Error| fail(format!("can't keep the agent's {what}: {error}"));
        let host = host.map_err(failed)?;
        if kept.history {
            history = Some(host.clone());
        }
        roots.push(Opened {
            directory: File::open(&host).map_err(failed)?,
            file: None,
            mode: mode.map_err(failed)?,
            host,
            from_image: (kept.from_image.iter())
                .map(|path| path.as_bytes().to_vec())
                .collect(),
            overlay,
            rules: Vec::new(),
        });
        shares.push(kept.path.to_owned());
    }
    // Each guest path at which runs had the host directory of the history.
    // OpenCode has one history for every directory, so a path that another one
    // had too doesn't tell whose session ran there.
    let in_guest = ap::adapter::session_resume(harness) == SessionResume::Guest;
    let shown_at = match &started_in {
        Some((host, guest)) if history.is_some() || keeps_home => {
            ap::store::sessions(root, name, harness.name(), Some(host))
                .and_then(|history| {
                    let shown_at = ap::store::shown_at(&history, guest)?;
                    match in_guest {
                        true => ap::store::alone_at(&history, shown_at),
                        false => Ok(shown_at),
                    }
                })
                .map_err(|error| fail(format!("can't keep the agent's sessions: {error}")))?
        }
        _ => Vec::new(),
    };
    for (key, value) in variables {
        env.insert(key.as_bytes().to_vec(), value.as_bytes().to_vec());
    }
    // What the build put at `path` in the harness configuration layer.
    let configured = |path: &str| -> Result<Option<Vec<u8>>, String> {
        (record.layers.iter().rev())
            .find(|layer| layer.instruction == super::build::CONFIGURATION)
            .map(|layer| {
                let mut image = ::store::Layers::new(root).open(&layer.digest)?;
                erofs::read_file(&mut image, path.as_bytes())
            })
            .transpose()
            .map(Option::flatten)
            .map_err(|error| format!("can't read the agent's configuration: {error}"))
    };
    // A resumed session gets no `PROMPT`, as `interactive` says. A session's
    // prompts are ACP's.
    let prompt = match args.resume {
        true => Some(args.prompt.clone().unwrap_or_default()),
        false => args.prompt.clone(),
    };
    let run_context = RunContext {
        settings: &settings,
        auth: secrets.auth,
        version,
        taking,
        resume: args.resume,
        keeps_home,
        directory: &directory,
        workspace: &directories,
        env: &env,
        root,
        layers: &record.layers,
        prompt_path: super::build::PROMPT,
        configured: &configured,
    };
    let prepared = ap::adapter::prepare_run(&run_context, prompt).map_err(fail)?;
    for (key, value) in prepared.env {
        env.insert(key.into_bytes(), value.into_bytes());
    }
    // SPEC.md's PERMISSIONS: each share's server enforces the rules that
    // cover it.
    let mut mounts: Vec<Mount> = (shares.iter().zip(&roots))
        .map(|(path, opened)| {
            let directory = opened.file.is_none();
            // As the run starts, a directory share shows the guest what
            // your host holds.
            let shows = (directory && !opened.mode.keeps()).then_some(&opened.directory);
            Mount {
                path,
                directory,
                shows: shows.map(Shows::Host),
            }
        })
        .collect();
    // Only a `-` rule and the working directory of the session to resume
    // follow the symlinks in persisted state.
    let denies = files.permissions.iter().any(|rule| !rule.allow);
    let follows = args.resume || denies;
    let store = ::store::Layers::new(root);
    // The image's layers, from the bottom up, each opened as it is reached.
    let open_layers = || (record.layers.iter()).map(|layer| store.open(&layer.digest));
    let kept: Vec<Option<Symlinks>> = (shares.iter().zip(&roots))
        .map(|(path, opened)| {
            if !(follows && opened.mode.keeps()) {
                return Ok(None);
            }
            let symlinks = match opened.overlay {
                // The boot says which layer it can't read. A `-` rule can't
                // go without what that layer holds.
                true => {
                    let layers = open_layers().filter(|layer| denies || layer.is_ok());
                    Symlinks::home(&opened.host, layers, path)
                }
                false => Symlinks::kept(&opened.host),
            };
            symlinks.map(Some).map_err(|error| {
                let (path, error) = (output::chosen(path), output::chosen(error));
                fail(format!("can't read the symlinks in `{path}`: {error}"))
            })
        })
        .collect::<Result<_, _>>()?;
    for (mount, kept) in mounts.iter_mut().zip(&kept) {
        mount.shows = mount.shows.or(kept.as_ref().map(Shows::Kept));
    }
    // Each guest path at which the session to resume can have run.
    let looks_in = args.resume.then(|| {
        // The boot says which layer it can't read.
        let in_image = |at: &Path| image_symlink(open_layers(), at).ok()?;
        let resolves = |path: &str| resolves_to(path, &mounts, in_image);
        let guest = started_in.as_ref().map(|(_, guest)| resolves(guest));
        // Where an earlier share's path leads in this image, and the path
        // itself, which that run's image may have resolved another way.
        let shown_at: Vec<String> = (shown_at.iter())
            .flat_map(|path| [resolves(path), path.clone()])
            .collect();
        at_each(&resolves(&directory), guest.as_deref(), &shown_at)
    });
    let placed = place_rules(&files.permissions, &[&directory, &own_directory], &mounts)
        .map_err(unreadable)?;
    for (opened, mut rules) in roots.iter_mut().zip(placed) {
        for rule in &mut rules {
            // A file share's server sees the file by its name in its root,
            // and an overlay's sees the home in the upper layer's directory.
            if let Some(name) = &opened.file {
                rule.path = name.clone();
            } else if opened.overlay {
                rule.path = in_upper(&rule.path);
            }
        }
        opened.rules = rules;
    }
    let session_lock = ap::adapter::session_lock(harness);
    let held = |error: io::Error| fail(format!("can't hold the agent's sessions: {error}"));
    let active = (history.as_deref())
        .map(|history| hold_state(history, args.resume || session_lock.is_exclusive()))
        .transpose()
        .map_err(held)?;
    // SPEC.md's PERSIST: `--resume` resumes the latest session in the
    // working directory, which no other run is active in. Some harnesses hold
    // a session history or sign-in alone, or find the resumed session inside
    // the guest. The directory of `SHARE .` has the name of the build context.
    let shown = output::chosen(&directory).to_string();
    if let Some(None) = active {
        return Err(match (session_lock, args.resume) {
            (SessionLock::Agent(line), _) => only_one(root, name, line),
            (_, true) => fail(format!(
                "another run of {agent} is active in {shown}, so its session can't be resumed"
            )),
            (SessionLock::Directory(who), false) => fail(format!(
                "another run of {agent} is active in {shown}, and only one run of {who} \
                 can use a session history at a time"
            )),
            (SessionLock::Shared, false) => unreachable!("a shared lock never blocks"),
        });
    }
    let resumed = match (&looks_in, &history) {
        (None, _) => None,
        (Some(_), _) if in_guest => None,
        (Some(directories), Some(history)) => {
            let latest = ap::pending::keeps(history)
                .and_then(|keeps| {
                    let tree = history.join("tree");
                    ap::adapter::latest_session(harness, &tree, &keeps, directories)
                })
                .map_err(|error| fail(format!("can't read the agent's sessions: {error}")))?
                .ok_or_else(|| fail(format!("{agent} has no session in {shown} to resume")))?;
            Some(latest)
        }
        (Some(_), None) => unreachable!("a run that resumes keeps sessions"),
    };
    let active = Active {
        history: active.flatten(),
        home: kept_home,
    };
    if let Some(history) = &active.history
        && !session_lock.is_exclusive()
    {
        // Other runs in the directory can start from here.
        history.lock_shared().map_err(held)?;
    }
    let plugins = ap::adapter::plugin_dirs(harness, root, &record.layers)
        .map_err(|error| fail(format!("can't read the agent's plugins: {error}")))?;
    let argv = harness_argv(
        (&settings, secrets.auth, calls),
        version,
        taking,
        (mcp, &plugins),
        shared
            .iter()
            .map(|(path, directory)| (path.as_str(), *directory)),
        resumed.as_ref().map(|(id, _)| id.as_str()),
    );
    let argv = ap::adapter::finish_argv(
        argv,
        &settings,
        name,
        &directory,
        looks_in.as_deref(),
        prepared.adapter_prompt.as_deref(),
    );

    let session_files = (!args.session)
        .then(|| {
            let ran_in = resumed.as_ref().map_or(&directory, |(_, ran_in)| ran_in);
            ap::adapter::session_files(harness, ran_in)
        })
        .flatten();
    let has_prior_sessions = args.resume || history.is_some() || keeps_home;
    let replay = (!args.session)
        .then(|| {
            ap::adapter::replay(
                harness,
                looks_in.as_deref(),
                has_prior_sessions,
                resumed.as_ref().map(|(id, _)| id.clone()),
                |key| env.contains_key(key.as_bytes()),
            )
        })
        .flatten();
    let start = Start {
        argv,
        env: env.into_iter().collect(),
        directory: directory.into_bytes(),
        shares: (shares.into_iter().zip(&roots))
            .map(|(path, opened)| GuestShare {
                path: path.into_bytes(),
                file: (opened.file.as_ref()).map(|name| name.as_bytes().to_vec()),
                from_image: opened.from_image.clone(),
                overlay: opened.overlay,
            })
            .collect(),
        files: [guest_files(written), guest_files(prepared.files)].concat(),
        absent_files: guest_files(absent),
        // The network process makes the run's authority, once it starts.
        authority: Vec::new(),
        transcripts: ap::adapter::transcripts(harness, taking).map(Into::into),
        servers: ap::adapter::held_servers(harness, taking),
        session_files,
        replay,
        prompt: prepared.prompt,
        terminal,
    };
    let driver = args
        .session
        .then(|| ap::adapter::driver(&settings, version, secrets.auth));
    // SPEC.md's Run, under **Size**.
    let size = runs::request_size((start.clone(), driver.clone()))
        .map_err(|error| fail(error.to_string()))?;
    if size > runs::LONGEST_REQUEST {
        let prompt = match &args.prompt {
            Some(prompt) => format!("a prompt of {} bytes and ", prompt.len()),
            None => String::new(),
        };
        return Err(fail(format!(
            "{prompt}the arguments, environment, and files that start {agent} take {size} bytes, \
             and at most {} fit",
            runs::LONGEST_REQUEST
        )));
    }
    let network = ap::network::arguments(reserved.hosts, &merged);
    let injection = Injection::new(settings.agent.harness, hidden);
    let model_lock = ModelLock {
        // An image with no local Agentfile has no lockfile here, even if its
        // builder's directory is one here too.
        directory: match image.is_elsewhere() {
            true => PathBuf::new(),
            false => PathBuf::from(&record.directory),
        },
        directory_id: record.directory_id.clone(),
        harness: settings.agent.harness,
        configured: settings.model.clone(),
    };
    let ports = bind_ports(&files.port, ap::listen_on_loopback).map_err(fail)?;
    Ok((
        name.clone(),
        root.clone(),
        (layers, held_layers),
        roots,
        (start, driver),
        network,
        injection,
        active,
        ports,
        (settings.os, policy, credential, record_to),
        model_lock,
        pending,
    ))
}

/// Binds the host side of each `PORT` on `127.0.0.1`, by SPEC.md's PORT
/// section: its host port, or else its guest port, or the next free one
/// above it if that is taken. A host port that is taken fails the run, and
/// so does any failure but a taken port. Each port is tried at its own
/// number before any moves, those with a host port first, so that no port
/// that moves takes another's own number. `listen` binds one port. Returns
/// each, in file order.
fn bind_ports<L>(
    ports: &[Port],
    listen: impl Fn(u16) -> io::Result<L>,
) -> Result<Vec<(L, Forward)>, String> {
    let bind =
        |host: u16, guest: u16| listen(host).map(|listener| (listener, Forward { host, guest }));
    let shown = |port: &Port| match port.host {
        Some(host) => format!("`PORT {} {host}`", port.guest),
        None => format!("`PORT {}`", port.guest),
    };
    let failed = |port: &Port, host: u16, error: io::Error| match error.kind() {
        io::ErrorKind::AddrInUse => format!("{}: port {host} on 127.0.0.1 is taken", shown(port)),
        _ => format!(
            "{}: can't bind port {host} on 127.0.0.1: {error}",
            shown(port)
        ),
    };
    let mut bound: Vec<Option<(L, Forward)>> = ports.iter().map(|_| None).collect();
    let mut order: Vec<usize> = (0..ports.len()).collect();
    order.sort_by_key(|index| ports[*index].host.is_none());
    for index in order {
        let port = &ports[index];
        let host = port.host.unwrap_or(port.guest);
        match bind(host, port.guest) {
            Ok(forward) => bound[index] = Some(forward),
            Err(error) if port.host.is_none() && error.kind() == io::ErrorKind::AddrInUse => {}
            Err(error) => return Err(failed(port, host, error)),
        }
    }
    for (slot, port) in bound.iter_mut().zip(ports) {
        if slot.is_some() {
            continue;
        }
        let above = port.guest.checked_add(1).map(|first| first..=u16::MAX);
        for host in above.into_iter().flatten() {
            match bind(host, port.guest) {
                Ok(forward) => {
                    *slot = Some(forward);
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::AddrInUse => {}
                Err(error) => return Err(failed(port, host, error)),
            }
        }
        if slot.is_none() {
            return Err(format!(
                "{}: no port above {} is free on 127.0.0.1",
                shown(port),
                port.guest
            ));
        }
    }
    Ok(bound.into_iter().flatten().collect())
}

/// Opens the file whose `flock` marks the runs active in `state`, a history,
/// a home, or OpenCode's sign-in, from [`ap::store::state_lock`], and takes
/// that lock: shared, so runs in one directory can be active together, or
/// `alone` and without waiting, which gives `None` while another run holds it. A run that
/// resumes holds its history's alone, and shares it once it has read the
/// history. A run holds its home's or its sign-in's alone. The lock lasts as long as the
/// file is open, and a process that `ap run` starts doesn't inherit it. The
/// file is open to read and to write, because NFSv4 needs the one to share
/// the lock, and the other to hold it alone.
fn hold_state(state: &Path, alone: bool) -> io::Result<Option<File>> {
    let file = File::options()
        .read(true)
        .create(true)
        .append(true)
        .mode(0o600)
        .open(ap::store::state_lock(state))?;
    if !alone {
        file.lock_shared()?;
        return Ok(Some(file));
    }
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

/// `files`, by guest path, as the guest takes them.
fn guest_files(files: Vec<(impl AsRef<str>, Vec<u8>)>) -> Vec<GuestFile> {
    (files.into_iter())
        .map(|(path, contents)| GuestFile {
            path: path.as_ref().as_bytes().to_vec(),
            contents,
        })
        .collect()
}

/// The harness's command line up to the prompt, for the agent's `settings`,
/// whose `POLICY` allows it to call an agent if `calls`, taking its prompts
/// as `taking` says, for the `version` the build locked and the guest paths
/// of the run's shares and repositories, each with whether it is a
/// directory. SPEC.md's MODE section: each of them joins the harness's
/// workspace. SPEC.md's MCP and PLUGIN sections: `extensions` gives whether
/// the agent has an `MCP` line and the directories of its plugins. SPEC.md's
/// PERSIST: the session `resumed` is resumed, after every other option.
fn harness_argv<'a>(
    (settings, auth, calls): (&Settings, Option<Auth>, bool),
    version: &str,
    taking: Taking,
    (mcp, plugins): (bool, &[String]),
    shares: impl IntoIterator<Item = (&'a str, bool)>,
    resumed: Option<&str>,
) -> Vec<String> {
    let workspace = ap::adapter::workspace(shares);
    let mut argv = vec![super::build::harness_path(settings.agent.harness)];
    argv.extend(ap::adapter::run_arguments(
        (settings, auth, calls),
        version,
        taking,
        (mcp, plugins),
        &workspace,
        resumed,
    ));
    argv
}

/// Each share's source as it resolves now, and whether it is a directory, in
/// share order.
type Resolved = Vec<(HostPath, bool)>;

/// The instructions whose grants only a build uses.
const BUILD_ONLY: [&str; 5] = ["ADD", "REPO", "PLUGIN", "SKILL", "MCP"];

/// Checks each `SHARE` again, as SPEC.md's SHARE and Grants sections say a
/// run does: a relative source needs the build context to be where it was,
/// every source must still exist and be the kind it was at build time, and
/// what it resolves to now must be approved by `approver`, or, for a
/// `session`, by its client. An image with no local Agentfile has no build
/// context, so each of its shares is a grant, and its other grants must be
/// approved here too. It returns the shares as [`Resolved`], with what a
/// session's client must approve before its VM starts.
fn check_shares(
    root: &Path,
    image: &Image,
    instructions: &[Instruction],
    shares: &[Share],
    home: &Path,
    (approver, session): (approval::Approver, bool),
) -> Result<(Resolved, Option<approval::Shares>), Error> {
    let fail = |message: String| Error::Failed(message);
    // With no shares, nothing widens what a build approved, but a file must
    // still list the run's grants.
    let elsewhere = image.is_elsewhere();
    if shares.is_empty() && !elsewhere && matches!(approver, approval::Approver::Terminal) {
        return Ok((Vec::new(), None));
    }
    let context = image.context.as_path();
    let relative =
        |source: &str| !(source.starts_with('/') || source == "~" || source.starts_with("~/"));
    if shares.iter().any(|share| relative(&share.source)) {
        let now = context.canonicalize().map_err(|error| {
            fail(format!(
                "the agent was built from {}, which can't be found now: {error}",
                output::chosen(context.display())
            ))
        })?;
        if now != context {
            return Err(fail(format!(
                "the agent was built from {}, which is now {}. Build it again where it is",
                output::chosen(context.display()),
                output::chosen(now.display())
            )));
        }
    }
    let word = |directory: bool| match directory {
        true => "directory",
        false => "file",
    };
    // Each source resolves once, so the shares that name it are served
    // what its approval checks, even if it moves in between.
    let mut resolved: HashMap<&str, (bool, HostPath)> = HashMap::new();
    let mut checked = Vec::new();
    for share in shares {
        if let Some((directory, host)) = resolved.get(share.source.as_str()) {
            checked.push((host.clone(), *directory));
            continue;
        }
        let shown = format!("`SHARE {}`", agentfile::print_argument(&share.source));
        let host = HostPath::resolve_pinned(&share.source, context, home)
            .map(|host| match elsewhere {
                true => host.without_context(),
                false => host,
            })
            .and_then(|host| Ok((host.is_dir()?, host)));
        let (directory, host) =
            host.map_err(|error| fail(format!("{shown}: {}", output::chosen(error))))?;
        let built = (image.record.kinds.iter())
            .find(|kind| kind.source == share.source)
            .ok_or_else(|| {
                fail(format!(
                    "{shown}: the agent was built before `ap` recorded what its shares are. Build it again"
                ))
            })?;
        if built.directory != directory {
            return Err(fail(format!(
                "{shown}: it was a {} when the agent was built, and is a {} now",
                word(built.directory),
                word(directory)
            )));
        }
        resolved.insert(share.source.as_str(), (directory, host.clone()));
        checked.push((host, directory));
    }
    // What a build read isn't this host's to approve, and an `ADD` source may
    // not even be here.
    let used: Vec<Instruction> = (instructions.iter())
        .filter(|instruction| !BUILD_ONLY.contains(&instruction.name.as_str()))
        .cloned()
        .collect();
    let grants = ap::approval::grants(&used, |text| {
        resolved
            .get(text)
            .map(|(_, host)| host.clone())
            .ok_or_else(|| io::Error::other(format!("{text} wasn't resolved")))
    })
    .map_err(|errors| {
        let messages: Vec<String> = errors.into_iter().map(|error| error.message).collect();
        fail(messages.join("; "))
    })?;
    let approvals = ::store::Approvals::new(root);
    let now = approval::Shares::check(&approvals, image.approval.clone(), grants)
        .map_err(failed_with_prefix)?;
    // SPEC.md's Questions: a session asks in its first turn.
    if session && !now.approved() {
        return Ok((checked, Some(now)));
    }
    now.approve(&approvals, approver)
        .map_err(failed_with_prefix)?;
    Ok((checked, None))
}

/// An `ENV` value with its variables read from this process's environment,
/// or the name of the first variable that is unset and has no default.
fn expand(value: &[Part]) -> Result<Vec<u8>, String> {
    let mut expanded = Vec::new();
    for part in value {
        match part {
            Part::Literal(text) => expanded.extend_from_slice(text.as_bytes()),
            Part::Variable { name, default } => {
                let found = std::env::var_os(name).map(OsString::into_vec);
                match (found, default) {
                    (Some(found), Some(default)) if found.is_empty() => {
                        expanded.extend_from_slice(default.as_bytes());
                    }
                    (Some(found), _) => expanded.extend_from_slice(&found),
                    (None, Some(default)) => expanded.extend_from_slice(default.as_bytes()),
                    (None, None) => return Err(name.clone()),
                }
            }
        }
    }
    Ok(expanded)
}

/// Where the Agentfile starts the harness in the guest, by SPEC.md's Run
/// section: its `WORKDIR`, then its only directory `SHARE` or `REPO`, then
/// the agent's home. `placed` is each `SHARE` and `REPO`, as its guest path
/// and whether it is a directory. The share from `ap run --share` comes
/// before all of these.
pub(super) fn working_directory<'a>(
    workdir: Option<&Workdir>,
    placed: impl IntoIterator<Item = (&'a str, bool)>,
) -> String {
    if let Some(workdir) = workdir {
        return GuestPath::absolute(&workdir.path);
    }
    let mut directories = (placed.into_iter()).filter(|(_, directory)| *directory);
    match (directories.next(), directories.next()) {
        (Some((only, _)), None) => only.to_owned(),
        _ => HOME.to_owned(),
    }
}

/// Where a session whose `cwd` is `host`, a canonical path, starts in the
/// guest when one of `shares`, the Agentfile's directory shares, each as
/// its canonical host path and its guest path, holds it: in the nearest
/// one, at the rest of `cwd` beneath it.
fn starts_inside(host: &Path, shares: &[(&Path, &str)]) -> Result<Option<String>, String> {
    let nearest = (shares.iter())
        .filter_map(|(share, guest)| Some((host.strip_prefix(share).ok()?, *guest)))
        .min_by_key(|(rest, _)| rest.as_os_str().len());
    let Some((rest, guest)) = nearest else {
        return Ok(None);
    };
    let rest = rest.to_str().ok_or("its path isn't UTF-8")?;
    Ok(Some(GuestPath::absolute(&format!("{guest}/{rest}"))))
}

/// Where the server of an overlay's share has `path`, which is beneath the
/// overlay's root.
fn in_upper(path: &CStr) -> CString {
    let upper = guest::share::UPPER.as_bytes();
    let path = match path.to_bytes() {
        b"" => upper.to_vec(),
        path => [upper, b"/", path].concat(),
    };
    CString::new(path).expect("neither part holds a NUL")
}

/// A place in the guest that a `PERMISSIONS` rule can cover: the guest path
/// of a share or of persisted state, and whether it is a directory.
#[derive(Clone, Copy)]
pub(super) struct Mount<'a> {
    pub path: &'a str,
    pub directory: bool,
    /// What a directory shows the guest as the run starts, where the run
    /// follows the symlinks a rule's path passes through. A build has none,
    /// and follows none.
    pub shows: Option<Shows<'a>>,
}

/// What a [`Mount`] shows the guest.
#[derive(Clone, Copy)]
pub(super) enum Shows<'a> {
    /// A directory on your host, as the run opened it.
    Host(&'a File),
    /// Persisted state, by the symlinks in it.
    Kept(&'a Symlinks),
}

impl Shows<'_> {
    /// The target of the symlink at `path`, which is beneath the mount's
    /// root, if one is there.
    fn symlink_at(self, path: &Path) -> Option<PathBuf> {
        match self {
            Shows::Host(host) => paths::symlink_beneath(host, path),
            Shows::Kept(symlinks) => symlinks.at(path),
        }
    }

    /// Each symlink beneath `path`, as [`paths::symlinks_beneath`] says.
    fn symlinks_beneath(
        self,
        path: &Path,
        looks_at: impl Fn(&Path, bool) -> bool,
    ) -> Result<Vec<PathBuf>, (PathBuf, io::Error)> {
        match self {
            Shows::Host(host) => paths::symlinks_beneath(host, path, looks_at),
            Shows::Kept(symlinks) => Ok(symlinks.beneath(path, looks_at)),
        }
    }
}

/// The mount that serves the guest path `path`, the nearest directory share
/// above it or the file share that is it, and what remains of `path`
/// beneath it.
fn serving<'p>(path: &'p Path, mounts: &[Mount]) -> Option<(usize, &'p Path)> {
    (mounts.iter().enumerate())
        .filter(|(_, mount)| mount.directory || Path::new(mount.path) == path)
        .filter_map(|(index, mount)| Some((index, path.strip_prefix(mount.path).ok()?)))
        .max_by_key(|(index, _)| mounts[*index].path.len())
}

/// Each mount that a rule for the guest path `path` covers, with the path
/// beneath its root that the rule names: the mount that serves `path`, for
/// what remains of it, and each mount beneath `path`, for its whole root.
fn covering<'p>(path: &'p Path, mounts: &[Mount]) -> Vec<(usize, &'p Path)> {
    let under = (mounts.iter().enumerate())
        .filter(|(_, mount)| Path::new(mount.path) != path)
        .filter(|(_, mount)| Path::new(mount.path).starts_with(path))
        .map(|(index, _)| (index, Path::new("")));
    serving(path, mounts).into_iter().chain(under).collect()
}

/// The most symlinks that the guest's kernel follows in one path, Linux's
/// `MAXSYMLINKS`.
const MOST_SYMLINKS: usize = 40;

/// The target of the symlink that the guest sees at the guest path `path`,
/// as a mount that `shows` one has it, if one is there.
fn symlink_at(path: &Path, mounts: &[Mount]) -> Option<PathBuf> {
    let (index, rest) = serving(path, mounts)?;
    mounts[index].shows?.symlink_at(rest)
}

/// What [`leads_to`] found at each guest path it looked at, so that the
/// thousands of symlinks a directory can hold look at the way to each other
/// once.
type Targets = HashMap<PathBuf, Option<PathBuf>>;

/// The guest path that `left` names beneath `path`, if `left` holds only
/// names. A `..` in it goes up from where `path` leads, which isn't known
/// until the guest's kernel follows it.
fn through(path: &Path, left: &Path) -> Option<PathBuf> {
    let mut path = path.to_owned();
    for name in left.components() {
        match name {
            Component::Normal(name) => path.push(name),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(path)
}

/// The guest paths that the guest path `path` leads to, as the guest's kernel
/// follows the symlinks on the way, of which `symlink_at` gives the target of
/// one at a guest path: the path after each symlink, as it stands at the next
/// symlink, unless [`through`] can't name it, and last, the path with no
/// symlink left in it. A `..` goes up from whatever is there, even a missing
/// entry or a file, because the agent could make it a directory. A path
/// leads nowhere past [`MOST_SYMLINKS`], so then it leads only to the path
/// after each symlink on the way.
fn leads_to(
    path: &Path,
    symlink_at: impl Fn(&Path) -> Option<PathBuf>,
    targets: &mut Targets,
) -> Vec<PathBuf> {
    let mut reached: Vec<PathBuf> = Vec::new();
    let add = |reached: &mut Vec<PathBuf>, next: PathBuf| {
        if next != path && !reached.contains(&next) {
            reached.push(next);
        }
    };
    // The path so far, with no symlink in it, and the path left to follow.
    let (mut real, mut left) = (PathBuf::from("/"), path.to_owned());
    let mut followed = 0;
    loop {
        let mut names = left.components();
        let Some(name) = names.next() else { break };
        match name {
            Component::Normal(name) => real.push(name),
            Component::ParentDir => {
                real.pop();
            }
            Component::RootDir => real = PathBuf::from("/"),
            Component::CurDir | Component::Prefix(_) => {}
        }
        left = names.as_path().to_owned();
        if !targets.contains_key(&real) {
            targets.insert(real.clone(), symlink_at(&real));
        }
        let Some(target) = &targets[&real] else {
            continue;
        };
        // The guest's kernel can reach this path, whether or not it can
        // follow one more symlink.
        if let Some(next) = through(&real, &left) {
            add(&mut reached, next);
        }
        followed += 1;
        if followed > MOST_SYMLINKS {
            return reached;
        }
        // The directory that holds the symlink, which an absolute target
        // leaves for the root.
        real.pop();
        left = target.join(left);
    }
    add(&mut reached, real);
    reached
}

/// The path by which the harness knows its working directory, the guest path
/// `directory`: the one its kernel resolves, with each symlink followed that
/// one of `mounts` shows, or that `in_image` finds where nothing is mounted. A
/// program that reads a name that isn't UTF-8 as text has U+FFFD in it too. A
/// path that leads nowhere fails the run in the guest, whatever this gives for
/// it.
fn resolves_to(
    directory: &str,
    mounts: &[Mount],
    in_image: impl Fn(&Path) -> Option<PathBuf>,
) -> String {
    let follow = |path: &str, mounts: &[Mount]| {
        let look = |at: &Path| match serving(at, mounts) {
            Some(_) => symlink_at(at, mounts),
            None => in_image(at),
        };
        leads_to(Path::new(path), look, &mut Targets::new())
            .pop()
            .map_or_else(
                || path.to_owned(),
                |real| real.to_string_lossy().into_owned(),
            )
    };
    // What the guest's init mounts hides what the image has there.
    let mounts: Vec<Mount> = (guest::MOUNTS.iter())
        .filter_map(|mount| mount.target.to_str().ok())
        .map(|path| Mount {
            path,
            directory: true,
            shows: None,
        })
        .chain(mounts.iter().copied())
        .collect();
    // A symlink on the way to a share's destination takes the share to where
    // it leads.
    let places: Vec<String> = (0..mounts.len())
        .map(|index| {
            let others = [&mounts[..index], &mounts[index + 1..]].concat();
            follow(mounts[index].path, &others)
        })
        .collect();
    let mounts: Vec<Mount> = (mounts.into_iter().zip(&places))
        .map(|(mount, path)| Mount { path, ..mount })
        .collect();
    follow(directory, &mounts)
}

/// The guest paths that the working directory `directory`, from
/// [`resolves_to`], has had, itself first: where it is in or beneath the
/// share at `guest`, the same place in the share at each path that it was
/// `shown_at`.
fn at_each(directory: &str, guest: Option<&str>, shown_at: &[String]) -> Vec<String> {
    let mut each = vec![directory.to_owned()];
    let beneath = guest.and_then(|guest| Path::new(directory).strip_prefix(guest).ok());
    if let Some(beneath) = beneath {
        for path in shown_at {
            let path: PathBuf = Path::new(path)
                .components()
                .chain(beneath.components())
                .collect();
            let path = path.to_string_lossy().into_owned();
            if !each.contains(&path) {
                each.push(path);
            }
        }
    }
    each
}

/// The guest paths that the symlinks beneath the guest path `path` lead to,
/// as [`leads_to`] finds them, and the symlinks beneath those paths in turn,
/// without what an earlier one or `path` covers. It leaves out what `opened`
/// holds for: a symlink there, and a path there that one leads to. An error
/// names the directory it couldn't list.
fn beneath_leads_to(
    path: &Path,
    mounts: &[Mount],
    targets: &mut Targets,
    opened: impl Fn(&Path) -> bool,
) -> Result<Vec<PathBuf>, (PathBuf, io::Error)> {
    let mut reached: Vec<PathBuf> = Vec::new();
    // `path` and each path in `reached`: what is or will be looked through.
    let mut known = HashSet::from([path.to_owned()]);
    let mut next = Some(path.to_owned());
    let mut looked = 0;
    while let Some(from) = next {
        for (index, rest) in covering(&from, mounts) {
            let Some(shows) = mounts[index].shows else {
                continue;
            };
            let guest = |rest: &Path| Path::new(mounts[index].path).join(rest);
            let root = guest(rest);
            // A share beneath `from` can be one that is looked through on
            // its own.
            if root != from && (known.contains(&root) || opened(&root)) {
                continue;
            }
            let looks_at = |rest: &Path, directory: bool| {
                let at = guest(rest);
                // The guest sees another mount in place of what is there.
                let hidden = (mounts.iter()).any(|mount| Path::new(mount.path) == at);
                !(hidden || opened(&at) || directory && known.contains(&at))
            };
            let symlinks = (shows.symlinks_beneath(rest, looks_at))
                .map_err(|(rest, error)| (guest(&rest), error))?;
            for symlink in symlinks {
                for to in leads_to(&guest(&symlink), |at| symlink_at(at, mounts), targets) {
                    if !to.ancestors().any(|above| known.contains(above)) && !opened(&to) {
                        known.insert(to.clone());
                        reached.push(to);
                    }
                }
            }
        }
        next = reached.get(looked).cloned();
        looked += 1;
    }
    Ok(reached)
}

/// How many names the guest path `path` has, which ranks a rule for it.
fn rank(path: &Path) -> usize {
    (path.components())
        .filter(|name| matches!(name, Component::Normal(_)))
        .count()
}

/// Gives each mount the `PERMISSIONS` rules that cover any of it, in mount
/// order, by SPEC.md's PERMISSIONS. A rule's guest path resolves against
/// each of `directories`, unless it starts with `/` or `~`: the run's
/// working directory, and the Agentfile's own, which `ap run --share` moves.
/// The mount that serves that path takes the rule for the path beneath it,
/// and each mount beneath that path takes it for its whole root, so that a
/// rule covers its path and everything under it. A file share serves only
/// its own path. Each rule ranks by how many names its guest path has.
/// In the same way, a `-` rule covers each path that [`leads_to`] finds its
/// path leads to, ranked by that path's own names. One outside every share
/// and persisted state holds none of your files, so it covers no mount. A
/// `+` rule follows no symlink, because the agent may have made it.
///
/// The guest resolves a symlink itself, so the server of a share sees a write
/// through one at the path it leads to. So a `-write` rule also covers what
/// [`beneath_leads_to`] finds beneath each of its paths, ranked by the names
/// of that path, and not by those of what it finds. A `+write` rule for a
/// path longer than that opens what it covers, and this looks for no symlink
/// there, because the agent could have made it. A `-read` rule needs none of
/// this, because the guest can't read a symlink it covers, except one from
/// the image in a persisted home, where no `-read` rule hides what the image
/// holds.
///
/// A rule that covers no mount from any of `directories` is an error that
/// names its path from the first. Every error is returned, in rule order.
pub(super) fn place_rules(
    rules: &[Rule],
    directories: &[&str],
    mounts: &[Mount],
) -> Result<Vec<Vec<share::Rule>>, Vec<agentfile::Error>> {
    let mut placed = vec![Vec::new(); mounts.len()];
    let mut errors = Vec::new();
    let mut targets = Targets::new();
    let opened: Vec<PathBuf> = (rules.iter())
        .filter(|rule| rule.allow && rule.access == agentfile::Access::Write)
        .flat_map(|rule| (directories.iter()).map(|directory| rule_path(rule, directory)))
        .collect();
    for rule in rules {
        if let Err(error) = place_rule(
            rule,
            directories,
            mounts,
            &opened,
            &mut targets,
            &mut placed,
        ) {
            errors.push(error);
        }
    }
    match errors.is_empty() {
        true => Ok(placed),
        false => Err(errors),
    }
}

/// A share's build-time metadata for checking `PERMISSIONS` rules.
pub(super) struct ShareTarget<'a> {
    pub path: &'a str,
    pub directory: bool,
    pub mode: ShareMode,
    pub host: &'a Path,
}

/// Checks `rules` at build time against `shares` and `persisted` guest paths
/// (with `directory` as the working directory of a run without `--share`),
/// returning any build errors or else build warnings for `+write` rules that
/// target an `ro` share or a path `SHARE` keeps read-only in an `rw` share.
pub(super) fn check_permissions(
    rules: &[Rule],
    directory: &str,
    shares: &[ShareTarget],
    persisted: &[&str],
) -> Result<Vec<agentfile::Error>, Vec<agentfile::Error>> {
    let mounts: Vec<Mount> = shares
        .iter()
        .map(|share| Mount {
            path: share.path,
            directory: share.directory,
            shows: None,
        })
        .chain(persisted.iter().map(|path| Mount {
            path,
            directory: true,
            shows: None,
        }))
        .collect();
    place_rules(rules, &[directory], &mounts)?;
    // Classifies a mount coverage entry: `Some(true)` for an `ro` share,
    // `Some(false)` for a path `SHARE` keeps read-only in an `rw` share, and
    // `None` when the target is writable.
    let unwritable = |index: usize, rest: &Path| match shares.get(index) {
        Some(target) if target.mode == ShareMode::ReadOnly => Some(true),
        Some(target)
            if target.mode == ShareMode::ReadWrite
                && share::Root::read_only_in_rw(Some(target.host), target.directory, rest) =>
        {
            Some(false)
        }
        _ => None,
    };
    let mut warnings = Vec::new();
    for rule in rules {
        if !(rule.allow && rule.access == agentfile::Access::Write) {
            continue;
        }
        let path = rule_path(rule, directory);
        let shown = format_rule(rule);
        let message = match serving(&path, &mounts) {
            Some((index, rest)) => match unwritable(index, rest) {
                Some(true) => Some(format!(
                    "{shown}: `{}` is in an `ro` share, so this rule can't make it writable",
                    path.display()
                )),
                Some(false) => Some(format!(
                    "{shown}: `SHARE` keeps `{}` read-only in an `rw` share, so this rule can't make it writable",
                    path.display()
                )),
                None => None,
            },
            None => {
                let covered = covering(&path, &mounts);
                let mut all_ro = !covered.is_empty();
                let mut all_unwritable = !covered.is_empty();
                for (index, rest) in covered {
                    match unwritable(index, rest) {
                        Some(true) => {}
                        Some(false) => all_ro = false,
                        None => {
                            all_ro = false;
                            all_unwritable = false;
                            break;
                        }
                    }
                }
                all_unwritable.then(|| match all_ro {
                    true => format!(
                        "{shown}: `{}` covers only `ro` shares, so this rule can't make them writable",
                        path.display()
                    ),
                    false => format!(
                        "{shown}: `SHARE` keeps everything `{}` covers read-only, so this rule can't make it writable",
                        path.display()
                    ),
                })
            }
        };
        if let Some(message) = message {
            warnings.push(agentfile::Error::new(rule.line, message));
        }
    }
    Ok(warnings)
}

/// Formats `rule` as `` `PERMISSIONS +write:...` `` for diagnostics.
fn format_rule(rule: &Rule) -> String {
    let sign = if rule.allow { '+' } else { '-' };
    let access = match rule.access {
        agentfile::Access::Read => "read",
        agentfile::Access::Write => "write",
    };
    let written = format!("{sign}{access}:{}", rule.path);
    format!("`PERMISSIONS {}`", agentfile::print_argument(&written))
}

/// Whether the guest path of `rule` resolves against the working directory.
fn is_relative(rule: &Rule) -> bool {
    let path = &rule.path;
    !(path.starts_with('/') || path == "~" || path.starts_with("~/"))
}

/// The guest path of `rule`, against `directory` when it is relative.
fn rule_path(rule: &Rule, directory: &str) -> PathBuf {
    let path = &rule.path;
    PathBuf::from(match is_relative(rule) {
        true => GuestPath::absolute(&format!("{directory}/{path}")),
        false => GuestPath::absolute(path),
    })
}

/// The error of each of `rules` that covers none of the guest paths
/// `covered`, even if each one is a directory. A relative rule has none
/// without `directory`, the working directory.
pub(super) fn outside_rules(
    rules: &[Rule],
    directory: Option<&str>,
    covered: &[&str],
) -> Vec<agentfile::Error> {
    let mounts: Vec<Mount> = (covered.iter())
        .map(|path| Mount {
            path,
            directory: true,
            shows: None,
        })
        .collect();
    (rules.iter())
        .filter(|rule| directory.is_some() || !is_relative(rule))
        .filter_map(|rule| outside(rule, &[rule_path(rule, directory.unwrap_or(HOME))], &mounts))
        .collect()
}

/// The error of `rule`, which names the first of `paths`, its guest paths, if
/// none of `mounts` is at, above, or beneath any of them.
fn outside(rule: &Rule, paths: &[PathBuf], mounts: &[Mount]) -> Option<agentfile::Error> {
    (paths.iter())
        .all(|path| covering(path, mounts).is_empty())
        .then(|| {
            let message = format!(
                "{}: `{}` is outside every share and persisted state",
                format_rule(rule),
                paths[0].display()
            );
            agentfile::Error::new(rule.line, message)
        })
}

/// Gives each mount that `rule` covers the rule, as [`place_rules`] says.
/// `opened` holds the path of each `+write` rule, and `targets` what the
/// rules before it looked at.
fn place_rule(
    rule: &Rule,
    directories: &[&str],
    mounts: &[Mount],
    opened: &[PathBuf],
    targets: &mut Targets,
    placed: &mut [Vec<share::Rule>],
) -> Result<(), agentfile::Error> {
    let error = |message: String| {
        agentfile::Error::new(rule.line, format!("{}: {message}", format_rule(rule)))
    };
    let mut paths: Vec<PathBuf> = Vec::new();
    for directory in directories {
        let path = rule_path(rule, directory);
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    if let Some(outside) = outside(rule, &paths, mounts) {
        return Err(outside);
    }
    let write = rule.access == agentfile::Access::Write;
    let mut place = |path: &Path, rank: usize| {
        for (index, rest) in covering(path, mounts) {
            let rest = CString::new(rest.as_os_str().as_bytes())
                .map_err(|_| error("its path holds a NUL".to_owned()))?;
            placed[index].push(share::Rule {
                allow: rule.allow,
                write,
                rank,
                path: rest,
            });
        }
        Ok(())
    };
    for path in &paths {
        let reached = match rule.allow {
            true => Vec::new(),
            false => leads_to(path, |at| symlink_at(at, mounts), targets),
        };
        for path in std::iter::once(path).chain(&reached) {
            let ranked = rank(path);
            place(path, ranked)?;
            if rule.allow || !write {
                continue;
            }
            let opened = |at: &Path| {
                (opened.iter()).any(|opened| rank(opened) > ranked && at.starts_with(opened))
            };
            let beneath =
                beneath_leads_to(path, mounts, targets, opened).map_err(|(at, cause)| {
                    let at = at.display();
                    error(format!("can't list `{at}` to look for symlinks: {cause}"))
                })?;
            for path in &beneath {
                place(path, ranked)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;
    use std::io::Read;
    use std::net::{Ipv4Addr, TcpStream};
    use std::os::fd::IntoRawFd;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::rc::Rc;

    use super::*;

    // spec(ap attach): When your terminal sends `Ctrl-]` as a sequence of the kitty keyboard protocol or modifyOtherKeys, a key that types a letter that isn't ASCII, as on a Russian layout, ends `ap attach` only if the sequence also names the key's place on a US keyboard.
    #[test]
    fn ctrl_close_bracket_is_found_in_each_form_that_a_terminal_sends() {
        let find = |typed: &str| Keys::default().read(typed.as_bytes()).leave;
        for key in [
            "\x1d",
            "\x1b[93;5u",
            // With the event, the key's other forms, and its text.
            "\x1b[93;5:1u",
            "\x1b[93;5:2u",
            "\x1b[93:125:93;5:1;29u",
            // On a Russian layout.
            "\x1b[1098::93;5u",
            "\x1b[1098:1066:93;5:1u",
            // With Caps Lock, Num Lock, and both.
            "\x1b[93;69u",
            "\x1b[93;133u",
            "\x1b[93;197u",
            "\x1b[27;5;93~",
            "\x1b[27;133;93~",
        ] {
            assert_eq!(find(&format!("{key}after")), Some(0), "{key:?}");
            assert_eq!(find(&format!("\x1b[Aé\x1b{key}")), Some(6), "{key:?}");
        }
        for other in [
            "",
            "]93;5u",
            "\x1b[93u",
            "\x1b[93;1u",
            "\x1b[93;6u",
            "\x1b[93;5:3u",
            "\x1b[91;5u",
            "\x1b[93;5~",
            "\x1b[27;5;91~",
            "\x1b[27;5;93u",
            "\x1b[93;0u",
            // `Ctrl-+` on a German layout.
            "\x1b[43::93;5u",
            // On a Russian layout, but it doesn't say where the key is.
            "\x1b[1098;5u",
            "\x1b[27;5;1098~",
            "\x1bO93;5u",
        ] {
            assert_eq!(find(other), None, "{other:?}");
        }
        // Wherever the connection splits it.
        for key in ["\x1b[93;5u", "\x1b[27;5;93~"] {
            for at in 1..key.len() {
                let mut keys = Keys::default();
                assert_eq!(keys.read(&key.as_bytes()[..at]).leave, None);
                assert_eq!(keys.read(&key.as_bytes()[at..]).leave, Some(0), "{at}");
            }
        }
    }

    fn port(guest: u16, host: Option<u16>) -> Port {
        Port {
            line: 1,
            guest,
            host,
        }
    }

    /// Binds ports in a host where another program holds each of `taken`,
    /// and no user may bind any of `refused`, and remembers what it bound.
    fn host<'a>(
        taken: &'a [u16],
        refused: &'a [u16],
        held: &'a RefCell<Vec<u16>>,
    ) -> impl Fn(u16) -> io::Result<u16> + 'a {
        move |port| {
            if refused.contains(&port) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            if taken.contains(&port) || held.borrow().contains(&port) {
                return Err(io::ErrorKind::AddrInUse.into());
            }
            held.borrow_mut().push(port);
            Ok(port)
        }
    }

    fn forwards<L>(bound: &[(L, Forward)]) -> Vec<(u16, u16)> {
        let forwards = bound
            .iter()
            .map(|(_, forward)| (forward.guest, forward.host));
        forwards.collect()
    }

    // spec(PORT): Without `<host port>`, `ap` uses the same number, or the next free port if it is taken, and prints the URL.
    #[test]
    fn a_port_that_moves_never_takes_another_port_s_own_number() {
        let held = RefCell::new(Vec::new());
        let lines = [port(5173, None), port(5174, None), port(3000, Some(5175))];
        let bound = bind_ports(&lines, host(&[5173], &[], &held)).unwrap();
        assert_eq!(forwards(&bound), [(5173, 5176), (5174, 5174), (3000, 5175)]);
        // The last port, taken, has none above it.
        let held = RefCell::new(Vec::new());
        let error = bind_ports(&[port(65535, None)], host(&[65535], &[], &held));
        assert_eq!(
            error.err().unwrap(),
            "`PORT 65535`: no port above 65535 is free on 127.0.0.1"
        );
    }

    // spec(PORT): Any other port that `ap` can't bind, such as a taken `<host port>`, or one below 1024 that your user may not bind, is an error.
    #[test]
    fn a_port_that_is_taken_or_refused_fails() {
        let held = RefCell::new(Vec::new());
        let error = bind_ports(&[port(80, Some(9000))], host(&[9000], &[], &held));
        assert_eq!(
            error.err().unwrap(),
            "`PORT 80 9000`: port 9000 on 127.0.0.1 is taken"
        );
        let refused = io::Error::from(io::ErrorKind::PermissionDenied);
        for (line, shown) in [
            (port(80, None), "`PORT 80`"),
            (port(8080, Some(80)), "`PORT 8080 80`"),
        ] {
            let held = RefCell::new(Vec::new());
            let error = bind_ports(&[line], host(&[], &[80], &held));
            assert_eq!(
                error.err().unwrap(),
                format!("{shown}: can't bind port 80 on 127.0.0.1: {refused}")
            );
        }
        // A port refused above a taken one stops the search.
        let held = RefCell::new(Vec::new());
        let error = bind_ports(&[port(79, None)], host(&[79], &[80], &held));
        assert_eq!(
            error.err().unwrap(),
            format!("`PORT 79`: can't bind port 80 on 127.0.0.1: {refused}")
        );
    }

    // spec(PORT): Any other port that `ap` can't bind, such as a taken `<host port>`, or one below 1024 that your user may not bind, is an error.
    #[test]
    fn a_port_another_program_holds_on_every_address_is_taken() {
        let every = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let taken = every.local_addr().unwrap().port();
        let error = bind_ports(&[port(80, Some(taken))], ap::listen_on_loopback);
        assert_eq!(
            error.err().unwrap(),
            format!("`PORT 80 {taken}`: port {taken} on 127.0.0.1 is taken")
        );
    }

    // spec(PORT): Any other port that `ap` can't bind, such as a taken `<host port>`, or one below 1024 that your user may not bind, is an error.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_port_below_1024_held_on_every_address_is_refused_and_not_taken() {
        // macOS lets your user bind a port below 1024 on every address only.
        let below = (1..1024).find_map(|low| TcpListener::bind((Ipv4Addr::UNSPECIFIED, low)).ok());
        let every = below.expect("a free port below 1024 on every address");
        let low = every.local_addr().unwrap().port();
        let refused = io::Error::from_raw_os_error(libc::EACCES);
        for (line, shown) in [
            (port(low, None), format!("`PORT {low}`")),
            (port(8080, Some(low)), format!("`PORT 8080 {low}`")),
        ] {
            let error = bind_ports(&[line], ap::listen_on_loopback);
            assert_eq!(
                error.err().unwrap(),
                format!("{shown}: can't bind port {low} on 127.0.0.1: {refused}")
            );
        }
    }

    /// A run that stops leaves its connections waiting on its ports, and the
    /// next run can bind them all the same.
    #[test]
    fn a_port_that_a_closed_connection_waits_on_is_free() {
        let listener = ap::listen_on_loopback(0).unwrap();
        let free = listener.local_addr().unwrap().port();
        let mut browser = TcpStream::connect((Ipv4Addr::LOCALHOST, free)).unwrap();
        // The listener's side closes first, so its side waits.
        drop(listener.accept().unwrap());
        assert_eq!(browser.read(&mut [0]).unwrap(), 0);
        drop(browser);
        // On Linux, a child that another test forks holds a copy of every
        // descriptor until it execs, and a copy keeps the listener listening.
        // A shutdown stops it, whoever holds a copy.
        #[cfg(target_os = "linux")]
        {
            // SAFETY: this takes no pointer, and the socket is open.
            let stopped = unsafe { libc::shutdown(listener.as_raw_fd(), libc::SHUT_RDWR) };
            assert_eq!(stopped, 0);
        }
        drop(listener);
        let bound = bind_ports(&[port(80, Some(free))], ap::listen_on_loopback).unwrap();
        assert_eq!(forwards(&bound), [(80, free)]);
    }

    #[test]
    fn a_share_server_that_hangs_is_killed_at_the_deadline() {
        use std::os::unix::process::ExitStatusExt;
        let mut hung = Command::new("sleep").arg("60").spawn().unwrap();
        let started = Instant::now();
        assert!(!wait_or_kill(
            &mut hung,
            started + Duration::from_millis(100)
        ));
        assert!(started.elapsed() < Duration::from_secs(30));
        let status = hung.try_wait().unwrap().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGKILL));

        let mut done = Command::new("true").spawn().unwrap();
        assert!(wait_or_kill(
            &mut done,
            Instant::now() + Duration::from_secs(60)
        ));
        assert!(done.try_wait().unwrap().unwrap().success());
    }

    /// A host that images with no local Agentfile start on: a store and a
    /// home, with nothing of the machines that built the images.
    struct Host {
        dir: PathBuf,
        places: Places,
    }

    impl Host {
        fn new(test: &str) -> Host {
            // `ap` asks on standard input if that is a terminal, and these
            // tests answer nothing.
            let null = File::open("/dev/null").unwrap();
            // SAFETY: both descriptors are open, and no test here reads
            // standard input.
            let replaced = unsafe { libc::dup2(null.as_raw_fd(), libc::STDIN_FILENO) };
            assert_ne!(replaced, -1);
            let name = format!("ap-run-image-{test}-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("home")).unwrap();
            let dir = dir.canonicalize().unwrap();
            let places = Places {
                home: Some(dir.join("home")),
                root: dir.join("store"),
            };
            Host { dir, places }
        }

        /// The record of an agent `notes`, built from a directory that isn't
        /// here, that declares `lines`. Its one layer is in the store. Each
        /// of its shares was a directory.
        fn image(&self, lines: &str) -> ::store::Agent {
            let instructions = agentfile::parse(lines).unwrap();
            let digest = ::store::sha256(b"harness");
            let layer = self.places.root.join("zstd-layers").join(&digest);
            fs::create_dir_all(layer.parent().unwrap()).unwrap();
            fs::write(layer, "").unwrap();
            ::store::Agent {
                name: "notes".to_owned(),
                edition: ::store::DEFAULT_EDITION,
                directory: "/builder/notes".to_owned(),
                directory_id: None,
                agentfile: "/builder/notes/Agentfile".to_owned(),
                layers: vec![::store::Layer {
                    key: "harness".to_owned(),
                    digest,
                    instruction: "AGENT claude:2.1.3".to_owned(),
                }],
                sealed: Vec::new(),
                kinds: (instructions.iter())
                    .filter(|instruction| instruction.name == "SHARE")
                    .map(|instruction| ::store::Kind {
                        source: instruction.arguments[0].clone(),
                        directory: true,
                    })
                    .collect(),
                declared: (instructions.into_iter())
                    .map(|instruction| ::store::Declared {
                        name: instruction.name,
                        arguments: instruction.arguments,
                    })
                    .collect(),
            }
        }

        /// A directory here, with a directory `data` in it.
        fn directory(&self, name: &str) -> PathBuf {
            let directory = self.dir.join(name);
            fs::create_dir_all(directory.join("data")).unwrap();
            directory
        }

        /// Starts `image` from the directory `from` with no terminal, as far
        /// as its VM, with `--approve` of a file that lists `approve`.
        fn start(
            &self,
            image: &::store::Agent,
            from: &Path,
            approve: Option<&str>,
        ) -> Result<Prepared, String> {
            let mut args = vec!["image".into(), "-p".into(), "hi".into()];
            if let Some(grants) = approve {
                let file = self.dir.join("grants");
                fs::write(&file, grants).unwrap();
                args.push(OsString::from(format!("--approve={}", file.display())));
            }
            self.start_with(&parse(&args).unwrap(), image, from)
        }

        /// Starts `image` from the directory `from` as `args` say.
        fn start_with(
            &self,
            args: &Args,
            image: &::store::Agent,
            from: &Path,
        ) -> Result<Prepared, String> {
            let find = || {
                let image = Image::elsewhere(image.clone(), from).map_err(Error::Failed)?;
                Ok((self.places.clone(), image))
            };
            start_image(args, find).map_err(|error| error.to_string())
        }

        fn approved(&self, subject: ::store::Subject) -> Option<String> {
            let approvals = ::store::Approvals::new(&self.places.root);
            (approvals.get(subject).unwrap()).map(|grants| grants.to_string())
        }
    }

    impl Drop for Host {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn digest(image: &::store::Agent) -> String {
        ap::store::image_digest(image).unwrap()
    }

    /// What a run says after a question that it has no terminal to ask on.
    const UNASKED: &str = "\nap: approve them on a terminal, or with `--approve=<file>`";

    // spec(Grants): They ask for approval on their first run, and the approval is stored with the image's digest.
    // spec(Grants): Where `ap` names such an image or the agent of its run, as the question about its grants and `ap ps` do, it shows the digest.
    // spec(Grants): Such an image asks only for what its runs use, so its grants leave out what only its build read, such as an `ADD` source and your git credentials.
    #[test]
    fn an_image_s_first_run_asks_for_every_grant_and_its_approval_is_by_digest() {
        let host = Host::new("first");
        // Nothing that the build read is here.
        let image = host.image(
            "AGENT claude\nADD ~/builder/notes.txt /srv/notes.txt\n\
             REPO ../tools /srv/tools\nPLUGIN ~/builder/plugin\nSKILL ../skill\nMCP ../server\n\
             ENV EDITOR ${EDITOR:-vi}\nSHARE ./data\nNETWORK -\nPOLICY -\n",
        );
        let here = host.directory("here");
        let grants = format!(
            "AGENT claude\nPATH {}\nVARIABLE EDITOR\nNETWORK -\nPOLICY -\n",
            here.join("data").display()
        );
        let by_digest = ::store::Subject::Image(digest(&image));
        let by_path = ::store::Subject::from(&image.agentfile);
        // The approval of the Agentfile it was built from doesn't count.
        ::store::Approvals::new(&host.places.root)
            .put(by_path.clone(), &grants.parse().unwrap())
            .unwrap();

        let asked = host.start(&image, &here, None).err().unwrap();

        let listed: String = grants.lines().map(|line| format!("\n  {line}")).collect();
        assert_eq!(
            asked,
            format!(
                "image {} asks for these grants:{listed}{UNASKED}",
                digest(&image)
            )
        );
        assert_eq!(host.approved(by_digest.clone()), None);
        assert!(!host.places.root.join("state").exists());
        // Approved once, it isn't asked about again.
        assert!(host.start(&image, &here, Some(&grants)).is_ok());
        assert_eq!(host.approved(by_digest), Some(grants.clone()));
        assert!(host.start(&image, &here, None).is_ok());
        // A new version is.
        let mut newer = image.clone();
        newer.layers[0].instruction = "AGENT claude:2.1.4".to_owned();
        let asked = host.start(&newer, &here, None).err().unwrap();
        assert!(asked.contains(&digest(&newer)), "{asked}");
        assert_eq!(host.approved(by_path), Some(grants));
    }

    // spec(Grants): `ap` asks you to approve them before it uses them.
    #[test]
    fn an_image_s_first_run_asks_before_it_reads_a_secret() {
        let host = Host::new("secret");
        let secret = "AP_TEST_SECRET_WITH_NO_VALUE";
        let image = host.image(&format!(
            "AGENT claude\nSECRET {secret} @example.com\nNETWORK -\nNETWORK +example.com\nPOLICY -\n"
        ));
        let here = host.directory("here");

        let asked = host.start(&image, &here, None).err().unwrap();

        // Not that the secret has no value.
        assert!(asked.contains(" asks for these grants:\n"), "{asked}");
        assert!(asked.contains(&format!("\n  SECRET {secret} ")), "{asked}");
        // A session doesn't read it either.
        let mut args = parse(&["image".into(), "-p".into(), "hi".into()]).unwrap();
        args.session = true;
        let refused = host.start_with(&args, &image, &here).err().unwrap();
        assert!(refused.starts_with("you didn't approve "), "{refused}");
    }

    // spec(Grants): Images that weren't built from a local Agentfile (pulled or exported) have no build context.
    // spec(Grants): Every `SHARE` in such an image is a grant, approved by the path it resolves to, and a relative `SHARE` resolves against the directory you start them from.
    #[test]
    fn an_image_s_shares_are_grants_by_the_path_they_resolve_to_from_where_it_starts() {
        let host = Host::new("shares");
        let image = host.image("AGENT claude\nSHARE ./data ro\nSHARE . ~/all ro\nNETWORK -\n");
        let (here, there) = (host.directory("here"), host.directory("there"));
        let grants = |directory: &Path| {
            format!(
                "AGENT claude\nPATH {0}\nPATH {0}/data\nNETWORK -\nPOLICY +\n",
                directory.display()
            )
        };
        let shared = |started: Result<Prepared, String>| -> Vec<PathBuf> {
            let shares = started.map(|prepared| prepared.3).unwrap();
            shares.into_iter().map(|opened| opened.host).collect()
        };
        let more = |paths: &[&Path]| {
            let paths: String = (paths.iter())
                .map(|path| format!("\n  PATH {}", path.display()))
                .collect();
            format!(
                "image {} asks for more than you approved:{paths}{UNASKED}",
                digest(&image)
            )
        };
        let from_here = shared(host.start(&image, &here, Some(&grants(&here))));
        assert_eq!(from_here, [here.join("data"), here.clone()]);

        // From another directory, they are other grants.
        let asked = host.start(&image, &there, None).err().unwrap();
        assert_eq!(asked, more(&[&there, &there.join("data")]));
        let from_there = shared(host.start(&image, &there, Some(&grants(&there))));
        assert_eq!(from_there, [there.join("data"), there.clone()]);
        // What you approved for the first directory stays.
        assert_eq!(shared(host.start(&image, &here, None)), from_here);
        assert_eq!(shared(host.start(&image, &there, None)), from_there);

        // A link is approved by where it leads, even inside the directory.
        fs::remove_dir(here.join("data")).unwrap();
        fs::create_dir(here.join("private")).unwrap();
        std::os::unix::fs::symlink("private", here.join("data")).unwrap();
        let asked = host.start(&image, &here, None).err().unwrap();
        assert_eq!(asked, more(&[&here.join("private")]));
    }

    // spec(Grants): Persisted state lives in the local store under the image's digest, never under a local agent's name, so such an image never sees a local agent's sign-in.
    #[test]
    fn an_image_s_state_and_runs_are_under_its_digest_and_a_new_version_s_are_empty() {
        let host = Host::new("state");
        let lines = "AGENT claude\nAUTH login\nPERSIST sessions\nNETWORK -\nPOLICY -\n";
        let grants = "AGENT claude\nNETWORK -\nPOLICY -\n";
        let image = host.image(lines);
        let newer = host.image(&lines.replace("AUTH", "MODEL opus\nAUTH"));
        let here = host.directory("here");
        let root = &host.places.root;
        // The agent that the image was exported from is here too, signed in.
        ::store::Agents::new(root).record(&image, false).unwrap();
        let signed_in = |name: &str| {
            let login = ap::store::login(root, name, "claude").unwrap();
            login.join(".credentials.json")
        };
        fs::write(signed_in("notes"), "the agent's").unwrap();
        let runs = ::store::Runs::new(root);
        let runs_of = |name: &str| super::super::rm::runs_where(&runs, name, |_| Ok(true)).unwrap();

        for image in [&image, &newer] {
            let digest = digest(image);
            let state = root.join("state").join(&digest);
            assert!(!state.exists());
            // Its second run finds what its first one kept.
            for kept in [None, Some("the image's")] {
                let prepared = host.start(image, &here, Some(grants)).unwrap();
                let (name, shares) = (prepared.0, prepared.3);
                assert_eq!(name, digest);
                // A session doesn't write the lockfile where it was built.
                assert_eq!(prepared.10.directory, Path::new(""));
                let hosts: Vec<&Path> = shares.iter().map(|opened| opened.host.as_path()).collect();
                assert_eq!(
                    hosts,
                    [
                        state.join("login/claude"),
                        state.join("sessions/claude/agent")
                    ]
                );
                let credentials = hosts[0].join(".credentials.json");
                assert_eq!(fs::read_to_string(&credentials).ok().as_deref(), kept);
                fs::write(&credentials, "the image's").unwrap();
                // As `run_agent` records it and keeps its files.
                let run = runs.create(&name, 1).unwrap().name;
                let (_, run_states) = keep_pending(root, &name, &runs, &run, shares).unwrap();
                assert_eq!(run_states.0, [state.join("runs").join(&run)]);
            }
            assert_eq!(runs_of(&digest).len(), 2);
        }
        assert!(runs_of("notes").is_empty());
        let agent_s = fs::read_to_string(signed_in("notes")).unwrap();
        assert_eq!(agent_s, "the agent's");
    }

    /// A log that a terminal can look at.
    struct Log(Rc<RefCell<Vec<u8>>>);

    impl Write for Log {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A terminal that, at each write, keeps what the log held then.
    struct Terminal {
        log: Rc<RefCell<Vec<u8>>>,
        logged: Vec<Vec<u8>>,
    }

    impl Write for Terminal {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.logged.push(self.log.borrow().clone());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    // spec(MODE): The harness's workspace is the working directory plus every `SHARE` and `REPO`.
    #[test]
    fn a_run_gives_the_harness_its_workspace() {
        let shares = [
            ("/home/agent/project", true),
            ("/srv/notes/read.txt", false),
        ];
        let codex = r#"projects={"/home/agent/project"={trust_level="trusted"},"/srv/notes"={trust_level="trusted"}}"#;
        let add_dirs = [
            "--add-dir",
            "/home/agent/project",
            "--add-dir",
            "/srv/notes",
        ];
        for (agent, workspace) in [
            ("claude", add_dirs.to_vec()),
            ("codex", [&add_dirs[..], &["-c", codex]].concat()),
            ("antigravity", add_dirs.to_vec()),
        ] {
            let instructions = agentfile::parse(&format!("AGENT {agent}:0.0.0\n")).unwrap();
            let settings = Settings::read(&instructions).unwrap();
            for taking in [Taking::Headless, Taking::Interactive] {
                let argv = harness_argv(
                    (&settings, None, false),
                    "0.0.0",
                    taking,
                    (false, &[]),
                    shares,
                    None,
                );
                let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
                let end = match (agent, taking) {
                    ("antigravity", Taking::Headless) => "-p",
                    _ => "--",
                };
                let tail = [&workspace[..], &[end]].concat();
                assert!(argv.ends_with(&tail), "{agent} {taking:?}: {argv:?}");
            }
        }
    }

    // spec(MCP): The adapter writes the servers from `MCP`, and `ap`'s own (see [Agents calling agents](#agents-calling-agents)), into a file it manages, and points the harness at it (`--mcp-config` for Claude Code) or writes it where the harness reads it, so a rebuild's changes reach a persisted home.
    #[test]
    fn a_run_points_claude_code_at_the_mcp_file_of_an_agent_with_servers() {
        let pointer = ["--mcp-config", "/etc/ap/mcp.json"];
        // With no `OS` line, the tier is `desktop`, whose file holds `ap`'s
        // own server, and so does the file of an agent that may call an
        // agent, in every tier.
        let tiers = [
            ("", true),
            ("OS desktop\n", true),
            ("OS standard\n", false),
            ("OS minimal\n", false),
            ("OS minimal\nPOLICY -\n", false),
            ("OS minimal\nPOLICY +helper\n", true),
            ("OS standard\nPOLICY +\n", true),
        ];
        for (agent, (lines, own)) in ["claude", "codex"]
            .into_iter()
            .flat_map(|agent| tiers.map(|tier| (agent, tier)))
        {
            let instructions = agentfile::parse(&format!("AGENT {agent}:0.0.0\n{lines}")).unwrap();
            let settings = Settings::read(&instructions).unwrap();
            let calls = Policy::read(&instructions).unwrap().allows_any();
            for (mcp, taking) in [
                (false, Taking::Headless),
                (true, Taking::Headless),
                (true, Taking::Interactive),
            ] {
                let argv = harness_argv(
                    (&settings, None, calls),
                    "0.0.0",
                    taking,
                    (mcp, &[]),
                    [],
                    None,
                );
                let pointed = (argv.windows(2)).any(|pair| pair == pointer);
                // Codex reads `/etc/codex/config.toml` on its own.
                let expected = (mcp || own) && agent == "claude";
                assert_eq!(pointed, expected, "{agent} {lines:?} {mcp}: {argv:?}");
            }
        }
    }

    // spec(ap acp under Claude Code): For Claude Code, `ap acp` runs `claude -p` with `stream-json` for its input and its output.
    // spec(ap acp under Codex): For Codex, `ap acp` runs `codex app-server`.
    #[test]
    fn a_session_starts_the_harness_in_its_structured_mode() {
        for (agent, structured) in [
            (
                "claude",
                &[
                    "-p",
                    "--input-format",
                    "stream-json",
                    "--output-format",
                    "stream-json",
                ][..],
            ),
            ("codex", &["app-server"][..]),
        ] {
            let instructions = agentfile::parse(&format!("AGENT {agent}:0.0.0\n")).unwrap();
            let settings = Settings::read(&instructions).unwrap();
            let argv = harness_argv(
                (&settings, None, false),
                "0.0.0",
                Taking::Session,
                (false, &[]),
                [],
                None,
            );
            let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
            assert!(argv[1..].starts_with(structured), "{agent}: {argv:?}");
            assert_eq!(argv.last(), Some(&"--"), "{agent}: {argv:?}");
        }
    }

    // spec(Run): the Agentfile's only directory `SHARE` or `REPO`
    #[test]
    fn an_only_directory_share_or_repo_is_the_working_directory() {
        let project = ("/home/agent/project", true);
        let tools = ("/home/agent/git/tools", true);
        let file = ("/home/agent/notes.txt", false);
        for (placed, directory) in [
            (&[][..], HOME),
            (&[file], HOME),
            (&[project], project.0),
            (&[tools], tools.0),
            (&[file, tools], tools.0),
            (&[project, tools], HOME),
        ] {
            assert_eq!(
                working_directory(None, placed.iter().copied()),
                directory,
                "{placed:?}"
            );
        }
        let workdir = Workdir {
            line: 1,
            path: "~/src".to_owned(),
        };
        assert_eq!(
            working_directory(Some(&workdir), [project]),
            "/home/agent/src"
        );
    }

    // spec(Sessions): A `cwd` inside a directory that the Agentfile shares is shared already, and the harness starts at its place in the innermost such share.
    #[test]
    fn a_session_in_a_directory_that_a_share_holds_starts_in_the_nearest_share() {
        let shares = [
            (Path::new("/src"), "/work"),
            (Path::new("/src/project"), "/home/agent/project"),
            (Path::new("/srcs"), "/other"),
        ];
        let inside = |cwd: &str| starts_inside(Path::new(cwd), &shares).unwrap();
        assert_eq!(
            inside("/src/project"),
            Some("/home/agent/project".to_owned())
        );
        assert_eq!(
            inside("/src/project/a/b"),
            Some("/home/agent/project/a/b".to_owned())
        );
        assert_eq!(inside("/src/notes"), Some("/work/notes".to_owned()));
        assert_eq!(inside("/src"), Some("/work".to_owned()));
        assert_eq!(inside("/srcx"), None);
        assert_eq!(inside("/elsewhere"), None);
    }

    // spec(Run): Its `ap run` then exits with status 124.
    #[test]
    fn a_run_that_its_time_limit_ends_exits_124() {
        // The run process ends with the status and the reason of its error.
        let exits = |error: Error| {
            let end = End::Failed(error.exit_code(), error.to_string());
            status_of(end).unwrap_err().exit_code()
        };
        assert_eq!(exits(Error::TimedOut), 124);
        assert_eq!(exits(Error::Failed("no kernel".to_owned())), 125);
    }

    // SPEC.md's PLUGIN: Claude Code loads each plugin from the directory
    // that `--plugin-dir` names.
    #[test]
    fn a_run_points_claude_code_at_each_plugin() {
        let plugins = ["/etc/ap/plugins/1-b", "/etc/ap/plugins/1-a"].map(str::to_owned);
        for agent in ["claude", "codex"] {
            let instructions = agentfile::parse(&format!("AGENT {agent}:0.0.0\n")).unwrap();
            let settings = Settings::read(&instructions).unwrap();
            let argv = harness_argv(
                (&settings, None, false),
                "0.0.0",
                Taking::Headless,
                (false, &plugins),
                [],
                None,
            );
            let pointed: Vec<&str> = (argv.windows(2))
                .filter(|pair| pair[0] == "--plugin-dir")
                .map(|pair| pair[1].as_str())
                .collect();
            // Codex reads which plugins are on in `/etc/codex/config.toml`.
            let expected: &[String] = match agent {
                "claude" => &plugins,
                _ => &[],
            };
            assert_eq!(pointed, expected, "{agent}: {argv:?}");
        }
    }

    // spec(ap logs): It prints the run's output from its start, for an active run up to that moment, and exits 0.
    #[test]
    fn output_reaches_the_log_before_your_terminal() {
        let written = Rc::new(RefCell::new(Vec::new()));
        let mut log = Log(Rc::clone(&written));
        for stderr in [false, true] {
            let mut terminal = Terminal {
                log: Rc::clone(&written),
                logged: Vec::new(),
            };
            show(&mut log, stderr, b"shown\n", &mut terminal);
            assert_eq!(terminal.logged, [written.borrow().clone()]);
            let mut logged = &written.borrow()[..];
            let mut last = None;
            while let Some(part) = runs::read_log(&mut logged).unwrap() {
                last = Some(part);
            }
            let shown = b"shown\n".to_vec();
            let expected = if stderr {
                runs::Logged::Stderr(shown)
            } else {
                runs::Logged::Stdout(shown)
            };
            assert_eq!(last, Some(expected));
        }
    }

    /// What a stream of your terminal was sent, which a test can take.
    #[derive(Clone, Default)]
    struct Sent(Arc<Mutex<Vec<u8>>>);

    impl Sent {
        fn take(&self) -> String {
            String::from_utf8(self.take_bytes()).unwrap()
        }

        fn take_bytes(&self) -> Vec<u8> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }

    impl Write for Sent {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    const SIZE: Size = Size {
        rows: 24,
        columns: 80,
    };

    /// Row `row`, cleared, with `text` drawn white on black on it.
    fn on_row(row: u16, text: &str) -> String {
        format!(
            "\x1b\\\x1b[?2026l\x1b7\x1b[?6l\x1b[?69l\x1b[0;10m\x1b(B\x0f\
             \x1b[{row};1H\x1b#5\x1b[2K\
             \x1b[38;2;255;255;255;48;2;0;0;0m{text}\x1b8"
        )
    }

    /// The bottom row of [`SIZE`], cleared, with `text` on it.
    fn on_the_bottom_row(text: &str) -> String {
        on_row(24, text)
    }

    // spec(Agents calling agents): Past 1 MiB of it, the oldest lines are left out, and that line says how many bytes they held.
    #[test]
    fn what_called_runs_write_is_held_back_up_to_a_bound() {
        let shown = |written: &[u8]| {
            let (held_back, mut saying) = HeldBack::start(Holding::default()).unwrap();
            saying.write_all(written).unwrap();
            drop(saying);
            let mut terminal = Vec::new();
            held_back.show(&mut terminal);
            String::from_utf8(terminal).unwrap()
        };
        let says = "ap: held back while the agent had your terminal";
        assert_eq!(shown(b""), "");
        let written = b"\x1b]52;c;aGk=\x07one\ntwo";
        let escaped = "\\u{1b}]52;c;aGk=\\u{7}one\ntwo\n";
        assert_eq!(shown(written), format!("{says}:\n{escaped}"));

        // Lines of 16 bytes fill it exactly. A line of 17 more leaves out the
        // first two, and all of both, and an empty one after it leaves out
        // none. One more line of 16 leaves out another.
        let full: String = (0..HELD / 16).map(|line| format!("{line:015}\n")).collect();
        assert_eq!(shown(full.as_bytes()), format!("{says}:\n{full}"));
        let past = format!("{full}{0:016}\n\n{0:015}\n", 0);
        for (written, left_out) in [(HELD + 17, 32), (HELD + 18, 32), (HELD + 34, 48)] {
            let kept = &past[left_out..written];
            assert_eq!(
                shown(&past.as_bytes()[..written]),
                format!("{says}, less the first {left_out} bytes:\n{kept}")
            );
        }
    }

    // spec(Agents calling agents): On a terminal, what the first run's guest left open is ended and reset before it, as before those hosts.
    #[test]
    fn what_a_run_says_last_comes_after_what_ends_its_guest_s_output() {
        let said = |blocked: Option<&str>, written: &[u8], terminal: bool| {
            let (held_back, mut saying) = HeldBack::start(Holding::default()).unwrap();
            saying.write_all(written).unwrap();
            drop(saying);
            let mut stderr = Vec::new();
            let blocked = blocked.map(str::to_owned);
            say_last(blocked, Some(held_back), terminal, &mut stderr);
            String::from_utf8(stderr).unwrap()
        };
        let held = "ap: held back while the agent had your terminal:\none\n";
        for (blocked, written, says) in [
            (None, "", String::new()),
            (None, "one\n", held.to_owned()),
            (Some("hosts\n"), "", "hosts\n".to_owned()),
            (Some("hosts\n"), "one\n", format!("hosts\n{held}")),
        ] {
            assert_eq!(said(blocked, written.as_bytes(), false), says);
            let on_a_terminal = output::after_guest(says.as_bytes(), true);
            let shown = said(blocked, written.as_bytes(), true);
            assert_eq!(shown.as_bytes(), on_a_terminal);
        }
    }

    impl<O: Write, E: Write> Asking<O, E> {
        /// Takes the next `bytes` from your terminal, and returns whether a
        /// question was open.
        fn answer(&self, bytes: &[u8]) -> bool {
            Self::take(self.lock(), bytes).is_none()
        }

        fn passes(&self, bytes: &[u8]) -> Vec<u8> {
            self.lock().passes(bytes)
        }
    }

    // spec(Run): The question shows the URL escaped as approval prompts are (see [Grants](#grants)), on one line at the bottom of your terminal, and no is the default.
    // spec(Run): While it is open, the harness's output waits, so that nothing draws over the question.
    #[test]
    fn the_question_is_on_the_bottom_row_and_output_waits_for_the_answer() {
        let (stdout, stderr) = (Sent::default(), Sent::default());
        let asking = Asking::new(stdout.clone(), stderr.clone(), None, || (SIZE, 0));
        // With no question open, output shows, and keys pass on.
        asking.show(false, b"before");
        asking.show(true, b"warned");
        assert!(!asking.answer(b"y"));
        assert_eq!(stdout.take(), "before");
        assert_eq!(stderr.take(), "warned");

        let url = "https://example.com/a'b";
        asking.ask(url.as_bytes());
        let question = format!(
            "ap: open in your browser? [y/N] {}",
            agentfile::print_argument(url)
        );
        assert_eq!(stdout.take(), on_the_bottom_row(&question));
        asking.show(false, b"held ");
        asking.show(true, b"also held");
        asking.show(false, b"in order");
        // A second request draws nothing.
        asking.ask(b"https://second.example");
        assert_eq!(stdout.take(), "");
        assert_eq!(stderr.take(), "");

        // Any key but `y` is a no. The line is cleared, and what was held
        // shows.
        assert!(asking.answer(b"\r"));
        assert_eq!(stdout.take(), on_the_bottom_row("") + "held in order");
        assert_eq!(stderr.take(), "also held");
        assert!(!asking.answer(b"y"));
        asking.show(false, b"after");
        assert_eq!(stdout.take(), "after");
    }

    /// What your terminal gets as a question about `https://example.com/` opens,
    /// and as you answer it, once `output` from the guest has passed the filter
    /// and reached it.
    fn asked_and_answered_after(output: &[u8]) -> [String; 2] {
        let (stdout, stderr) = (Sent::default(), Sent::default());
        let asking = Asking::new(stdout.clone(), stderr, None, || (SIZE, 0));
        asking.show(false, &Filter::default().push(output));
        assert_eq!(stdout.take().as_bytes(), output);

        asking.ask(b"https://example.com/");
        let asked = stdout.take();
        assert!(asking.answer(b"n"));
        [asked, stdout.take()]
    }

    /// What your terminal gets of that before the question's text.
    fn before_the_question_after(output: &[u8]) -> String {
        let [asked, _] = asked_and_answered_after(output);
        let question = "ap: open in your browser? [y/N] https://example.com/";
        let (before, _) = asked.split_once(question).unwrap();
        before.to_owned()
    }

    // spec(Run): The question is white on black, in exact colors that output from the guest can't change, and in your terminal's primary font, whatever font the guest selected.
    #[test]
    fn the_question_is_in_colors_the_guest_can_t_redefine() {
        // The guest sets your terminal's default foreground and background
        // to one color.
        let one_color = b"\x1b]10;#1e1e1e\x07\x1b]11;#1e1e1e\x07";
        let before = before_the_question_after(one_color);
        // The last sequence before the text sets white on black, as 24-bit
        // colors.
        let (_, last) = before.rsplit_once("\x1b[").unwrap();
        assert_eq!(last, "38;2;255;255;255;48;2;0;0;0m", "{before:?}");
    }

    // spec(Run): The question is white on black, in exact colors that output from the guest can't change, and in your terminal's primary font, whatever font the guest selected.
    // spec(Run): `ap` doesn't select the guest's font again after the question.
    #[test]
    fn the_question_is_in_the_primary_font_and_the_guest_s_isn_t_put_back() {
        let (stdout, stderr) = (Sent::default(), Sent::default());
        let asking = Asking::new(stdout.clone(), stderr, None, || (SIZE, 0));
        // The guest selects the second alternate font, in which the Linux
        // console sets the high bit of each letter.
        let output = Filter::default().push(b"\x1b[12m");
        asking.show(false, &output);
        assert_eq!(stdout.take(), "\x1b[12m");

        asking.ask(b"https://example.com");
        let line = stdout.take();
        let (before, after) = line.split_once("ap: ").unwrap();
        assert_eq!(fonts(before), ["10"], "{before:?}");
        assert!(asking.answer(b"n"));
        let after = after.to_owned() + &stdout.take();
        assert!(fonts(&after).iter().all(|font| *font == "10"), "{after:?}");
    }

    /// The fonts that `sent` selects, in order: SGR 10 for the primary font,
    /// and 11 to 20 for the others.
    fn fonts(sent: &str) -> Vec<&str> {
        sent.split("\x1b[")
            .filter_map(|sequence| sequence.split_once('m'))
            .flat_map(|(parameters, _)| parameters.split(';'))
            .filter(|parameter| matches!(parameter.parse(), Ok(10..=20)))
            .collect()
    }

    // spec(Run): The question makes its lines single-width and single-height, even when the guest made them double, and they stay so after it.
    #[test]
    fn the_question_makes_a_line_the_guest_made_double_single_for_good() {
        // The top and bottom halves of double height, and double width.
        for double in ["\x1b#3", "\x1b#4", "\x1b#6"] {
            for sent in asked_and_answered_after(format!("\x1b[24;1H{double}").as_bytes()) {
                // Once the cursor is on the line, and before it is cleared, so
                // that all of it is cleared. Nothing makes it double again.
                let (_, on_the_line) = sent.split_once("\x1b[24;1H").unwrap();
                assert!(on_the_line.starts_with("\x1b#5\x1b[2K"), "{sent:?}");
                assert_eq!(sent.matches("\x1b#").count(), 1, "{sent:?}");
            }
        }
    }

    // spec(Run): The question turns off any left and right margins that the guest set, and they stay off after it.
    #[test]
    fn the_question_turns_the_guest_s_margins_off_for_good() {
        // The margins are columns 1 and 20. The line was double before, and
        // xterm makes none single while the margins are on.
        for sent in asked_and_answered_after(b"\x1b[24;1H\x1b#3\x1b[?69h\x1b[1;20s") {
            let (before, after) = sent.split_once("\x1b[?69l").unwrap();
            assert!(!before.contains("\x1b#"), "{sent:?}");
            assert!(after.contains("\x1b#5"), "{sent:?}");
            assert!(!after.contains("\x1b[?69"), "{sent:?}");
        }
    }

    // spec(Run): It shows at once, even when the guest has begun a synchronized update or hasn't finished a string sequence, such as an OSC.
    #[test]
    fn the_question_ends_the_guest_s_synchronized_update() {
        // The guest begins an update and doesn't end it.
        let before = before_the_question_after(b"\x1b[?2026hhalf a frame");
        assert!(before.contains("\x1b[?2026l"), "{before:?}");
    }

    // spec(Run): It shows at once, even when the guest has begun a synchronized update or hasn't finished a string sequence, such as an OSC.
    #[test]
    fn the_question_ends_the_guest_s_unfinished_string_before_anything_else() {
        // The guest begins to set the window's title and doesn't finish.
        let before = before_the_question_after(b"\x1b]0;x");
        assert!(before.starts_with("\x1b\\"), "{before:?}");
    }

    // spec(Run): What the guest then sends of a sequence that the question ended shows as text.
    #[test]
    fn the_rest_of_a_string_the_question_ended_shows_after_it() {
        let (stdout, stderr) = (Sent::default(), Sent::default());
        let asking = Asking::new(stdout.clone(), stderr, None, || (SIZE, 0));
        let mut filter = Filter::default();
        asking.show(false, &filter.push(b"\x1b]0;ti"));
        assert_eq!(stdout.take(), "\x1b]0;ti");
        asking.ask(b"https://example.com");
        assert!(stdout.take().starts_with("\x1b\\"));
        asking.show(false, &filter.push(b"tle\x07"));
        assert!(asking.answer(b"n"));
        assert_eq!(stdout.take(), on_the_bottom_row("") + "tle\x07");
    }

    #[test]
    fn a_question_wider_than_the_terminal_stops_before_its_last_column() {
        let (stdout, stderr) = (Sent::default(), Sent::default());
        let size = Size {
            rows: 5,
            columns: 40,
        };
        let asking = Asking::new(stdout.clone(), stderr, None, move || (size, 0));
        let url = format!("https://example.com/{}", "a".repeat(200));
        asking.ask(url.as_bytes());
        let question = format!("ap: open in your browser? [y/N] {url}");
        assert_eq!(stdout.take(), on_row(5, &question[..39]));
        // The answer clears the row it was asked on.
        assert!(asking.answer(b"n"));
        assert_eq!(stdout.take(), on_row(5, ""));
    }

    #[test]
    fn a_refused_url_asks_nothing_and_holds_nothing() {
        let (stdout, stderr) = (Sent::default(), Sent::default());
        let asking = Asking::new(stdout.clone(), stderr, None, || (SIZE, 0));
        asking.ask(b"http://example.com");
        asking.ask(b"-https://example.com");
        asking.show(false, b"shown");
        assert_eq!(stdout.take(), "shown");
        assert!(!asking.answer(b"y"));
    }

    // spec(Run): Past 1 MiB of it, the question closes as a no.
    #[test]
    fn output_past_what_is_held_closes_the_question_as_a_no() {
        let (stdout, stderr) = (Sent::default(), Sent::default());
        let asking = Asking::new(stdout.clone(), stderr.clone(), None, || (SIZE, 0));
        asking.ask(b"https://example.com");
        stdout.take();
        let half = vec![b'a'; HELD / 2];
        asking.show(false, &half);
        asking.show(true, &half);
        assert_eq!(stdout.take(), "");
        // One more byte is past it: the question goes, what it held shows,
        // and then the byte.
        asking.show(false, b"b");
        let held = String::from_utf8(half).unwrap();
        assert_eq!(stdout.take(), on_the_bottom_row("") + &held + "b");
        assert_eq!(stderr.take(), held);
        assert!(!asking.answer(b"y"));
    }

    #[test]
    fn once_your_keys_end_a_question_closes_and_nothing_more_is_asked() {
        let (stdout, stderr) = (Sent::default(), Sent::default());
        let asking = Asking::new(stdout.clone(), stderr, None, || (SIZE, 0));
        asking.ask(b"https://example.com");
        asking.show(false, b"held");
        stdout.take();
        asking.end();
        assert_eq!(stdout.take(), on_the_bottom_row("") + "held");
        asking.ask(b"https://example.com");
        asking.show(false, b"shown");
        assert_eq!(stdout.take(), "shown");
        assert!(!asking.answer(b"y"));
    }

    #[test]
    fn output_held_back_takes_a_piece_for_each_change_of_stream() {
        let (stdout, stderr) = (Sent::default(), Sent::default());
        let asking = Asking::new(stdout.clone(), stderr.clone(), None, || (SIZE, 0));
        asking.ask(b"https://example.com");
        for _ in 0..1000 {
            asking.show(false, b"");
            asking.show(false, b"o");
        }
        asking.show(true, b"e");
        asking.show(true, b"");
        asking.show(false, b"o");
        assert_eq!(asking.lock().held.len(), 3);
        stdout.take();
        assert!(asking.answer(b"n"));
        assert_eq!(stdout.take(), on_the_bottom_row("") + &"o".repeat(1001));
        assert_eq!(stderr.take(), "e");
    }

    /// A run that an agent called, which keeps each line `ap` sent it.
    #[derive(Default)]
    struct CalledRun(Mutex<Vec<String>>);

    impl CalledRun {
        /// The option that answered the run's question, or `cancelled`, or
        /// nothing until it was answered.
        fn answered(&self) -> Option<String> {
            let sent = self.0.lock().unwrap();
            assert!(sent.len() <= 1, "{sent:?}");
            let line = sent.first()?;
            let Ok(acp::Message::Response { result, .. }) = acp::read(line.as_bytes()) else {
                panic!("{line}");
            };
            let answer = acp::Answer::read(acp::Method::RequestPermission, &result.unwrap());
            match answer {
                Ok(acp::Answer::RequestPermission(acp::Outcome::Selected(option))) => Some(option),
                Ok(acp::Answer::RequestPermission(acp::Outcome::Cancelled)) => {
                    Some("cancelled".to_owned())
                }
                _ => panic!("{line}"),
            }
        }
    }

    impl control::Run for CalledRun {
        fn send(&self, line: &str) {
            self.0.lock().unwrap().push(line.to_owned());
        }

        fn receive(&self) -> Result<control::Received, String> {
            Err("ended".to_owned())
        }

        fn answer(&self, _: u32, _: &[u8]) {}

        fn stop(&self) {}
    }

    /// The options that the fake harness offers: allow once, and reject
    /// once.
    fn harness_options() -> Vec<acp::PermissionOption> {
        let option = |kind: acp::OptionKind| acp::PermissionOption {
            id: kind.name().to_owned(),
            name: kind.name().to_owned(),
            kind,
        };
        vec![
            option(acp::OptionKind::AllowOnce),
            option(acp::OptionKind::RejectOnce),
        ]
    }

    /// A question of `run`, the run `helper-1` of `helper`, that asks a line
    /// feed too.
    fn called_question(run: &Arc<CalledRun>) -> calls::Question {
        called_question_about(run, "Run `ls`\n")
    }

    /// A question of `run`, the run `helper-1` of `helper`, about `title`.
    fn called_question_about(run: &Arc<CalledRun>, title: &str) -> calls::Question {
        let asked = acp::RequestPermission {
            session_id: "helper-1".to_owned(),
            tool_call: acp::ToolCallUpdate {
                id: "c1".to_owned(),
                title: Some(title.to_owned()),
                kind: Some(acp::ToolKind::Execute),
                raw_input: Some(acp::Value::String("ls /home/agent".to_owned())),
                ..acp::ToolCallUpdate::default()
            },
            options: harness_options(),
        };
        calls::Question::new("helper", "helper-1", asked, run, acp::Id::Number(7))
    }

    // spec(Agents calling agents): When the first run is an interactive `ap run`, a called run's questions are asked on the bottom line of its terminal, as the question to open a URL is (see [Run](#run)).
    // spec(Agents calling agents): One question is open at a time, and a called run's question that arrives while one is open is denied.
    // spec(Agents calling agents): A called run's question names its agent and run as `ap: approve for agent <agent>, run <run>?`, and shows the run's own title after it, escaped as approval prompts are.
    // spec(Agents calling agents): On a terminal, `y` or `Y` picks the run's option that allows once, or else the one that allows always, and any other key picks the one that rejects once, or else always.
    // spec(Agents calling agents): A question that is denied picks that one too, and a question with no such option is cancelled.
    // spec(Agents calling agents): When a called run ends while its question is open on a terminal, the question closes as soon as anything else is shown or asked.
    #[test]
    fn a_called_run_s_question_is_on_the_bottom_row_and_your_key_answers_it() {
        let (stdout, stderr) = (Sent::default(), Sent::default());
        let asking = Asking::new(stdout.clone(), stderr, None, || (SIZE, 0));
        let (first, second, third) = (Arc::default(), Arc::default(), Arc::default());
        asking.ask_called(called_question(&first));
        let question = r"ap: approve for agent helper, run helper-1? [y/N] Run `ls`\u{a}";
        assert_eq!(stdout.take(), on_the_bottom_row(question));
        asking.show(false, b"held");
        assert_eq!(stdout.take(), "");

        // Another question, and a URL, while it is open: the question is
        // denied, and the URL dropped, and neither draws anything.
        asking.ask_called(called_question(&second));
        assert_eq!(second.answered().as_deref(), Some("reject_once"));
        asking.ask(b"https://example.com");
        assert_eq!(stdout.take(), "");
        assert_eq!(first.answered(), None);

        // `y` picks the option that allows, and the line clears.
        assert!(asking.answer(b"y"));
        assert_eq!(first.answered().as_deref(), Some("allow_once"));
        assert_eq!(stdout.take(), on_the_bottom_row("") + "held");

        // A question whose run ends holds nothing back: the next output
        // clears it, and the next question is asked.
        let gone = Arc::new(CalledRun::default());
        asking.ask_called(called_question(&gone));
        assert_eq!(stdout.take(), on_the_bottom_row(question));
        drop(gone);
        asking.show(false, b"after");
        assert_eq!(stdout.take(), on_the_bottom_row("") + "after");
        asking.ask_called(called_question(&third));
        assert_eq!(stdout.take(), on_the_bottom_row(question));
        assert!(asking.answer(b"Y"));
        assert_eq!(third.answered().as_deref(), Some("allow_once"));
        stdout.take();

        // So does the next question, with nothing shown before it.
        let (gone, fourth) = (Arc::new(CalledRun::default()), Arc::default());
        asking.ask_called(called_question(&gone));
        drop(gone);
        asking.ask_called(called_question(&fourth));
        let shown = on_the_bottom_row(question) + &on_the_bottom_row("");
        assert_eq!(stdout.take(), shown + &on_the_bottom_row(question));
        assert!(asking.answer(b"n"));
        assert_eq!(fourth.answered().as_deref(), Some("reject_once"));
        stdout.take();

        // Once nothing reads your keys, a question is denied, and draws
        // nothing.
        asking.end();
        let late = Arc::default();
        asking.ask_called(called_question(&late));
        assert_eq!(late.answered().as_deref(), Some("reject_once"));
        assert_eq!(stdout.take(), "");
    }

    // spec(Agents calling agents): A called run's question that is longer than that line also takes the lines above it, as many as it needs, so that all of it shows.
    // spec(Agents calling agents): One that needs more lines than the terminal has is denied, and `ap` warns how to approve it.
    #[test]
    fn a_called_run_s_question_shows_whole_or_is_denied() {
        let stdout = Sent::default();
        let asking_on =
            |size| Asking::new(stdout.clone(), Sent::default(), None, move || (size, 0));
        // The Agentfile's path fills a line of its own, before the grant.
        let agentfile = format!("/home/me/{}/Agentfile", "a".repeat(80));
        let title = format!(
            "{agentfile} asks for more than you approved:\n  PATH /home/me/private\nApprove them?"
        );
        let question = format!(
            "ap: approve for agent helper, run helper-1? [y/N] {}",
            title.replace('\n', r"\u{a}")
        );
        // Each line stops before the last column.
        let lines = [&question[..79], &question[79..158], &question[158..]];
        let drawn = |rows: u16, lines: [&str; 3]| -> String {
            (rows - 2..)
                .zip(lines)
                .map(|(row, line)| on_row(row, line))
                .collect()
        };

        // On 24 rows, and on 3, which it fills.
        for size in [SIZE, Size { rows: 3, ..SIZE }] {
            let (asking, run) = (asking_on(size), Arc::default());
            asking.ask_called(called_question_about(&run, &title));
            assert_eq!(warned(&asking), "");
            assert_eq!(stdout.take(), drawn(size.rows, lines));
            assert_eq!(run.answered(), None);
            // Your key answers it, and clears each of its lines.
            assert!(asking.answer(b"y"));
            assert_eq!(run.answered().as_deref(), Some("allow_once"));
            assert_eq!(stdout.take(), drawn(size.rows, [""; 3]));
        }

        // On 2 rows it is denied, and draws nothing, so no key says yes to it.
        let (asking, run) = (asking_on(Size { rows: 2, ..SIZE }), Arc::default());
        asking.ask_called(called_question_about(&run, &title));
        assert_eq!(
            warned(&asking),
            "ap: denied what agent helper asked in run helper-1, because the question doesn't fit your terminal. To approve it, use a larger terminal, or start the agent yourself with `ap run helper`\n"
        );
        assert_eq!(run.answered().as_deref(), Some("reject_once"));
        assert_eq!(stdout.take(), "");
        assert!(!asking.answer(b"y"));
    }

    /// Takes what `asking` warned of, which shows once the run has ended.
    fn warned<O: Write>(asking: &Asking<O, Sent>) -> String {
        let lines = std::mem::take(&mut *asking.lock().warned.lock());
        String::from_utf8(lines.kept.into()).unwrap()
    }

    /// What a question is asked on: a terminal that writes what it is sent to
    /// `stdout`, and whose size a test sets.
    fn resizable<O: Write>(stdout: O) -> (Asking<O, Sent>, impl Fn(u16, u16)) {
        let now = Arc::new(Mutex::new((SIZE, 0)));
        let read = Arc::clone(&now);
        let asking = Asking::new(stdout, Sent::default(), None, move || *read.lock().unwrap());
        let resize = move |rows, columns| {
            let mut now = now.lock().unwrap();
            *now = (Size { rows, columns }, now.1 + 1);
        };
        (asking, resize)
    }

    // spec(Agents calling agents): When your terminal changes size while a question is open, the question is drawn again for the new size, or denied if it no longer fits, and a key that comes before that denies it.
    #[test]
    fn a_called_run_s_question_follows_your_terminal_s_size_or_is_denied() {
        let stdout = Sent::default();
        let (asking, resize) = resizable(stdout.clone());
        let title = "SHARE /home/me/private";
        let question = format!("ap: approve for agent helper, run helper-1? [y/N] {title}");
        let ask = || {
            resize(24, 80);
            let run = Arc::default();
            asking.ask_called(called_question_about(&run, title));
            assert_eq!(stdout.take(), on_the_bottom_row(&question));
            run
        };

        // A narrower terminal has all of it on 2 lines, and a wider one on 1
        // again. Each time, the lines it was on clear first. A yes then
        // approves it.
        let run = ask();
        asking.show(false, b"held");
        resize(24, 40);
        asking.redraw();
        let narrow = on_row(23, &question[..39]) + &on_row(24, &question[39..]);
        assert_eq!(stdout.take(), on_the_bottom_row("") + &narrow);
        resize(24, 80);
        asking.redraw();
        let cleared = on_row(23, "") + &on_row(24, "");
        assert_eq!(stdout.take(), cleared + &on_the_bottom_row(&question));
        assert_eq!(run.answered(), None);
        assert!(asking.answer(b"y"));
        assert_eq!(run.answered().as_deref(), Some("allow_once"));
        assert_eq!(stdout.take(), on_the_bottom_row("") + "held");

        // One with 2 short lines has no room for it, so it is denied, and
        // both clear, because either can hold what is left of it.
        let run = ask();
        asking.show(false, b"held");
        resize(2, 20);
        assert_eq!(warned(&asking), "");
        asking.redraw();
        let how = "or start the agent yourself with `ap run helper`\n";
        assert!(warned(&asking).ends_with(how));
        assert_eq!(run.answered().as_deref(), Some("reject_once"));
        assert_eq!(stdout.take(), on_row(1, "") + &on_row(2, "") + "held");
        assert!(!asking.answer(b"y"));

        // A yes that comes before it is drawn again could be for only what
        // the smaller terminal showed of it, so it denies it, even when the
        // terminal is back at the size it had, and none of it stays. Only
        // one that has no room for it then is warned of.
        for (sizes, cleared, warns) in [
            (&[(24, 40)][..], on_row(23, "") + &on_row(24, ""), false),
            (&[(1, 40), (24, 80)], on_the_bottom_row(""), false),
            (&[(2, 20)], on_row(1, "") + &on_row(2, ""), true),
        ] {
            let run = ask();
            for &(rows, columns) in sizes {
                resize(rows, columns);
            }
            assert!(asking.answer(b"y"));
            assert_eq!(run.answered().as_deref(), Some("reject_once"));
            assert!(stdout.take().ends_with(&cleared));
            assert_eq!(warned(&asking).ends_with(how), warns, "{sizes:?}");
        }

        // A run that has ended needs no approval.
        drop(ask());
        resize(2, 20);
        assert!(asking.answer(b"y"));
        assert_eq!(warned(&asking), "");
        stdout.take();

        // With no question open, nothing is drawn.
        asking.redraw();
        assert_eq!(stdout.take(), "");
    }

    /// A terminal that says when it is sent something, and takes it only once
    /// a test lets it.
    struct Stalling(mpsc::Sender<()>, mpsc::Receiver<()>);

    impl Write for Stalling {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let _ = self.0.send(());
            let _ = self.1.recv();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    // spec(Agents calling agents): One that needs more lines than the terminal has is denied, and `ap` warns how to approve it.
    #[test]
    fn a_denied_question_s_warning_shows_even_if_the_run_ends_at_once() {
        let ((sent, sends), (go_on, goes_on)) = (mpsc::channel(), mpsc::channel());
        let (asking, resize) = resizable(Stalling(sent, goes_on));
        let (held_back, saying) = HeldBack::start(asking.lock().warned.clone()).unwrap();
        drop(saying);
        let run = Arc::default();
        go_on.send(()).unwrap();
        asking.ask_called(called_question(&run));
        sends.recv().unwrap();

        // The redraw stalls as it clears the question, which it just denied.
        resize(2, 20);
        let mut stderr = Vec::new();
        let answered = thread::scope(|scope| {
            // A panic here drops it, which lets the redraw go on.
            let go_on = go_on;
            scope.spawn(|| asking.redraw());
            sends.recv().unwrap();
            let answered = run.answered();
            say_last(None, Some(held_back), false, &mut stderr);
            go_on.send(()).unwrap();
            answered
        });
        assert_eq!(answered.as_deref(), Some("reject_once"));
        let shown = String::from_utf8(stderr).unwrap();
        assert!(
            shown.ends_with("or start the agent yourself with `ap run helper`\n"),
            "{shown:?}"
        );
    }

    // spec(Agents calling agents): When your terminal changes size while a question is open, the question is drawn again for the new size, or denied if it no longer fits, and a key that comes before that denies it.
    #[test]
    fn a_key_that_your_terminal_s_new_size_splits_says_no() {
        // Alt with `y`, and `y` in the kitty keyboard protocol.
        for (start, rest) in [(&b"\x1b"[..], &b"y"[..]), (b"\x1b[121", b";1:1u")] {
            let (asking, resize) = resizable(Sent::default());
            let run = Arc::default();
            asking.ask_called(called_question(&run));
            assert!(asking.answer(start));
            resize(24, 100);
            asking.redraw();
            assert!(asking.answer(rest));
            assert_eq!(run.answered().as_deref(), Some("reject_once"), "{start:?}");
        }
    }

    // spec(Run): The question shows the URL escaped as approval prompts are (see [Grants](#grants)), on one line at the bottom of your terminal, and no is the default.
    #[test]
    fn a_url_s_question_stays_on_the_bottom_line_when_your_terminal_changes_size() {
        let stdout = Sent::default();
        let (asking, resize) = resizable(stdout.clone());
        asking.ask(b"https://example.com/");
        let question = "ap: open in your browser? [y/N] https://example.com/";
        assert_eq!(stdout.take(), on_the_bottom_row(question));
        // A narrower terminal shows less of it, still on one line.
        resize(24, 40);
        asking.redraw();
        let narrow = on_the_bottom_row(&question[..39]);
        assert_eq!(stdout.take(), on_the_bottom_row("") + &narrow);
        assert!(asking.answer(b"n"));
        assert_eq!(stdout.take(), on_the_bottom_row(""));
    }

    #[test]
    fn a_line_of_wide_characters_stops_before_the_last_column_too() {
        // Each takes 2 columns, so 4 fill 8 of the 9 before the last.
        assert_eq!(wrapped("界界界界界a", 10), ["界界界界", "界a"]);
        assert_eq!(wrapped("a界界界界b", 10), ["a界界界界", "b"]);
    }

    // spec(Agents calling agents): One question is open at a time, and a called run's question that arrives while one is open is denied.
    // spec(Agents calling agents): On a terminal, `y` or `Y` picks the run's option that allows once, or else the one that allows always, and any other key picks the one that rejects once, or else always.
    #[test]
    fn a_url_s_question_while_a_called_run_s_is_open_is_dropped_and_n_says_no() {
        let (stdout, stderr) = (Sent::default(), Sent::default());
        let asking = Asking::new(stdout.clone(), stderr, None, || (SIZE, 0));
        let run = Arc::default();
        asking.ask(b"https://example.com");
        stdout.take();
        // A called run's question while a URL's is open is denied.
        asking.ask_called(called_question(&run));
        assert_eq!(run.answered().as_deref(), Some("reject_once"));
        assert_eq!(stdout.take(), "");
        assert!(asking.answer(b"n"));

        let run = Arc::default();
        asking.ask_called(called_question(&run));
        assert!(asking.answer(b"n"));
        assert_eq!(run.answered().as_deref(), Some("reject_once"));
    }

    /// Whether what `vte` reads holds something you typed, as an oracle for
    /// [`Keys`] about where each sequence ends.
    #[derive(Default)]
    struct Oracle {
        string: bool,
        key: bool,
    }

    impl vte::Perform for Oracle {
        fn print(&mut self, _: char) {
            self.key = true;
        }

        fn execute(&mut self, _: u8) {
            self.key = true;
        }

        fn unhook(&mut self) {
            self.string = true;
        }

        fn osc_dispatch(&mut self, _: &[&[u8]], bell: bool) {
            self.string = !bell;
        }

        fn csi_dispatch(&mut self, _: &vte::Params, marks: &[u8], _: bool, last: char) {
            self.key |= marks.is_empty() && !"IMORcmntx".contains(last);
        }

        fn esc_dispatch(&mut self, _: &[u8], _: bool, last: u8) {
            // The rest of what ends a string.
            self.key |= !(std::mem::take(&mut self.string) && last == b'\\');
        }
    }

    #[test]
    fn a_reply_ends_where_vte_ends_it() {
        let pieces: [&[u8]; 15] = [
            b"\x1b[?1;2$y",
            b"\x1b[4;1$y",
            b"\x1b[12;40R",
            b"\x1b[I",
            b"\x1b[<0;10;5M",
            b"\x1b]11;rgb:1e1e/1e1e/1e1e\x07",
            b"\x1b]4;1;gray\x1b\\",
            b"\x1bP>|kitty(0.42.1)\x1b\\",
            b"\x1bP0+r\ry\x07y\x1b\\",
            b"y",
            b"\r",
            "é".as_bytes(),
            b"\x1b[A",
            b"\x1b[1;5C",
            b"\x1by",
        ];
        for first in pieces {
            for second in pieces {
                for third in pieces {
                    let input = [first, second, third].concat();
                    // Up to each place, so that both agree on where the
                    // first key ends.
                    for end in 0..=input.len() {
                        let input = &input[..end];
                        let mut oracle = Oracle::default();
                        vte::Parser::new().advance(&mut oracle, input);
                        let key = Keys::default().read(input).key;
                        assert_eq!(key.is_some(), oracle.key, "{input:?}");
                    }
                }
            }
        }
    }

    /// What terminals send on their own: replies to a guest's queries, and
    /// reports. Each holds a `y`, or is one of the forms that a terminal can
    /// choose.
    const REPORTS: &[&[u8]] = &[
        // DECRQM, for a private mode and an ANSI one.
        b"\x1b[?1;2$y",
        b"\x1b[4;1$y",
        // The cursor's position, the attributes, and the terminal's size.
        b"\x1b[12;40R",
        b"\x1b[?62;22c",
        b"\x1b[8;24;80t",
        b"\x1b[0n",
        // The colors and styles of a part of the screen.
        b"\x1b[0;1m",
        b"\x1b[m",
        // The kitty keyboard protocol's flags.
        b"\x1b[?1u",
        // A color, ended both ways, and a terminal's name.
        b"\x1b]11;rgb:1e1e/1e1e/1e1e\x07",
        b"\x1b]4;1;gray\x1b\\",
        b"\x1bP>|kitty(0.42.1)\x1b\\",
        // foot repeats what the guest asked for, control characters too.
        b"\x1bP0+r\ry\x07y\xc2\x9cy\x1b\\",
        // xterm's reply about a resource does too.
        b"\x1bP0+Ry\x1b\\",
        b"\x1b_Gi=1;ENOENT:not your file\x1b\\",
        b"\x1b_Gp=1;ENOENT:not your file\x1b\\",
        b"\x1b_G,p=1;ENOENT:not your file\x1b\\",
        b"\x1b_G;ENOENT:not your file\x1b\\",
        b"\x1b_25a1;q;reason=malformed_query\x1b\\",
        // With 8-bit controls, alone and in UTF-8.
        b"\x9b?1;2$y",
        b"\xc2\x9b?1;2$y",
        b"\x90>|Emacs yy\x9c",
        // The focus, and the mouse in each encoding. A coordinate can be a
        // `y`, a NUL, or an 8-bit control.
        b"\x1b[I",
        b"\x1b[O",
        b"\x1b[<0;10;5M",
        b"\x1b[<0;10;5m",
        b"\x1b[32;10;5M",
        b"\x1b[M yy",
        b"\x1b[M \x00y",
        b"\x1b[M \x9by",
        b"\x1b[M \xc2\x9by",
        b"\x1b[M \x7fy",
        b"\x1b[M \xe0\x80",
        // At the end of xterm's highlight tracking.
        b"\x1b[tYy",
        b"\x1b[TyyyyyY",
    ];

    // spec(Run): What your terminal sends on its own, such as the reply to a guest's query or a report of the focus or the mouse, doesn't answer the question, and is dropped while it is open.
    #[test]
    fn a_reply_that_waits_when_a_question_opens_doesn_t_answer_it_wherever_a_read_starts() {
        for reply in REPORTS {
            let waiting = reply.repeat(4);
            // From the end, where a read of the first one starts at its `y`.
            for start in (0..reply.len()).rev() {
                let asking = Asking::new(Sent::default(), Sent::default(), None, || (SIZE, 0));
                let run = Arc::default();
                // The harness gets the start of a reply, and then the
                // question opens.
                assert!(!asking.answer(&waiting[..start]));
                asking.ask_called(called_question(&run));
                for read in waiting[start..].chunks(reply.len()) {
                    assert!(asking.answer(read));
                    assert_eq!(run.answered(), None, "{start} of {reply:?}: {read:?}");
                }
                assert!(asking.answer(b"y"));
                assert_eq!(run.answered().as_deref(), Some("allow_once"), "{reply:?}");
            }
        }
    }

    // spec(Run): What your terminal sends on its own, such as the reply to a guest's query or a report of the focus or the mouse, doesn't answer the question, and is dropped while it is open.
    #[test]
    fn a_focus_or_mouse_report_leaves_the_question_open_for_your_key() {
        for (key, option) in [(b'y', "allow_once"), (b'n', "reject_once")] {
            let asking = Asking::new(Sent::default(), Sent::default(), None, || (SIZE, 0));
            let run = Arc::default();
            asking.ask_called(called_question(&run));
            for report in [&b"\x1b[O"[..], b"\x1b[I", b"\x1b[<35;12;7M"] {
                assert!(asking.answer(report));
                assert_eq!(run.answered(), None, "{report:?}");
            }
            // In the same read as one, too.
            assert!(asking.answer(&[b"\x1b[<0;12;7M", &[key][..], b"\x1b[I"].concat()));
            assert_eq!(run.answered().as_deref(), Some(option));
            assert!(!asking.answer(b"y"));
        }
    }

    /// Has `asking` read `input` in place of your terminal, as [`pass_keys`]
    /// does. With `idle`, that waits for you to type, and otherwise for the
    /// harness to read.
    fn reads_from(
        asking: &Asking<Sent, Sent>,
        input: impl Into<OwnedFd>,
        idle: bool,
    ) -> BorrowedFd<'static> {
        let input = input.into().into_raw_fd();
        // SAFETY: nothing closes it, or owns it any more.
        let input = unsafe { BorrowedFd::borrow_raw(input) };
        let mut asked = asking.lock();
        (asked.input, asked.idle) = (Some(input), idle);
        input
    }

    // spec(Run): What came from your terminal before the question showed goes to the harness, and so does the rest of a paste that was still coming, and neither answers the question.
    // spec(Agents calling agents): When the first run is an interactive `ap run`, a called run's questions are asked on the bottom line of its terminal, as the question to open a URL is (see [Run](#run)).
    #[test]
    fn what_waits_when_a_question_opens_goes_to_the_harness_and_only_a_later_key_answers() {
        let long = [b"y".repeat(KEYS), b"\x1b[?1;2$y".to_vec()].concat();
        let waiting: [&[u8]; 7] = [
            b"y",
            b"yes, y\r",
            b"\x1b[200~y\ry\x1b[201~",
            // The `y` key in the kitty keyboard protocol, a terminal's reply,
            // and Esc, which is also the start of one.
            b"\x1b[121u\x1b[121;1:3u",
            b"\x1b[?1;2$y",
            b"n\x1b",
            &long,
        ];
        for waiting in waiting {
            for idle in [false, true] {
                let (input, mut terminal) = io::pipe().unwrap();
                terminal.write_all(waiting).unwrap();
                let asking = Asking::new(Sent::default(), Sent::default(), None, || (SIZE, 0));
                let input = reads_from(&asking, input, idle);
                let run = Arc::default();
                asking.ask_called(called_question(&run));
                // A harness that reads nothing can keep your answer waiting too.
                if !idle {
                    terminal.write_all(b"y").unwrap();
                }
                drop(terminal);
                let mut passed = Vec::new();
                while let bytes @ [_, ..] = &asking.read(input).unwrap()[..] {
                    passed.extend_from_slice(bytes);
                }
                assert_eq!(passed, waiting, "{idle}");
                if idle {
                    assert_eq!(run.answered(), None, "{waiting:?}");
                    assert!(asking.answer(b"y"));
                }
                let answer = run.answered();
                assert_eq!(answer.as_deref(), Some("allow_once"), "{waiting:?} {idle}");
            }
        }
    }

    // spec(Run): What came from your terminal before the question showed goes to the harness, and so does the rest of a paste that was still coming, and neither answers the question.
    #[test]
    fn the_rest_of_a_paste_doesn_t_answer_a_question() {
        for idle in [false, true] {
            let (input, mut terminal) = io::pipe().unwrap();
            let (shows, shown) = mpsc::channel();
            let size = move || {
                let _ = shows.send(());
                (SIZE, 0)
            };
            let asking = Asking::new(Sent::default(), Sent::default(), None, size);
            let input = reads_from(&asking, input, idle);
            // The harness has the start of it, and your terminal sends the rest
            // as the question shows, however long this host takes to run that.
            assert!(!asking.answer(&[b'a'; QUEUE]));
            asking.lock().pasted.1 += PASTE_TIME * 100;
            let run = Arc::default();
            thread::scope(|scope| {
                scope.spawn(move || {
                    shown.recv().unwrap();
                    terminal.write_all(b"y").unwrap();
                });
                asking.ask_called(called_question(&run));
            });
            assert_eq!(asking.read(input).unwrap(), b"y", "{idle}");
            assert_eq!(asking.read(input).unwrap(), b"", "{idle}");
            assert_eq!(run.answered(), None, "{idle}");
        }
    }

    // spec(Run): Past 1 MiB of that, or when it still comes 5 seconds later, the question closes as a no.
    #[test]
    fn a_question_closes_as_a_no_when_too_much_comes_before_it() {
        let answer = |before: usize, input: OwnedFd| {
            let asking = Asking::new(Sent::default(), Sent::default(), None, || (SIZE, 0));
            reads_from(&asking, input, false);
            // What an earlier question took, and the harness hasn't read.
            asking.lock().before.resize(before, b'a');
            let run = Arc::default();
            asking.ask_called(called_question(&run));
            (run.answered(), asking.lock().before.len())
        };
        let no = || Some("reject_once".to_owned());
        for (before, typed, closes) in [
            (HELD - 1, &b"y"[..], None),
            (HELD, b"y", no()),
            (HELD + 1, b"", no()),
        ] {
            // The terminal stays open, and sends nothing more.
            let (input, mut terminal) = io::pipe().unwrap();
            terminal.write_all(typed).unwrap();
            let took = (closes, before + typed.len());
            assert_eq!(answer(before, input.into()), took);
        }
        // One with no end.
        let endless = File::open("/dev/zero").unwrap().into();
        assert_eq!(answer(0, endless), (no(), HELD + KEYS));
    }

    // spec(Run): Past 1 MiB of that, or when it still comes 5 seconds later, the question closes as a no.
    #[test]
    fn a_question_closes_as_a_no_when_what_comes_before_it_takes_too_long() {
        for (typed, answer) in [(&b"y"[..], Some("reject_once")), (b"", None)] {
            let (input, mut terminal) = io::pipe().unwrap();
            terminal.write_all(typed).unwrap();
            let asking = Asking::new(Sent::default(), Sent::default(), None, || (SIZE, 0));
            let run = Arc::default();
            asking.ask_called(called_question(&run));
            let input = reads_from(&asking, input, false);
            asking.lock().take_before(Instant::now());
            assert_eq!(run.answered().as_deref(), answer, "{typed:?}");
            // It goes to the harness all the same.
            drop(terminal);
            assert_eq!(asking.read(input).unwrap(), typed);
        }
    }

    // spec(Run): What came from your terminal before the question showed goes to the harness, and so does the rest of a paste that was still coming, and neither answers the question.
    #[test]
    fn a_key_that_was_read_before_a_question_opened_doesn_t_answer_it() {
        let asking = Asking::new(Sent::default(), Sent::default(), None, || (SIZE, 0));
        let (first, second) = (Arc::default(), Arc::default());
        // You press Esc, which could start a reply, so it waits for the rest.
        asking.ask_called(called_question(&first));
        assert!(asking.answer(b"\x1b"));
        assert!(asking.may_have_key());
        // Meanwhile, the question closes, and another opens.
        asking.show(false, &vec![b'x'; HELD + 1]);
        assert_eq!(first.answered().as_deref(), Some("reject_once"));
        asking.ask_called(called_question(&second));
        asking.answer_no();
        assert_eq!(second.answered(), None);
        assert!(asking.answer(b"y"));
        assert_eq!(second.answered().as_deref(), Some("allow_once"));
    }

    // spec(Run): What you type in the form of one, such as F3 with a modifier on some terminals, counts as one.
    #[test]
    fn what_you_type_in_the_form_of_a_reply_answers_nothing() {
        let asking = Asking::new(Sent::default(), Sent::default(), None, || (SIZE, 0));
        let run = Arc::default();
        // Esc, and then vim's keys to paste and go to the end of the line.
        for typed in [&b"\x1b"[..], b"P", b"$"] {
            assert!(!asking.answer(typed));
        }
        asking.ask_called(called_question(&run));
        assert!(asking.answer(b"y"));
        assert_eq!(run.answered(), None);
        // F3 with Shift, on xterm. It ends what came before it.
        assert!(asking.answer(b"\x1b[1;2R"));
        assert_eq!(run.answered(), None);
        assert!(asking.answer(b"y"));
        assert_eq!(run.answered().as_deref(), Some("allow_once"));
    }

    // spec(Run): The first key you type answers it, and reaches nothing else.
    // spec(Agents calling agents): On a terminal, `y` or `Y` picks the run's option that allows once, or else the one that allows always, and any other key picks the one that rejects once, or else always.
    #[test]
    fn each_key_answers_whatever_you_typed_before_the_question() {
        let answered = |before: &[&[u8]], typed: &[u8]| {
            let asking = Asking::new(Sent::default(), Sent::default(), None, || (SIZE, 0));
            let run = Arc::default();
            for read in before {
                assert!(!asking.answer(read));
            }
            asking.ask_called(called_question(&run));
            assert!(asking.answer(typed));
            run.answered()
        };
        // What starts a sequence is also a key: Esc, or Alt with a
        // character.
        let before: [&[&[u8]]; 18] = [
            &[],
            &[b"\x1b"],
            &[b"\x1bO"],
            &[b"\x1b["],
            &[b"\x1b]"],
            &[b"\x1bP"],
            &[b"\x1b_"],
            &[b"\x1by"],
            &[b"\x1b[A"],
            &[b"\x1b", b"P"],
            // In a harness with vim's keys.
            &[b"\x1b", b"P", b"1", b"."],
            &[b"\x1b", b"P", b" "],
            &[b"\x1b", b"P", b"3", b"p"],
            &[b"\x1b", b"]", b"0"],
            &[b"\x1b", b"]", b";"],
            &[b"\x1b", b"_", b"G"],
            &[b"\x1b[200~pasted\x1b[201~"],
            &["w ś 웛".as_bytes()],
        ];
        for before in before {
            for yes in [&b"y"[..], b"Y", b"yes", b"y\x1b[I", b"\x1b[121u"] {
                assert_eq!(
                    answered(before, yes).as_deref(),
                    Some("allow_once"),
                    "{before:?} {yes:?}"
                );
            }
            for no in [
                &b"n"[..],
                b"\r",
                b"\x03",
                b"\x7f",
                "é".as_bytes(),
                b"ny",
                b"1y",
                b"Py",
                b"iy",
                // Esc twice, then Alt with a character, and keys that are
                // sequences.
                b"\x1b\x1b",
                b"\x1by",
                b"\x1b[A",
                b"\x1bOA",
                b"\x1b[15~",
                b"\x1b[1;5C",
                b"\x1b[200~y\x1b[201~",
                b"\x1b[121;5u",
                b"\x1b[27;5;121~",
            ] {
                assert_eq!(
                    answered(before, no).as_deref(),
                    Some("reject_once"),
                    "{before:?} {no:?}"
                );
            }
            // Alt with `y`, which the connection split.
            let asking = Asking::new(Sent::default(), Sent::default(), None, || (SIZE, 0));
            let run = Arc::default();
            for read in before {
                assert!(!asking.answer(read));
            }
            asking.ask_called(called_question(&run));
            assert!(asking.answer(b"\x1b"));
            assert!(asking.answer(b"y"));
            assert_eq!(run.answered().as_deref(), Some("reject_once"), "{before:?}");
        }
    }

    // spec(Run): When the harness makes your terminal send keys as sequences of the kitty keyboard protocol or modifyOtherKeys, `y` and `Y` still say yes, and `y` with Ctrl or Alt still says no.
    #[test]
    fn y_says_yes_in_each_form_that_a_terminal_sends() {
        let answered = |reads: &[&[u8]]| {
            let asking = Asking::new(Sent::default(), Sent::default(), None, || (SIZE, 0));
            let run = Arc::default();
            asking.ask_called(called_question(&run));
            for read in reads {
                assert!(asking.answer(read));
            }
            run.answered()
        };
        for yes in [
            &b"\x1b[121u"[..],
            b"\x1b[121;1u",
            b"\x1b[121;1:1u",
            // `Y`, with Shift, Caps Lock, and Num Lock, and with the key's
            // other forms and its text.
            b"\x1b[121;2u",
            b"\x1b[121;65u",
            b"\x1b[121;130:1u",
            b"\x1b[121:89;2u",
            b"\x1b[121:89:122;2:1;89u",
            b"\x1b[121;;121u",
            // Text that no key typed, as from an input method.
            b"\x1b[0;;121u",
            // modifyOtherKeys, in both of its formats.
            b"\x1b[27;1;121~",
            b"\x1b[27;2;89~",
            b"\x1b[89;2u",
            // With an 8-bit control.
            b"\x9b121u",
        ] {
            assert_eq!(answered(&[yes]).as_deref(), Some("allow_once"), "{yes:?}");
            for at in 1..yes.len() {
                let split = answered(&[&yes[..at], &yes[at..]]);
                assert_eq!(split.as_deref(), Some("allow_once"), "{yes:?} {at}");
            }
        }
        for no in [
            // Alt, Ctrl, Super, Hyper, and Meta, and Ctrl with Shift.
            &b"\x1b[121;3u"[..],
            b"\x1b[121;5u",
            b"\x1b[121;9u",
            b"\x1b[121;17u",
            b"\x1b[121;33u",
            b"\x1b[121;6u",
            b"\x1b[27;3;121~",
            b"\x1b[27;5;121~",
            b"\x1b[27;6;89~",
            // Other keys, one of them where a US keyboard has its `y`, and one
            // that types another character with AltGr.
            b"\x1b[110u",
            b"\x1b[13u",
            b"\x1b[27u",
            b"\x1b[1085::121u",
            b"\x1b[121;;8592u",
            b"\x1b[121;;121:769u",
            b"\x1b[1;1:1A",
            // Not `y` in this form, and no modifiers that a terminal sends.
            b"\x1b[121~",
            b"\x1b[121;0u",
        ] {
            assert_eq!(answered(&[no]).as_deref(), Some("reject_once"), "{no:?}");
        }
    }

    // spec(Run): Neither the release or repeat of a key that such a sequence reports, nor a modifier or a lock key pressed alone, answers the question.
    #[test]
    fn only_a_key_that_you_press_answers() {
        let still_open: [&[u8]; 14] = [
            // The release of Enter, `y`, an arrow, Delete, and `Ctrl-C`.
            b"\x1b[13;1:3u",
            b"\x1b[121;1:3u",
            b"\x1b[1;1:3A",
            b"\x1b[3;1:3~",
            b"\x1b[99;5:3u",
            // Enter and `y`, still held.
            b"\x1b[13;1:2u",
            b"\x1b[121;1:2;121u",
            // Shift on either side, Ctrl, AltGr, Caps Lock, and Num Lock.
            b"\x1b[57441;2u",
            b"\x1b[57447;2:1u",
            b"\x1b[57442;5u",
            b"\x1b[57453u",
            b"\x1b[57358;65u",
            b"\x1b[57360;129u",
            // The last of the modifiers.
            b"\x1b[57454u",
        ];
        for typed in still_open {
            for at in 0..typed.len() {
                let asking = Asking::new(Sent::default(), Sent::default(), None, || (SIZE, 0));
                let run = Arc::default();
                // The question opens at each place in it.
                assert!(!asking.answer(&typed[..at]));
                asking.ask_called(called_question(&run));
                assert!(asking.answer(&typed[at..]));
                assert_eq!(run.answered(), None, "{typed:?} {at}");
                assert!(asking.answer(b"\x1b[121;2:1u"));
                assert_eq!(run.answered().as_deref(), Some("allow_once"), "{typed:?}");
            }
        }
        // A `y` that you pressed before the question opened isn't a yes to it.
        let pressed = b"\x1b[121;1:1u";
        for at in 1..pressed.len() {
            let asking = Asking::new(Sent::default(), Sent::default(), None, || (SIZE, 0));
            let run = Arc::default();
            assert!(!asking.answer(&pressed[..at]));
            asking.ask_called(called_question(&run));
            assert!(asking.answer(&pressed[at..]));
            assert_eq!(run.answered().as_deref(), Some("reject_once"), "{at}");
        }
    }

    // spec(Run): The first key you type answers it, and reaches nothing else.
    #[test]
    fn the_repeat_and_release_of_the_key_that_answers_reach_nothing() {
        // What you typed before the question, and the answer after it.
        let answered = |before: &[u8], answer: &[u8]| {
            let asking = Asking::new(Sent::default(), Sent::default(), None, || (SIZE, 0));
            let run = Arc::default();
            assert!(!asking.answer(before));
            assert_eq!(asking.passes(before), before);
            asking.ask_called(called_question(&run));
            assert!(asking.answer(answer));
            if asking.may_have_key() {
                asking.answer_no();
            }
            assert!(run.answered().is_some(), "{answer:?}");
            asking
        };
        let passes = |asking: &Asking<Sent, Sent>, read: &[u8]| {
            assert!(!asking.answer(read));
            asking.passes(read)
        };
        // Each press, and what its key sends after it.
        let keys: [(&[u8], &[u8], &[u8]); 14] = [
            (b"\x1b[121u", b"\x1b[121;1:2u", b"\x1b[121;1:3u"),
            (b"\x1b[121;1:1;121u", b"\x1b[121;1:2;121u", b"\x1b[121;1:3u"),
            // `Y`, with Shift released first.
            (b"\x1b[121:89;2u", b"\x1b[121:89;2:2u", b"\x1b[121;1:3u"),
            // `n`, Enter, Esc, an arrow in both forms, and Delete.
            (b"\x1b[110u", b"\x1b[110;1:2u", b"\x1b[110;1:3u"),
            (b"\x1b[13u", b"\x1b[13;1:2u", b"\x1b[13;1:3u"),
            (b"\x1b[27u", b"\x1b[27;1:2u", b"\x1b[27;1:3u"),
            (b"\x1b[A", b"\x1b[1;1:2A", b"\x1b[1;1:3A"),
            (b"\x1b[1;1:1A", b"\x1b[1;1:2A", b"\x1b[1;1:3A"),
            (b"\x1b[3~", b"\x1b[3;1:2~", b"\x1b[3;1:3~"),
            // With an 8-bit control, in UTF-8.
            (b"\xc2\x9b121u", b"\xc2\x9b121;1:2u", b"\xc2\x9b121;1:3u"),
            // Keys that send a character, and only their release as a
            // sequence, which needn't name that character.
            (b"y", b"", b"\x1b[121;1:3u"),
            (b"Y", b"", b"\x1b[121;2:3u"),
            (b"?", b"", b"\x1b[47;2:3u"),
            (b"\x1b", b"", b"\x1b[27;1:3u"),
        ];
        for (press, repeat, release) in keys {
            let asking = answered(b"", press);
            assert_eq!(passes(&asking, repeat), b"", "{press:?}");
            assert_eq!(passes(&asking, repeat), b"", "{press:?}");
            assert_eq!(passes(&asking, release), b"", "{press:?}");
            // The same key, pressed again, goes to the harness.
            for typed in [press, repeat, release] {
                assert_eq!(passes(&asking, typed), typed, "{press:?}");
            }

            // All in one read, among other keys.
            let asking = answered(b"", press);
            let read = [b"\x1b[97u", repeat, repeat, b"\x1b[97;1:3u", release].concat();
            let others: &[u8] = b"\x1b[97u\x1b[97;1:3u";
            if !repeat.is_empty() {
                assert_eq!(passes(&asking, &read), others, "{press:?}");
                assert_eq!(passes(&asking, release), release, "{press:?}");
            }

            // Released in the read that answers, so what is next isn't its.
            let asking = answered(b"", &[press, release].concat());
            assert_eq!(passes(&asking, release), release, "{press:?}");
        }

        // One whose start has gone on goes on whole.
        for release in [&b"\x1b[121;1:3u"[..], b"\xc2\x9b121;1:3u"] {
            for at in 1..release.len() {
                let asking = answered(b"", b"\x1b[121u");
                let read = [&release[..at], &release[at..]].map(|read| passes(&asking, read));
                assert_eq!(read.concat(), release, "{release:?} {at}");
            }
        }

        // The release of Shift, which you held for `?`, isn't that key's.
        let asking = answered(b"", b"?");
        let shift = b"\x1b[57441;1:3u";
        assert_eq!(passes(&asking, shift), shift);
        assert_eq!(passes(&asking, b"\x1b[47;1:3u"), b"");

        // Keys that you pressed before the question go on, as do their
        // releases, whether or not the answer's came by then.
        for answer in [&b"\x1b[121u"[..], b"y"] {
            let asking = answered(b"\x1b[13u\x1b[1;1:1A", answer);
            for release in [&b"\x1b[13;1:3u"[..], b"\x1b[1;1:3A"] {
                assert_eq!(passes(&asking, release), release);
            }
            assert_eq!(passes(&asking, b"\x1b[121;1:3u"), b"");
        }

        // A terminal that reports no releases leaves the next keys alone.
        for answer in [&b"y"[..], b"?", b"\x1b[27;1;121~"] {
            let asking = answered(b"", answer);
            let typed = b"yes\r\x1b[A\x1b[121u\x1b[121;1:3u";
            assert_eq!(passes(&asking, typed), typed, "{answer:?}");
        }
    }

    /// The message that `client` sent, as one ACP request for permission:
    /// its ID, and what it asks.
    fn asked_of(client: &Sent) -> (acp::Id, acp::RequestPermission) {
        let sent = client.take_bytes();
        let mut frames = sent.as_slice();
        let Ok(Some(FromRun::Acp(message))) = runs::read_from_run(&mut frames) else {
            panic!("{sent:?}");
        };
        assert!(frames.is_empty(), "{sent:?}");
        match acp::read(&message) {
            Ok(acp::Message::Request {
                id,
                request: acp::Request::RequestPermission(asked),
            }) => (id, asked),
            other => panic!("{other:?}"),
        }
    }

    /// The client's answer to the question with this ID: the option `chosen`.
    fn chose(id: &acp::Id, chosen: &str) -> Vec<u8> {
        let chosen = acp::Outcome::Selected(chosen.to_owned());
        let result = Ok(acp::Answer::RequestPermission(chosen).value());
        let id = id.clone();
        (acp::Message::Response { id, result }.write().unwrap()).into_bytes()
    }

    // spec(Agents calling agents): When the chain's first run is a session, its client gets a called run's questions, in the first run's session, with a tool call of `ap`'s own whose title names the called agent and its run (see [Questions](#questions)).
    // spec(Agents calling agents): One question is open at a time, and a called run's question that arrives while one is open is denied.
    // spec(Agents calling agents): A called run's question names its agent and run as `ap: approve for agent <agent>, run <run>?`, and shows the run's own title after it, escaped as approval prompts are.
    // spec(Agents calling agents): A session's client gets none of the run's tool call but that title.
    // spec(Agents calling agents): It gets the options that the run offers, and its choice goes back to the run.
    // spec(Agents calling agents): A question that is denied picks that one too, and a question with no such option is cancelled.
    // spec(Agents calling agents): In a session, such a question stays open until the client answers it, and that answer goes nowhere.
    #[test]
    fn a_session_s_client_gets_a_called_run_s_question_with_its_options() {
        let sent = Sent::default();
        let client = AskingClient::new("boss-1", None, sent.clone());
        let (first, second) = (Arc::default(), Arc::default());
        client.ask_called(called_question(&first));
        let (id, asked) = asked_of(&sent);
        assert_eq!(asked.session_id, "boss-1");
        // The tool call is `ap`'s own, so the guest can't answer it, and it
        // has nothing of the run's but its title.
        assert!(asked.tool_call.id.starts_with("ap-"), "{asked:?}");
        assert_eq!(id, acp::Id::String(asked.tool_call.id.clone()));
        let title = r"ap: approve for agent helper, run helper-1? Run `ls`\u{a}";
        let own = acp::ToolCallUpdate {
            id: asked.tool_call.id.clone(),
            title: Some(title.to_owned()),
            ..acp::ToolCallUpdate::default()
        };
        assert_eq!(asked.tool_call, own);
        assert_eq!(asked.options, harness_options());

        // Another question, and a URL, while it is open: the question is
        // denied, and neither reaches the client.
        client.ask_called(called_question(&second));
        assert_eq!(second.answered().as_deref(), Some("reject_once"));
        client.ask(b"https://example.com");
        assert_eq!(sent.take_bytes(), b"");

        // An answer to another question isn't its answer. The client's goes
        // to the run that asked, with the option it chose.
        assert!(!client.answer(&chose(&acp::Id::String("ap-0f".to_owned()), "allow_once")));
        assert_eq!(first.answered(), None);
        assert!(client.answer(&chose(&id, "allow_once")));
        assert_eq!(first.answered().as_deref(), Some("allow_once"));
        assert!(!client.answer(&chose(&id, "allow_once")));

        // A question whose run ends stays open, because the client still
        // shows it, so the next one is denied. Its answer goes nowhere,
        // not to the guest, and then the next one is asked.
        let (gone, denied, next) = (
            Arc::new(CalledRun::default()),
            Arc::default(),
            Arc::default(),
        );
        client.ask_called(called_question(&gone));
        let (gone_id, _) = asked_of(&sent);
        drop(gone);
        client.ask_called(called_question(&denied));
        assert_eq!(denied.answered().as_deref(), Some("reject_once"));
        assert_eq!(sent.take_bytes(), b"");
        assert!(client.answer(&chose(&gone_id, "allow_once")));
        client.ask_called(called_question(&next));
        let (next_id, _) = asked_of(&sent);
        assert!(client.answer(&chose(&next_id, "reject_once")));
        assert_eq!(next.answered().as_deref(), Some("reject_once"));
    }

    // spec(Agents calling agents): A headless `ap run` reads none of your keys, so a called run's questions are denied there.
    // spec(Agents calling agents): A question that is denied picks that one too, and a question with no such option is cancelled.
    #[test]
    fn a_headless_run_denies_a_called_run_s_question() {
        let run = Arc::default();
        asker(None, None)(called_question(&run));
        assert_eq!(run.answered().as_deref(), Some("reject_once"));
    }

    /// The rules that `rules` give each mount, as `(argument, path)`
    /// pairs, or the errors.
    fn placed(
        rules: &[&str],
        directories: &[&str],
        mounts: &[Mount],
    ) -> Result<Vec<Vec<(String, String)>>, Vec<String>> {
        let text: String = rules
            .iter()
            .map(|rule| format!("PERMISSIONS {rule}\n"))
            .collect();
        let instructions = agentfile::parse(&format!("AGENT claude\n{text}")).unwrap();
        let files = Files::read(&instructions).unwrap();
        let shown = |rules: Vec<share::Rule>| {
            (rules.iter())
                .map(|rule| (rule.argument(), rule.path.to_str().unwrap().to_owned()))
                .collect()
        };
        match place_rules(&files.permissions, directories, mounts) {
            Ok(placed) => Ok(placed.into_iter().map(shown).collect()),
            Err(errors) => Err(errors.into_iter().map(|error| error.message).collect()),
        }
    }

    fn mount(path: &str, directory: bool) -> Mount<'_> {
        Mount {
            path,
            directory,
            shows: None,
        }
    }

    fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        (pairs.iter())
            .map(|(argument, path)| (argument.to_string(), path.to_string()))
            .collect()
    }

    #[test]
    fn a_rule_goes_to_the_share_that_serves_its_path_and_each_one_beneath_it() {
        let mounts = [
            mount("/home/agent/work", true),
            mount("/srv/todo.md", false),
            mount("/home/agent/work2", true),
        ];
        let rules = [
            "-read:.env",
            "+write:./src/../docs",
            "-write:~",
            "-read:/srv/todo.md",
            "-write:/",
            "+read:/home/agent/work/",
        ];
        let placed = placed(&rules, &["/home/agent/work"], &mounts).unwrap();
        let work = [
            ("-read:4", ".env"),
            ("+write:4", "docs"),
            ("-write:2", ""),
            ("-write:0", ""),
            ("+read:3", ""),
        ];
        let todo = [("-read:2", ""), ("-write:0", "")];
        let work2 = [("-write:2", ""), ("-write:0", "")];
        assert_eq!(placed, [pairs(&work), pairs(&todo), pairs(&work2)]);
    }

    // spec(PERMISSIONS): A rule for a guest path outside every share and persisted state is an error that names the path, at build time and at run time.
    #[test]
    fn a_run_refuses_a_rule_that_no_share_could_enforce() {
        let mounts = [
            mount("/home/agent/work", true),
            mount("/srv/todo.md", false),
            mount("/home/agent/.claude/projects", true),
        ];
        let rules = [
            "-read:/etc/hosts",
            "-read:/srv/todo.md/x",
            "-read:~/.claude/projects/a",
            "-write:~",
            "-read:.env",
            "-read:../notes",
        ];
        let errors = placed(&rules, &["/home/agent/work", "/srv"], &mounts).unwrap_err();
        assert_eq!(
            errors,
            [
                "`PERMISSIONS -read:/etc/hosts`: `/etc/hosts` is outside every share and persisted state",
                "`PERMISSIONS -read:/srv/todo.md/x`: `/srv/todo.md/x` is outside every share and persisted state",
                "`PERMISSIONS -read:../notes`: `/home/agent/notes` is outside every share and persisted state",
            ]
        );
    }

    // spec(PERMISSIONS): `PERMISSIONS` decides which files in shares and in persisted state the agent can read and write.
    #[test]
    fn a_rule_goes_to_the_persisted_state_it_covers() {
        let mounts = [
            mount("/home/agent", true),
            mount("/home/agent/work", true),
            mount("/home/agent/.claude/projects", true),
        ];
        let rules = ["-read:~/.claude/projects/a", "-write:~", "-read:~/.bashrc"];
        let placed = placed(&rules, &["/home/agent/work"], &mounts).unwrap();
        let home = [("-write:2", ""), ("-read:3", ".bashrc")];
        let sessions = [("-read:5", "a"), ("-write:2", "")];
        assert_eq!(
            placed,
            [pairs(&home), pairs(&[("-write:2", "")]), pairs(&sessions)]
        );
    }

    // spec(PERMISSIONS): When `ap run --share` moves the working directory, a relative rule applies in both places, so `--share` can't lift it.
    #[test]
    fn a_relative_rule_holds_in_each_directory_and_any_other_rule_once() {
        let mounts = [
            mount("/home/agent/project", true),
            mount("/home/agent/work", true),
        ];
        let rules = ["-read:.env", "+write:docs", "-write:~/work/x"];
        let directories = ["/home/agent/project", "/home/agent/work"];
        let relative = [("-read:4", ".env"), ("+write:4", "docs")];
        let own = [&relative[..], &[("-write:4", "x")]].concat();
        assert_eq!(
            placed(&rules, &directories, &mounts).unwrap(),
            [pairs(&relative), pairs(&own)]
        );
        // One place that holds the rule is enough.
        assert_eq!(
            placed(&rules[..1], &["/home/agent", "/home/agent/work"], &mounts).unwrap(),
            [Vec::new(), pairs(&relative[..1])]
        );
    }

    // spec(PERMISSIONS): A `-` rule also covers what its path leads to through symlinks in shares, as they are when the run starts, and the path after each symlink on the way.
    // spec(PERMISSIONS): So if `.github` is a symlink to `ci/github`, `-write:.github/workflows` covers `ci/github/workflows` too.
    // spec(PERMISSIONS): A `..` after a missing entry or a file goes up from it as from a directory, because the agent could make one there.
    // spec(PERMISSIONS): What a symlink leads to outside every share and persisted state holds none of your files, so it adds nothing to the rule.
    // spec(PERMISSIONS): A `+` rule doesn't follow symlinks, so a symlink the agent made can't widen what it allows.
    #[test]
    fn a_run_s_rule_also_covers_what_its_path_leads_to_through_symlinks() {
        let root = std::env::temp_dir().join(format!("ap-run-symlinks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (work, lib) = (root.join("work"), root.join("lib"));
        for dir in [work.join("ci/github/workflows"), work.join("config")] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(work.join("config/file"), "").unwrap();
        fs::create_dir_all(lib.join("docs")).unwrap();
        for (target, link) in [
            // A directory on the way, and the last name.
            ("ci/github", ".github"),
            ("config/env", ".env"),
            // Two in a row, the second to a guest path.
            ("hop", "chain"),
            ("/home/agent/work/ci", "hop"),
            // A `..` after a symlink goes up from where that one leads.
            ("ci/github", "current"),
            ("current/../secret", "up"),
            // A symlink after a `..` through a directory.
            ("config/../chain", "back"),
            // Into another share, and out of every share.
            ("../lib/docs", "docs"),
            ("/etc", "system"),
            // Around a loop leads nowhere, past the path after each symlink
            // on the way.
            ("loop", "loop"),
            ("b", "a"),
            ("a", "b"),
            // Up from a missing entry, a file, or a file share.
            ("missing/new/../../current/new", "ahead"),
            ("config/file/../env", "through"),
            ("/srv/todo.md/x/../../../home/agent/work/secret", "past"),
            ("through", "via"),
            // Into persisted state.
            ("/home/agent/.claude/projects", "sessions"),
        ] {
            std::os::unix::fs::symlink(target, work.join(link)).unwrap();
        }
        // One more in a row than the guest's kernel follows.
        for n in 0..=MOST_SYMLINKS {
            let link = format!("l{n}");
            std::os::unix::fs::symlink(format!("l{}", n + 1), work.join(link)).unwrap();
        }
        let (work, lib) = (File::open(&work).unwrap(), File::open(&lib).unwrap());
        let mounts = [
            Mount {
                shows: Some(Shows::Host(&work)),
                ..mount("/home/agent/work", true)
            },
            Mount {
                shows: Some(Shows::Host(&lib)),
                ..mount("/home/agent/lib", true)
            },
            mount("/home/agent/.claude/projects", true),
            mount("/srv/todo.md", false),
        ];
        let rules = [
            "-write:.github/workflows",
            "-read:.env",
            "-write:chain/github",
            "-write:up",
            "-write:docs/api",
            "-read:system/passwd",
            "-write:loop/x",
            "-write:a/x",
            "-write:through",
            "-write:back/github",
            "-write:past",
            "-write:via",
            "-write:ahead",
            "+write:.github/workflows",
        ];
        let placed_in = |rules: &[&str]| placed(rules, &["/home/agent/work"], &mounts);
        let in_work = [
            ("-write:5", ".github/workflows"),
            ("-write:6", "ci/github/workflows"),
            ("-read:4", ".env"),
            ("-read:5", "config/env"),
            ("-write:5", "chain/github"),
            ("-write:5", "hop/github"),
            ("-write:5", "ci/github"),
            ("-write:4", "up"),
            ("-write:5", "ci/secret"),
            ("-write:5", "docs/api"),
            ("-read:5", "system/passwd"),
            ("-write:5", "loop/x"),
            ("-write:5", "a/x"),
            ("-write:5", "b/x"),
            ("-write:4", "through"),
            ("-write:5", "config/env"),
            ("-write:5", "back/github"),
            ("-write:5", "chain/github"),
            ("-write:5", "hop/github"),
            ("-write:5", "ci/github"),
            ("-write:4", "past"),
            ("-write:4", "secret"),
            ("-write:4", "via"),
            ("-write:4", "through"),
            ("-write:5", "config/env"),
            ("-write:4", "ahead"),
            ("-write:5", "current/new"),
            ("-write:6", "ci/github/new"),
            // A `+` rule covers only its own path.
            ("+write:5", ".github/workflows"),
        ];
        let in_lib = [("-write:5", "docs/api")];
        assert_eq!(
            placed_in(&rules).unwrap(),
            [pairs(&in_work), pairs(&in_lib), Vec::new(), Vec::new()]
        );
        // The kernel reaches the last of them, but can't follow it.
        let chain: Vec<_> = (0..=MOST_SYMLINKS)
            .map(|n| ("-write:4".to_owned(), format!("l{n}")))
            .collect();
        assert_eq!(placed_in(&["-write:l0"]).unwrap()[0], chain);
        // Into persisted state, which holds a rule as a share does.
        let placed = placed_in(&["-read:sessions/a"]).unwrap();
        assert_eq!(placed[0], pairs(&[("-read:5", "sessions/a")]));
        assert_eq!(placed[2], pairs(&[("-read:5", "a")]));
        fs::remove_dir_all(&root).unwrap();
    }

    // spec(PERMISSIONS): A `-` rule follows the symlinks in persisted state in the same way, both those that an earlier run left and those that come from the image.
    // spec(PERMISSIONS): So when an earlier run left `~/notes` as a symlink to `~/private` in a persisted home, `-read:~/notes/key` covers `~/private/key` too.
    #[test]
    fn a_run_s_rule_follows_the_symlinks_in_persisted_state() {
        let state = std::env::temp_dir().join(format!("ap-run-kept-{}", std::process::id()));
        let _ = fs::remove_dir_all(&state);
        fs::create_dir_all(&state).unwrap();
        let records = "SYMLINK \"notes\" \"private\"\nDIR \"docs\" 755\n\
             SYMLINK \"docs/api\" \"../work/api\"\nDIR \"docs/drafts\" 755\n\
             SYMLINK \"docs/drafts/out\" \"../../secret\"\n";
        fs::write(state.join("records"), records).unwrap();
        fs::create_dir_all(state.join("tree/docs/drafts")).unwrap();
        for link in ["notes", "docs/api", "docs/drafts/out"] {
            fs::write(state.join("tree").join(link), "").unwrap();
        }
        let symlinks = Symlinks::kept(&state).unwrap();
        fs::remove_dir_all(&state).unwrap();
        let mounts = [
            Mount {
                shows: Some(Shows::Kept(&symlinks)),
                ..mount("/home/agent", true)
            },
            mount("/home/agent/work", true),
        ];
        let rules = ["-read:~/notes/key", "-write:~/docs", "+write:~/docs/drafts"];
        let home = [
            ("-read:4", "notes/key"),
            ("-read:4", "private/key"),
            ("-write:3", "docs"),
            ("+write:4", "docs/drafts"),
        ];
        // The symlink that the `+write` rule covers adds nothing.
        assert_eq!(
            placed(&rules, &["/home/agent/work"], &mounts).unwrap(),
            [pairs(&home), pairs(&[("-write:3", "api")])]
        );
    }

    /// NFSv4 makes a `flock` a lock on the file's bytes, and refuses a shared
    /// one on a file that isn't open to read, or one held alone on a file that
    /// isn't open to write.
    #[test]
    fn each_file_that_a_run_locks_is_open_as_nfs_needs() {
        let root = std::env::temp_dir().join(format!("ap-run-locks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mode = |held: &File| {
            // SAFETY: the descriptor is open.
            let flags = unsafe { libc::fcntl(held.as_raw_fd(), libc::F_GETFL) };
            assert_ne!(flags, -1);
            flags & libc::O_ACCMODE
        };
        let mut wrong = Vec::new();
        let mut check = |what: &str, held: &File, path: &Path| {
            let other = File::options().read(true).write(true).open(path).unwrap();
            let shared = other.try_lock_shared().is_ok();
            other.unlock().unwrap();
            let taken = other.try_lock();
            assert!(
                matches!(taken, Err(std::fs::TryLockError::WouldBlock)),
                "{what}: {taken:?}"
            );
            let refused = if shared {
                libc::O_WRONLY
            } else {
                libc::O_RDONLY
            };
            if mode(held) == refused {
                wrong.push(format!("{what}, shared: {shared}"));
            }
        };

        let state = root.join("history");
        let lock = ap::store::state_lock(&state);
        let held = hold_state(&state, false).unwrap().unwrap();
        check("a history", &held, &lock);
        drop(held);
        let held = hold_state(&state, true).unwrap().unwrap();
        check("a history to resume", &held, &lock);
        held.lock_shared().unwrap();
        check("a resumed history", &held, &lock);

        let agents = ::store::Agents::new(&root);
        let agent = ::store::Agent {
            name: "notes".to_owned(),
            edition: ::store::DEFAULT_EDITION,
            directory: "/work/notes".to_owned(),
            directory_id: None,
            agentfile: "/work/notes/Agentfile".to_owned(),
            layers: Vec::new(),
            sealed: Vec::new(),
            kinds: Vec::new(),
            declared: Vec::new(),
        };
        agents.record(&agent, false).unwrap();
        let held = agents.hold_layers("notes", &[]).unwrap().unwrap();
        check("an agent", &held.layers, &root.join("agents/.notes.lock"));
        let image = ::store::sha256(b"image");
        let held = agents.hold_layers(&image, &[]).unwrap().unwrap();
        check("an image", &held.layers, &root.join("agents/.unrecorded"));

        let runs = ::store::Runs::new(&root);
        let run = runs.create("notes", 7).unwrap().name;
        let held = runs.lock(&run).unwrap();
        check("a record", &held, &root.join("runs").join(&run));
        // A guest that took over the run process could write to it.
        assert_eq!(mode(&held), libc::O_RDONLY);
        drop(held);

        fs::remove_dir_all(&root).unwrap();
        assert_eq!(wrong, Vec::<String>::new());
    }

    #[test]
    fn a_working_directory_is_looked_for_at_each_path_that_its_share_had() {
        let had = ["/home/agent/a", "/work", "/work", "/home/agent/b"].map(str::to_owned);
        let each = |directory, guest| at_each(directory, guest, &had);
        let share = Some("/home/agent/b");
        assert_eq!(
            each("/home/agent/b", share),
            ["/home/agent/b", "/home/agent/a", "/work"]
        );
        assert_eq!(
            each("/home/agent/b/in/it", share),
            ["/home/agent/b/in/it", "/home/agent/a/in/it", "/work/in/it"]
        );
        // A symlink can lead out of the share, and a run can have no share.
        assert_eq!(each("/home/agent/bin", share), ["/home/agent/bin"]);
        assert_eq!(each("/home/agent", None), ["/home/agent"]);
    }

    #[test]
    fn a_working_directory_resolves_through_the_symlinks_in_shares_and_the_image() {
        let root = std::env::temp_dir().join(format!("ap-run-resolves-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("repos/app")).unwrap();
        for (target, link) in [
            ("repos/app", "current"),
            ("/home/agent/work/current", "again"),
            ("/srv", "outside"),
        ] {
            std::os::unix::fs::symlink(target, root.join(link)).unwrap();
        }
        let work = File::open(&root).unwrap();
        let image = HashMap::from([
            ("/link", "/data"),
            ("/home/agent/app/current", "packages/web"),
            ("/home/agent/into", "work/current"),
            ("/srv/www", "/var/www"),
            // Where something is mounted, the guest sees none of these.
            ("/home/agent/work/repos", "hidden"),
            ("/tmp/link", "/hidden"),
        ]);
        let in_image = |at: &Path| image.get(at.to_str()?).map(PathBuf::from);
        let mounts = [
            // A symlink of the image's leads to where the guest mounts it.
            Mount {
                shows: Some(Shows::Host(&work)),
                ..mount("/link/moved", true)
            },
            Mount {
                shows: Some(Shows::Host(&work)),
                ..mount("/home/agent/work", true)
            },
        ];
        for (directory, real) in [
            ("/home/agent", "/home/agent"),
            ("/home/agent/work/repos/app", "/home/agent/work/repos/app"),
            ("/home/agent/work/current", "/home/agent/work/repos/app"),
            (
                "/home/agent/work/again/src",
                "/home/agent/work/repos/app/src",
            ),
            ("/home/agent/work/outside/www", "/var/www"),
            ("/home/agent/work/outside/ftp", "/srv/ftp"),
            (
                "/home/agent/app/current/src",
                "/home/agent/app/packages/web/src",
            ),
            ("/home/agent/into", "/home/agent/work/repos/app"),
            ("/link/moved", "/data/moved"),
            ("/link/moved/current", "/data/moved/repos/app"),
            ("/tmp/link", "/tmp/link"),
        ] {
            assert_eq!(resolves_to(directory, &mounts, in_image), real);
        }
        fs::remove_dir_all(&root).unwrap();
    }

    // spec(PERMISSIONS): A `-write` rule also covers what each symlink in a share beneath its path leads to, in the same way, and so on beneath that.
    // spec(PERMISSIONS): So if `docs/api` is a symlink to `../generated/api`, `-write:docs` covers `generated/api` too.
    // spec(PERMISSIONS): There, the rule is only as specific as its own path, or as what that path leads to, so a `+write` rule for a longer path wins.
    // spec(PERMISSIONS): `ap` doesn't look for symlinks in what such a `+write` rule covers, because the agent could have made them.
    #[test]
    fn a_run_s_write_rule_also_covers_what_the_symlinks_beneath_its_path_lead_to() {
        let root = std::env::temp_dir().join(format!("ap-run-beneath-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (work, lib) = (root.join("work"), root.join("lib"));
        for dir in [
            "docs/deep/er",
            "docs/drafts",
            "generated/api",
            "opened/api",
            "real/docs",
            "shadowed",
            "up",
        ] {
            fs::create_dir_all(work.join(dir)).unwrap();
        }
        fs::create_dir_all(lib.join("v2")).unwrap();
        for (target, link) in [
            // To a directory, and from beneath it into another share, whose
            // own symlink leads back.
            ("../generated/api", "docs/api"),
            ("../../../lib/v2", "generated/api/v2"),
            ("/home/agent/work/docs", "v2/back"),
            // Deeper down, by way of another symlink, to a missing file.
            ("../../../hop/file", "docs/deep/er/link"),
            ("real", "hop"),
            // To what the rule covers already, out of every share, and
            // around a loop.
            ("deep", "docs/inside"),
            ("/etc", "docs/system"),
            ("loop", "docs/loop"),
            // From and to what a longer `+write` rule opens.
            ("../../secret", "docs/drafts/out"),
            ("../opened/api", "docs/opened"),
            ("../../secret", "opened/api/out"),
            // Through a symlink there, on the way to somewhere else.
            ("../opened/api/on", "docs/chain"),
            ("../../beyond", "opened/api/on"),
            // Where the guest sees another mount.
            ("../secret", "shadowed/file"),
            // Beneath what the rule's own path leads to.
            ("real/docs", "alias"),
            ("../../secret", "real/docs/out"),
            // To a directory above the rule's path.
            ("..", "up/root"),
        ] {
            let share = match link.starts_with("v2/") {
                true => &lib,
                false => &work,
            };
            std::os::unix::fs::symlink(target, share.join(link)).unwrap();
        }
        let (work, lib) = (File::open(&work).unwrap(), File::open(&lib).unwrap());
        let mounts = [
            Mount {
                shows: Some(Shows::Host(&work)),
                ..mount("/home/agent/work", true)
            },
            Mount {
                shows: Some(Shows::Host(&lib)),
                ..mount("/home/agent/lib", true)
            },
            mount("/home/agent/work/shadowed/file", false),
        ];
        let placed_in = |rules: &[&str]| placed(rules, &["/home/agent/work"], &mounts).unwrap();
        // Each has the rank of the rule's own path.
        assert_eq!(
            placed_in(&["-write:docs", "+write:docs/drafts", "+write:opened/api"]),
            [
                pairs(&[
                    ("-write:4", "docs"),
                    ("-write:4", "generated/api"),
                    ("-write:4", "beyond"),
                    ("-write:4", "hop/file"),
                    ("-write:4", "real/file"),
                    ("+write:5", "docs/drafts"),
                    ("+write:5", "opened/api"),
                ]),
                pairs(&[("-write:4", "v2")]),
                Vec::new(),
            ]
        );
        // A `+` rule no longer than the rule's path opens nothing.
        let tied = placed_in(&["-write:docs/drafts", "+write:docs/drafts", "+write:docs"]);
        assert_eq!(
            tied[0],
            pairs(&[
                ("-write:5", "docs/drafts"),
                ("-write:5", "secret"),
                ("+write:5", "docs/drafts"),
                ("+write:4", "docs"),
            ])
        );
        let alias = [
            ("-write:4", "alias"),
            ("-write:5", "real/docs"),
            ("-write:5", "secret"),
        ];
        assert_eq!(placed_in(&["-write:alias"])[0], pairs(&alias));
        assert_eq!(
            placed_in(&["-write:shadowed"]),
            [
                pairs(&[("-write:4", "shadowed")]),
                Vec::new(),
                pairs(&[("-write:4", "")])
            ]
        );
        // All of the first share, and so what each symlink in it leads to.
        let up = placed_in(&["-write:up"]);
        assert_eq!(up[0], pairs(&[("-write:4", "up"), ("-write:4", "")]));
        assert_eq!(up[1], pairs(&[("-write:4", "v2")]));
        // The guest can't read a symlink that a `-read` rule covers, so it
        // can't follow one.
        assert_eq!(placed_in(&["-read:docs"])[0], pairs(&[("-read:4", "docs")]));
        fs::remove_dir_all(&root).unwrap();
    }

    // spec(PERMISSIONS): The run fails if `ap` can't list a directory that it looks for symlinks in, unless your user can't go through that directory either.
    #[test]
    fn a_run_fails_if_it_can_t_list_a_directory_beneath_a_write_rule_that_the_agent_can_enter() {
        let root = std::env::temp_dir().join(format!("ap-run-unlisted-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("docs/a")).unwrap();
        let share = File::open(&root).unwrap();
        let mounts = [Mount {
            shows: Some(Shows::Host(&share)),
            ..mount("/home/agent/work", true)
        }];
        let with_mode = |mode: u32| {
            let mode = fs::Permissions::from_mode(mode);
            fs::set_permissions(root.join("docs/a"), mode).unwrap();
            placed(&["-write:docs"], &["/home/agent/work"], &mounts)
        };
        let closed = with_mode(0o000);
        let entered = with_mode(0o311);
        with_mode(0o755).unwrap();
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(closed.unwrap(), [pairs(&[("-write:4", "docs")])]);
        let refused = io::Error::from_raw_os_error(libc::EACCES);
        assert_eq!(
            entered.unwrap_err(),
            [format!(
                "`PERMISSIONS -write:docs`: can't list `/home/agent/work/docs/a` to look for symlinks: {refused}"
            )]
        );
    }

    /// What serves a run's `ap exec`s, on a socket in `root`.
    fn serve_execs(root: &Path) -> Arc<runs::Execs> {
        // Bind through a short link in `/tmp`, because a socket's address
        // holds about 104 bytes, fewer than a long `TMPDIR` (such as `cargo
        // mutants`'s `target/mutants/tmp`) leaves.
        let _ = fs::remove_file(root.join("exec.sock"));
        let name = root.file_name().unwrap().to_str().unwrap();
        let link = PathBuf::from(format!("/tmp/{name}-sock"));
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(root, &link).unwrap();
        let listener = UnixListener::bind(link.join("exec.sock"));
        fs::remove_file(&link).unwrap();
        let (to_run, _) = UnixStream::pair().unwrap();
        runs::Execs::serve(
            listener.unwrap(),
            Arc::new(Mutex::new(to_run)),
            None,
            UnixStream::pair().unwrap().0,
            share_with_attach("helper", Os::Minimal, None),
            has_desktop("ap mcp", "helper", Os::Minimal),
        )
    }

    #[test]
    fn a_guest_that_asks_without_end_and_reads_no_answer_ends_its_run() {
        let root = std::env::temp_dir().join(format!("ap-run-unread-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let create = |name| File::create(root.join(name)).unwrap();
        let log = SessionLog {
            written: Mutex::new((
                runs::Log::new(create("log")).unwrap(),
                Transcript::default(),
                None,
            )),
            execs: serve_execs(&root),
        };
        let output = Leaving::new(create("output"));
        let client = Arc::new(AskingClient::new("helper-1", None, output));
        let (input, mut to_session) = io::pipe().unwrap();
        // The run process reads none of the session's messages, as it does
        // once its guest has left enough unread.
        let (keys, _unread) = UnixStream::pair().unwrap();
        let (to_run, mut run) = UnixStream::pair().unwrap();
        // A guard against a hang, far past the slowest run.
        run.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        pass_client(
            File::from(OwnedFd::from(input)),
            Vec::new(),
            (Arc::new(Mutex::new(keys)), Arc::new(Mutex::new(to_run))),
            Arc::new(log),
            Arc::clone(&client),
        );

        // The control API's server, with a session whose run is `()`.
        let mut server = control::Connection::new(None);
        let mut hear = |line: &str| {
            let message = acp::read(line.as_bytes());
            server.from_client(message, &control::LinkedFiles::new())
        };
        hear(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}"#);
        let mut effects = hear(
            r#"{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/","mcpServers":[],"_meta":{"ap/agent":"helper"}}}"#,
        );
        let Some(control::Effect::Start(id, start)) = effects.pop() else {
            panic!("the session doesn't start");
        };
        let started = control::Started {
            name: "helper-1".to_owned(),
            shares: Vec::new(),
            policy: Policy {
                default: agentfile::Sign::Deny,
                rules: Vec::new(),
            },
            credential: Credential::Unkept,
            run: (),
        };
        server.started(id, start, Ok(started));

        // The guest's questions, whose IDs are all as long as one can be here.
        // The client answers none, so the server answers each past the 16th.
        let mut asked = 0;
        let mut ask = |to_session: &mut io::PipeWriter| {
            asked += 1;
            let id = format!("{asked}{}", "x".repeat(4_000_000));
            let question = format!(
                r#"{{"jsonrpc":"2.0","id":"{id}","method":"session/request_permission","params":{{"sessionId":"s","toolCall":{{"toolCallId":"c"}},"options":[]}}}}"#
            );
            let mut answers = 0;
            for effect in server.from_run("helper-1", question.as_bytes()) {
                if let control::Effect::Send(_, answer) = effect {
                    runs::send_acp(to_session, answer.as_bytes()).unwrap();
                    answers += 1;
                }
            }
            answers
        };
        for _ in 0..16 {
            assert_eq!(ask(&mut to_session), 0);
        }
        // Four such answers can wait. The answer to a call takes the same
        // way, after them, so what comes first says that nothing stopped.
        for _ in 0..4 {
            assert_eq!(ask(&mut to_session), 1);
        }
        runs::send_answer(&mut to_session, 1, b"").unwrap();
        let next = |run: &mut UnixStream| match FromClient::read(run) {
            Some(FromClient::Answer(id, _)) => format!("answer {id}"),
            Some(FromClient::Stop) => "stop".to_owned(),
            Some(FromClient::Acp(_)) => "a message".to_owned(),
            None => "nothing".to_owned(),
        };
        assert_eq!(next(&mut run), "answer 1");
        assert!(!client.left_unread.load(Ordering::SeqCst));
        // One more stops the run, once, and each one after it goes nowhere.
        for _ in 0..8 {
            assert_eq!(ask(&mut to_session), 1);
        }
        runs::send_answer(&mut to_session, 2, b"").unwrap();
        assert_eq!(next(&mut run), "stop");
        assert_eq!(next(&mut run), "answer 2");
        assert!(client.left_unread.load(Ordering::SeqCst));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_run_process_that_passes_on_more_calls_than_a_guest_can_make_is_an_error() {
        let root = std::env::temp_dir().join(format!("ap-run-calls-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let (mut host_end, mut run_end) = UnixStream::pair().unwrap();
        // The chain takes none of them, as when your host is slow to list
        // your agents.
        let queue = Arc::new(Queue::default());
        for id in 1..=calls::MAX_QUEUED as u32 {
            assert!(queue.push(id, Some(Call::List)));
        }
        let mut calls = Calls {
            first: None,
            chain: Some((queue, thread::spawn(|| {}))),
        };
        runs::send_to_exec(&mut run_end, &FromRun::Call(0, Some(Call::List))).unwrap();
        runs::send_to_exec(&mut run_end, &FromRun::End(End::Exited(0))).unwrap();
        let execs = serve_execs(&root);
        let mut log = runs::Log::new(File::create(root.join("run.log")).unwrap()).unwrap();
        let transcript = SessionTranscript::new(
            "helper-1".to_owned(),
            ("helper".to_owned(), Credential::Unkept),
            Vec::new(),
            File::create(root.join("transcript")).unwrap(),
            || {},
        );
        let mut turns: Turns<Sent> = Turns::File(transcript, None);
        let error = relay(
            &mut host_end,
            &execs,
            &mut log,
            None,
            &mut turns,
            &mut calls,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "a message from the run is malformed");
        calls.end();
        fs::remove_dir_all(&root).unwrap();
    }

    // spec(MODEL): When the harness reports another model than the lockfile holds, the run goes on.
    // spec(MODEL): When `ap` can't read the lockfile or write the line, it says so on standard error, and the run goes on.
    // spec(MODEL): `ap` neither records nor compares any other report, and says so on standard error.
    // spec(MODEL): An interactive or a headless `ap run` neither records nor compares a model.
    // spec(MODEL): When the lockfile has no `MODEL` line, the `ap` that started the session adds one to `Agentfile.lock` in the directory that the agent was built from (see [Build](#build)), and says so in one line on standard error.
    #[test]
    fn relay_handles_session_model_reports_and_continues_and_ignores_non_session_reports() {
        let root = std::env::temp_dir().join(format!("ap-run-model-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(&root).unwrap();
        let lockfile = root.join("Agentfile.lock");
        let sha = "a".repeat(64);
        let base = format!("LOCK 1\nHARNESS claude 2.1.3 x86_64 {sha} arm64 {sha}\n");
        let acp_msg = br#"{"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn"}}"#.to_vec();

        let run_relay =
            |args: &Args, lock_dir: &Path, frames: &[FromRun]| -> (End, Vec<String>, Vec<u8>) {
                let (mut host_end, mut run_end) = UnixStream::pair().unwrap();
                for frame in frames {
                    runs::send_to_exec(&mut run_end, frame).unwrap();
                }
                drop(run_end);
                let execs = serve_execs(&root);
                let log_file = File::options()
                    .create(true)
                    .truncate(true)
                    .write(true)
                    .open(root.join("run.log"))
                    .unwrap();
                let mut run_log = runs::Log::new(log_file).unwrap();
                let sent = Sent::default();
                let client = AskingClient::new("helper-1", None, sent.clone());
                let recorder = session_model_recorder(
                    args,
                    "helper-1",
                    ModelLock {
                        directory: lock_dir.to_path_buf(),
                        directory_id: Some(
                            ap::paths::directory_id(&File::open(lock_dir).unwrap()).unwrap(),
                        ),
                        harness: Harness::Claude,
                        configured: Some("opus".to_owned()),
                    },
                );
                let transcript = File::create(root.join("transcript")).unwrap();
                let mut turns = match recorder {
                    Some(models) => {
                        let log = SessionLog {
                            written: Mutex::new((run_log.clone(), Transcript::default(), None)),
                            execs: Arc::clone(&execs),
                        };
                        Turns::Session(Arc::new(log), Arc::new(client), models)
                    }
                    None => Turns::File(
                        SessionTranscript::new(
                            "helper-1".to_owned(),
                            ("helper".to_owned(), Credential::Unkept),
                            Vec::new(),
                            transcript,
                            || {},
                        ),
                        Some(Box::new(|| {})),
                    ),
                };
                let mut calls = Calls {
                    first: None,
                    chain: None,
                };
                let mut model_lines = Vec::new();
                let end = relay(
                    &mut host_end,
                    &execs,
                    &mut run_log,
                    None,
                    &mut turns,
                    &mut calls,
                    |line| model_lines.push(line.to_owned()),
                )
                .unwrap();
                (end, model_lines, sent.take_bytes())
            };

        let non_session_args = parse(&[OsString::from("helper")]).unwrap();
        let session_args = parse_session(&[
            OsString::from("helper"),
            OsString::from(""),
            OsString::from(ap::session::UNSHARED),
            OsString::from(ap::session::NO_CHAIN),
        ])
        .unwrap();

        // Non-session `ap run` ignores FromRun::Model completely.
        fs::write(&lockfile, &base).unwrap();
        let (end, lines, _) = run_relay(
            &non_session_args,
            &root,
            &[
                FromRun::Model(b"claude-opus-5-5".to_vec()),
                FromRun::End(End::Exited(0)),
            ],
        );
        assert_eq!(end, End::Exited(0));
        assert!(lines.is_empty(), "{lines:?}");
        assert_eq!(fs::read_to_string(&lockfile).unwrap(), base);

        // Its harness's turns go to its transcript, under the run's name, and
        // nowhere else.
        let prompt = br#"{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"s","prompt":[{"type":"text","text":"hi"}]}}"#;
        let (end, _, forwarded) = run_relay(
            &non_session_args,
            &root,
            &[
                FromRun::Acp(prompt.to_vec()),
                FromRun::Acp(acp_msg.clone()),
                FromRun::End(End::Exited(0)),
            ],
        );
        assert_eq!(end, End::Exited(0));
        assert!(forwarded.is_empty(), "{forwarded:?}");
        let transcript = fs::read_to_string(root.join("transcript")).unwrap();
        let lines: Vec<&str> = transcript.lines().collect();
        assert_eq!(lines.len(), 2, "{transcript}");
        assert!(
            lines[0].contains(r#""sessionId":"helper-1""#),
            "{transcript}"
        );
        assert!(
            lines[1].contains(r#""stopReason":"end_turn""#),
            "{transcript}"
        );

        // Session: records model, forwards subsequent ACP, and exits 0.
        let (end, lines, forwarded) = run_relay(
            &session_args,
            &root,
            &[
                FromRun::Model(b"claude-opus-5-5".to_vec()),
                FromRun::Model(b"claude-haiku-5-5".to_vec()),
                FromRun::Acp(acp_msg.clone()),
                FromRun::End(End::Exited(0)),
            ],
        );
        assert_eq!(end, End::Exited(0));
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("claude-opus-5-5"));
        assert_eq!(
            fs::read_to_string(&lockfile).unwrap(),
            format!("{base}MODEL opus claude-opus-5-5\n")
        );
        let mut cursor = forwarded.as_slice();
        assert_eq!(
            runs::read_from_run(&mut cursor).unwrap(),
            Some(FromRun::Acp(acp_msg.clone()))
        );

        // Differing model: run still delivers ACP and exits 0.
        let (end, lines, forwarded) = run_relay(
            &session_args,
            &root,
            &[
                FromRun::Model(b"claude-opus-5-6".to_vec()),
                FromRun::Acp(acp_msg.clone()),
                FromRun::End(End::Exited(0)),
            ],
        );
        assert_eq!(end, End::Exited(0));
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("helper-1")
                && lines[0].contains("claude-opus-5-5")
                && lines[0].contains("claude-opus-5-6")
                && lines[0].contains("ap update"),
            "{lines:?}"
        );
        let mut cursor = forwarded.as_slice();
        assert_eq!(
            runs::read_from_run(&mut cursor).unwrap(),
            Some(FromRun::Acp(acp_msg.clone()))
        );

        // Invalid model report: says so on stderr, run goes on.
        let (end, lines, forwarded) = run_relay(
            &session_args,
            &root,
            &[
                FromRun::Model(b"bad\nmodel".to_vec()),
                FromRun::Acp(acp_msg.clone()),
                FromRun::End(End::Exited(0)),
            ],
        );
        assert_eq!(end, End::Exited(0));
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains(r"bad\u{a}model"), "{lines:?}");
        let mut cursor = forwarded.as_slice();
        assert_eq!(
            runs::read_from_run(&mut cursor).unwrap(),
            Some(FromRun::Acp(acp_msg.clone()))
        );

        // Unreadable/malformed lockfile: says so on stderr, run goes on.
        fs::write(&lockfile, "corrupt\n").unwrap();
        let (end, lines, forwarded) = run_relay(
            &session_args,
            &root,
            &[
                FromRun::Model(b"claude-opus-5-5".to_vec()),
                FromRun::Acp(acp_msg.clone()),
                FromRun::End(End::Exited(0)),
            ],
        );
        assert_eq!(end, End::Exited(0));
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("Agentfile.lock"), "{lines:?}");
        let mut cursor = forwarded.as_slice();
        assert_eq!(
            runs::read_from_run(&mut cursor).unwrap(),
            Some(FromRun::Acp(acp_msg))
        );

        // A called run is parsed as a session with a non-empty chain, gets its
        // own `ModelRecorder`, records to the called agent's lockfile, and
        // emits its stderr notice on the stderr inherited from the first run's `ap`.
        let called = parse_session(&[
            OsString::from("helper"),
            OsString::from(""),
            OsString::from(ap::session::UNSHARED),
            OsString::from("ab12cd34"),
        ])
        .unwrap();
        assert!(called.session);
        assert_eq!(called.chain, ["ab12cd34"]);
        let called_dir = root.join("called-agent");
        fs::create_dir_all(&called_dir).unwrap();
        let called_lock = called_dir.join("Agentfile.lock");
        fs::write(&called_lock, &base).unwrap();
        let (end, lines, _) = run_relay(
            &called,
            &called_dir,
            &[
                FromRun::Model(b"claude-opus-5-5".to_vec()),
                FromRun::End(End::Exited(0)),
            ],
        );
        assert_eq!(end, End::Exited(0));
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("claude-opus-5-5"), "{lines:?}");
        assert_eq!(
            fs::read_to_string(&called_lock).unwrap(),
            format!("{base}MODEL opus claude-opus-5-5\n")
        );

        fs::remove_dir_all(&root).unwrap();
    }

    // spec(MODEL): A recorded model changes nothing that a run passes to the harness.
    #[test]
    fn recorded_model_changes_nothing_passed_to_the_harness() {
        let settings = Settings {
            agent: agentfile::Agent {
                harness: Harness::Claude,
                version: "2.1.319".to_owned(),
            },
            os: Os::Minimal,
            model: Some("opus".to_owned()),
            effort: None,
            mode: agentfile::Mode::Auto,
            compression: agentfile::Compression::default(),
        };
        let argv = harness_argv(
            (&settings, None, false),
            "2.1.319",
            Taking::Session,
            (false, &[]),
            std::iter::empty(),
            None,
        );
        assert!(
            argv.windows(2).any(|w| w == ["--model", "opus"]),
            "{argv:?}"
        );
        assert!(
            !argv.iter().any(|arg| arg.contains("claude-opus-5-5")),
            "{argv:?}"
        );
    }

    #[test]
    fn a_run_given_up_on_records_the_status_it_exits_with_unless_it_panics() {
        let recorded = |gives_up: fn()| {
            let (recorded, record) = io::pipe().unwrap();
            let record = File::from(OwnedFd::from(record));
            let _ = std::panic::catch_unwind(|| {
                let _recorded = RecordedExit {
                    record: &record,
                    status: runs::FAILED_STATUS,
                };
                gives_up();
            });
            drop(record);
            io::read_to_string(recorded).unwrap()
        };
        assert_eq!(recorded(|| ()), "EXITED 125\n");
        assert_eq!(recorded(|| panic!("a bug")), "");
    }

    #[test]
    fn a_placeholder_is_32_random_hex_characters() {
        let first = random_placeholder().unwrap();
        let second = random_placeholder().unwrap();
        for placeholder in [&first, &second] {
            assert_eq!(placeholder.len(), 32);
            assert!(
                placeholder
                    .iter()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
                "{placeholder:?}"
            );
        }
        assert_ne!(first, second);
    }

    #[test]
    fn antigravity_argv_places_resume_before_prompt_flag() {
        let settings = Settings {
            agent: agentfile::Agent {
                harness: Harness::Antigravity,
                version: "1.5.30".to_owned(),
            },
            os: Os::Minimal,
            model: None,
            effort: None,
            mode: agentfile::Mode::Auto,
            compression: agentfile::Compression::default(),
        };
        let call = |taking, auth, resumed| {
            harness_argv(
                (&settings, auth, false),
                "1.5.30",
                taking,
                (false, &[]),
                std::iter::empty(),
                resumed,
            )
        };
        assert_eq!(
            call(Taking::Interactive, None, None),
            [
                "/usr/local/bin/agy",
                "--mode",
                "auto",
                "--settings",
                "/etc/antigravity-settings.json",
                "--",
            ]
        );
        assert_eq!(
            call(Taking::Interactive, None, Some("id")),
            [
                "/usr/local/bin/agy",
                "--mode",
                "auto",
                "--settings",
                "/etc/antigravity-settings.json",
                "--resume",
                "id",
                "--",
            ]
        );
        assert_eq!(
            call(Taking::Headless, None, None),
            [
                "/usr/local/bin/agy",
                "--mode",
                "auto",
                "--settings",
                "/etc/antigravity-settings.json",
                "-p",
            ]
        );
        assert_eq!(
            call(Taking::Headless, Some(Auth::Key), Some("id")),
            [
                "/usr/local/bin/agy",
                "--mode",
                "accept-edits",
                "--sandbox",
                "--settings",
                "/etc/antigravity-settings.json",
                "--resume",
                "id",
                "-p",
            ]
        );
        assert_eq!(
            call(Taking::Session, None, None),
            ["/usr/local/bin/agy", "acp"]
        );
    }

    // spec(Run under OpenCode): **Starting OpenCode.** An interactive run starts `opencode --standalone`, and a headless run starts `opencode run --standalone`, with its standard input closed, so each run has a private OpenCode server, which ends with the run.
    // spec(Run under OpenCode): A session starts `opencode acp` (see [ap acp under OpenCode](#ap-acp-under-opencode)).
    #[test]
    fn opencode_starts_standalone_and_only_a_headless_prompt_follows_its_arguments() {
        let source = "AGENT opencode:2.5.1\nMODEL anthropic/claude-haiku-5-5\nEFFORT low\n";
        let instructions = agentfile::parse(source).unwrap();
        let settings = Settings::read(&instructions).unwrap();
        let shares = [("/home/agent/project", true)];
        for (taking, expected) in [
            (
                Taking::Interactive,
                &["/usr/local/bin/opencode", "--standalone"][..],
            ),
            (
                Taking::Headless,
                &[
                    "/usr/local/bin/opencode",
                    "run",
                    "--standalone",
                    "--model",
                    "anthropic/claude-haiku-5-5#low",
                    "--",
                ],
            ),
            (Taking::Session, &["/usr/local/bin/opencode", "acp"]),
        ] {
            let argv = harness_argv(
                (&settings, None, false),
                "2.5.1",
                taking,
                (false, &[]),
                shares,
                None,
            );
            assert_eq!(argv, expected, "{taking:?}");
        }
    }

    // spec(ap acp under Antigravity): For Antigravity, `ap acp` runs `agy acp`, which speaks ACP itself.
    #[test]
    fn antigravity_session_argv_passes_full_flag_and_workspace_without_cli_model_or_mode() {
        let shares = [
            ("/home/agent/project", true),
            ("/srv/extra/file.txt", false),
        ];
        for (mode, expected) in [
            (
                agentfile::Mode::Full,
                vec![
                    "/usr/local/bin/agy",
                    "acp",
                    "--dangerously-skip-permissions",
                    "--add-dir",
                    "/home/agent/project",
                    "--add-dir",
                    "/srv/extra",
                ],
            ),
            (
                agentfile::Mode::Read,
                vec![
                    "/usr/local/bin/agy",
                    "acp",
                    "--add-dir",
                    "/home/agent/project",
                    "--add-dir",
                    "/srv/extra",
                ],
            ),
            (
                agentfile::Mode::Edit,
                vec![
                    "/usr/local/bin/agy",
                    "acp",
                    "--add-dir",
                    "/home/agent/project",
                    "--add-dir",
                    "/srv/extra",
                ],
            ),
        ] {
            let settings = Settings {
                agent: agentfile::Agent {
                    harness: Harness::Antigravity,
                    version: "1.5.30".to_owned(),
                },
                os: Os::Minimal,
                model: Some("gemini-3.8-flash".to_owned()),
                effort: Some(agentfile::Effort::Low),
                mode,
                compression: agentfile::Compression::default(),
            };
            let argv = harness_argv(
                (&settings, Some(Auth::Key), false),
                "1.5.30",
                Taking::Session,
                (false, &[]),
                shares,
                None,
            );
            assert_eq!(argv, expected, "{mode:?}");
        }
    }

    #[test]
    fn check_permissions_warns_on_parent_covering_only_unwritable_shares() {
        let dir = std::env::temp_dir().join(format!("ap-run-perm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("ro-a")).unwrap();
        fs::create_dir_all(dir.join("rw-b")).unwrap();
        fs::write(dir.join("Agentfile"), "AGENT claude\n").unwrap();

        let parse_rules = |text: &str| {
            let instructions = agentfile::parse(text).unwrap();
            Files::read(&instructions).unwrap().permissions
        };

        // Parent `/srv` covers only an `ro` share -> warns.
        let rules = parse_rules("AGENT claude\nPERMISSIONS +write:/srv\n");
        let ro_only = [ShareTarget {
            path: "/srv/ro-a",
            directory: true,
            mode: ShareMode::ReadOnly,
            host: &dir.join("ro-a"),
        }];
        let warnings = check_permissions(&rules, "/home/agent", &ro_only, &[]).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].message.contains("+write:/srv"), "{warnings:?}");

        // Parent `/srv` covers an `ro` share and a writable `rw` share -> no warning.
        let mixed = [
            ShareTarget {
                path: "/srv/ro-a",
                directory: true,
                mode: ShareMode::ReadOnly,
                host: &dir.join("ro-a"),
            },
            ShareTarget {
                path: "/srv/rw-b",
                directory: true,
                mode: ShareMode::ReadWrite,
                host: &dir.join("rw-b"),
            },
        ];
        let warnings = check_permissions(&rules, "/home/agent", &mixed, &[]).unwrap();
        assert_eq!(warnings, [], "{warnings:?}");

        // Parent `/srv` covers an `ro` share and a protected `rw` file share (`Agentfile`) -> warns.
        let all_protected = [
            ShareTarget {
                path: "/srv/ro-a",
                directory: true,
                mode: ShareMode::ReadOnly,
                host: &dir.join("ro-a"),
            },
            ShareTarget {
                path: "/srv/af",
                directory: false,
                mode: ShareMode::ReadWrite,
                host: &dir.join("Agentfile"),
            },
        ];
        let warnings = check_permissions(&rules, "/home/agent", &all_protected, &[]).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].message.contains("+write:/srv"), "{warnings:?}");

        fs::remove_dir_all(&dir).unwrap();
    }
}
