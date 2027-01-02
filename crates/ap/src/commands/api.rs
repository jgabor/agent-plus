//! `ap api`, from SPEC.md's `ap api` section. It serves the control API with
//! [`control::serve`] to each client that connects to its socket,
//! `ap-api.sock` in the runtime directory, on a thread of its own. Each
//! session is a run that [`ap::session::start`] starts, as a child of
//! `ap api`.
//!
//! `ap api` holds a POSIX record lock on `ap-api.lock`, beside the socket,
//! for as long as it runs. The lock ends with its process, and no process
//! that it starts inherits it. Only the `ap api` that holds it replaces the
//! socket, and a second one learns the first one's process ID from the
//! lock, and fails.
//!
//! A signal that ends `ap api` ends each connection both ways, as a client
//! that hangs up does, so each connection stops its sessions' runs, and a
//! client that stopped reading holds nothing up. `ap api` removes its socket
//! at once, and once each run has ended, it ends as the signal would have
//! ended it. It takes no other signal, so a second one changes nothing.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, DirBuilder, File};
use std::io::{self, PipeWriter, Write};
use std::mem::MaybeUninit;
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use acp::{AgentInfo, Error, RunInfo};
use agentfile::Settings;
use ap::output;
use ap::runs;
use ap::session::Session;
use control::{Host, Start, Started};

use super::ps;
use super::run::{end_by, taken_signals};

/// `ap api`'s socket, in the runtime directory. No run's name has a `-`, so
/// no run's socket has this name.
const SOCKET: &str = "ap-api.sock";
/// The file whose lock the running `ap api` holds.
const LOCK: &str = "ap-api.lock";

/// Reads `ap api`'s arguments, of which there are none.
pub fn parse(args: &[OsString]) -> Option<()> {
    args.is_empty().then_some(())
}

/// Serves the control API until a signal ends `ap api`, and returns the
/// status to exit with if it can't.
pub fn run() -> u8 {
    // Every thread that `ap api` starts has the signals blocked, so the one
    // that takes them gets each, even one that comes while `ap api` starts.
    // Each session's process inherits the block, so a Ctrl-C at your
    // terminal, which goes to each process of the job, ends a session only
    // through `ap api`.
    // SAFETY: the set is valid, and the old mask isn't asked for.
    unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &taken_signals(), std::ptr::null_mut()) };
    match serve() {
        Ok(signal) => {
            end_by(signal);
            // Reached only if the signal didn't end `ap api`.
            runs::FAILED_STATUS
        }
        Err(error) => {
            output::eprintln(format_args!("ap: {error}"));
            runs::FAILED_STATUS
        }
    }
}

/// Serves each client that connects, until a signal ends `ap api`, and
/// returns that signal once each session's run has ended.
fn serve() -> Result<libc::c_int, String> {
    let host = Api::new()?;
    let dir = &runs::runtime_dir(std::env::var_os("XDG_RUNTIME_DIR").as_deref(), &host.root);
    (DirBuilder::new().recursive(true).mode(0o700))
        .create(dir)
        .map_err(at(dir))?;
    let opened = File::open(dir).map_err(at(dir))?;
    let lock_path = dir.join(LOCK);
    // Its lock is held until `ap api` ends, and nothing is written to it.
    let lock_file = (File::options().read(true).write(true).create(true))
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .map_err(at(&lock_path))?;
    if let Some(first) = hold(&lock_file).map_err(at(&lock_path))? {
        return Err(format!("another ap api is running, as process {first}"));
    }
    // A socket here now is left from an `ap api` that crashed.
    let socket = dir.join(SOCKET);
    if let Err(error) = fs::remove_file(&socket)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(at(&socket)(error));
    }
    let short = runs::short_path(&opened, SOCKET).map_err(at(&socket))?;
    let listener = Arc::new(bind(&short).map_err(at(&socket))?);
    if let Err(error) = output::write(format!("{}\n", socket.display())) {
        let _ = fs::remove_file(&socket);
        return Err(error);
    }

    let serving = Arc::new(Mutex::new(Serving::default()));
    let (signals, stopped) = (serving.clone(), listener.clone());
    thread::spawn(move || take_signals(&signals, &stopped));
    thread::scope(|scope| {
        loop {
            // Once the signal came, an accept that fails, for whatever reason,
            // is the last.
            let accepted = runs::accept_next(
                || match listener.accept() {
                    Err(_) if lock(&serving).ended_by.is_some() => Ok(None),
                    accepted => accepted.map(Some),
                },
                runs::pause_accepting,
            );
            let mut held = lock(&serving);
            let Some((stream, _)) = accepted.filter(|_| held.ended_by.is_none()) else {
                break;
            };
            // A connection that a signal couldn't end isn't served.
            let Ok(copy) = stream.try_clone() else {
                continue;
            };
            let number = held.next;
            held.next += 1;
            held.streams.insert(number, copy);
            drop(held);
            let (host, serving) = (&host, &serving);
            scope.spawn(move || {
                control::serve(host, None, &stream, &stream);
                lock(serving).streams.remove(&number);
            });
        }
        // Nothing connects while the sessions' runs end.
        drop(listener);
        let _ = fs::remove_file(&socket);
    });
    let signal = lock(&serving).ended_by;
    Ok(signal.expect("only a signal ends the loop"))
}

/// An error about `path`, which names it.
fn at(path: &Path) -> impl Fn(io::Error) -> String + '_ {
    move |error| format!("{}: {error}", path.display())
}

/// Locks `file` for writing, for as long as this process runs, or gives the
/// ID of the process that holds its lock.
fn hold(file: &File) -> io::Result<Option<libc::pid_t>> {
    loop {
        // SAFETY: a `flock` is plain integers, for which zeros are valid.
        let mut lock: libc::flock = unsafe { MaybeUninit::zeroed().assume_init() };
        // From the start, with a length of 0, is the whole file.
        lock.l_type = libc::F_WRLCK as libc::c_short;
        lock.l_whence = libc::SEEK_SET as libc::c_short;
        // SAFETY: `lock` is valid for the whole call.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &raw const lock) } == 0 {
            return Ok(None);
        }
        let error = io::Error::last_os_error();
        if !matches!(error.raw_os_error(), Some(libc::EACCES | libc::EAGAIN)) {
            return Err(error);
        }
        // SAFETY: as above, and `F_GETLK` writes only `lock`.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &raw mut lock) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // The process that held it may have ended in between.
        if lock.l_type != libc::F_UNLCK as libc::c_short {
            return Ok(Some(lock.l_pid));
        }
    }
}

/// Binds a socket at `path` that only you can read and write. It takes its
/// mode as it is made, so it is never wider.
fn bind(path: &Path) -> io::Result<UnixListener> {
    // No other thread runs yet, to make a file while the umask is this one.
    // SAFETY: `umask` takes and returns a plain integer.
    let umask = unsafe { libc::umask(0o177) };
    let bound = UnixListener::bind(path);
    // SAFETY: as above.
    unsafe { libc::umask(umask) };
    bound
}

/// The connections that `ap api` serves, so that a signal can end them.
#[derive(Default)]
struct Serving {
    /// A copy of each connection's stream, by its number, until it ends.
    streams: BTreeMap<u64, UnixStream>,
    next: u64,
    /// The signal that ends `ap api`, once one came. No connection starts
    /// after it.
    ended_by: Option<libc::c_int>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Takes the signals of [`taken_signals`], which are blocked already, until
/// one that ends `ap api`. It ends each connection both ways, and shuts down
/// `listener`, so that the loop that takes connections sees it, and stops.
/// Each signal after it stays blocked, and changes nothing.
fn take_signals(serving: &Mutex<Serving>, listener: &UnixListener) {
    let set = taken_signals();
    let signal = loop {
        let mut signal = 0;
        // SAFETY: both pointers are valid for the whole call.
        if unsafe { libc::sigwait(&set, &mut signal) } != 0 {
            return;
        }
        if signal != libc::SIGWINCH {
            break signal;
        }
    };
    let mut held = lock(serving);
    held.ended_by = Some(signal);
    for stream in held.streams.values() {
        let _ = stream.shutdown(Shutdown::Both);
    }
    drop(held);
    // Linux then fails an accept that waits. This needs no descriptor, which
    // a connection would, and none may be free.
    // SAFETY: this takes no pointer, and the socket is open.
    unsafe { libc::shutdown(listener.as_raw_fd(), libc::SHUT_RDWR) };
}

/// What the control API needs of your host: the store at `root`, and where
/// its warnings and its sessions' processes write to standard error, if that
/// isn't this process's own.
pub(super) struct Api {
    pub(super) root: PathBuf,
    pub(super) stderr: Option<PipeWriter>,
}

impl Api {
    /// The store, where your environment puts it.
    pub(super) fn new() -> Result<Api, String> {
        let home = std::env::var_os("HOME");
        let root = ap::store::default_root(
            std::env::var_os("XDG_DATA_HOME").as_deref(),
            home.as_deref(),
        )
        .ok_or("HOME isn't an absolute path, so there's no place for the store")?;
        Ok(Api { root, stderr: None })
    }
}

impl Host for Api {
    type Run = Session;

    fn agents(&self) -> Vec<AgentInfo> {
        let listed = match ap::store::list_agents(&self.root) {
            Ok(listed) => listed,
            Err(error) => {
                self.warn(&format!("can't list the agents: {error}"));
                return Vec::new();
            }
        };
        for warning in listed.warnings {
            self.warn(&warning);
        }
        listed
            .agents
            .iter()
            .filter_map(|entry| {
                let settings = match Settings::read(&entry.instructions) {
                    Ok(settings) => settings,
                    Err(errors) => {
                        let reason = errors
                            .into_iter()
                            .map(|error| error.message)
                            .collect::<Vec<_>>()
                            .join("; ");
                        self.warn(&ap::store::warning(format!(
                            "agent {}: {reason}",
                            entry.agent.name
                        )));
                        return None;
                    }
                };
                Some(AgentInfo {
                    name: entry.agent.name.clone(),
                    harness: settings.agent.harness.name().to_owned(),
                })
            })
            .collect()
    }

    fn runs(&self) -> Vec<RunInfo> {
        let mut active = ps::active(&self.root).unwrap_or_else(|error| {
            self.warn(&format!("can't list the runs: {error}"));
            Vec::new()
        });
        active.sort_by(ps::newest_first);
        (active.into_iter())
            .map(|run| RunInfo {
                started: ps::utc(run.started),
                run: run.name,
                agent: run.agent,
                caller: run.chain.last().cloned(),
            })
            .collect()
    }

    fn start(&self, start: &Start) -> Result<Started<Session>, Error> {
        let mut command = Command::new("/proc/self/exe");
        if let Some(stderr) = &self.stderr {
            command.stderr(stderr.try_clone().map_err(|error| Error {
                code: Error::INTERNAL,
                message: format!("can't start the session's run: {error}"),
                data: None,
            })?);
        }
        ap::session::start(command, start)
    }

    fn warn(&self, warning: &str) {
        match &self.stderr {
            // As with standard error, a write that fails changes nothing.
            Some(stderr) => {
                let mut stderr: &PipeWriter = stderr;
                let _ = stderr.write_all(format!("ap: {warning}\n").as_bytes());
            }
            None => output::eprintln(format_args!("ap: {warning}")),
        }
    }
}
