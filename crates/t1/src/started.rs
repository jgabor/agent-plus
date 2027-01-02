//! A guard for a process a test starts, so a failed test leaves no `ap run`
//! or VM behind.

#[cfg(target_os = "linux")]
use std::fs;
use std::io;
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

/// How long a process has to exit after `SIGTERM` before it gets `SIGKILL`.
/// `timeout -k 10` sends its command `SIGKILL` 10 seconds after passing
/// `SIGTERM` on, and exits soon after.
const GRACE: Duration = Duration::from_secs(15);

/// How long [`wait_until`] waits: a guard against a hang, far past the
/// slowest wait seen.
const HANGS_AFTER: Duration = Duration::from_secs(180);

/// A process a test started, stopped and reaped when it's dropped.
///
/// The guard sends `SIGTERM` and `SIGCONT`, not `SIGKILL`, because `timeout`
/// passes `SIGTERM` on to its command but can't pass on `SIGKILL`. It then waits
/// for the process to exit, so an `ap run` under `timeout` has exited by
/// the time the guard is gone. A process that hasn't exited within
/// [`GRACE`] gets `SIGKILL`.
pub struct Started(pub Child);

impl Drop for Started {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            // The process is unreaped until the wait below, so its id is
            // still its own. `SIGCONT` lets a process a test stopped act on
            // `SIGTERM`, as `timeout` does for its command.
            let _ = guest::linux::terminate(self.0.id());
            let _ = Command::new("kill")
                .args(["-CONT", &self.0.id().to_string()])
                .status();
            let deadline = Instant::now() + GRACE;
            while let Ok(None) = self.0.try_wait() {
                if Instant::now() >= deadline {
                    break;
                }
                #[expect(
                    clippy::disallowed_methods,
                    reason = "polls for the condition it waits for"
                )]
                thread::sleep(Duration::from_millis(10));
            }
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A process that a check stopped, as `SIGSTOP` stops it, until this drops,
/// so that a failed check leaves no run behind.
pub struct Stop(u32);

impl Stop {
    /// Stops process `pid`, and returns once every thread of it is stopped.
    pub fn new(pid: u32) -> Stop {
        send(pid, libc::SIGSTOP).unwrap();
        let stop = Stop(pid);
        wait_stopped_or_ended(pid);
        stop
    }
}

impl Drop for Stop {
    fn drop(&mut self) {
        // It fails once the process has ended.
        let _ = send(self.0, libc::SIGCONT);
    }
}

/// Sends `signal` to process `pid`.
fn send(pid: u32, signal: libc::c_int) -> io::Result<()> {
    let pid = libc::pid_t::try_from(pid).unwrap();
    // SAFETY: `kill` takes any ID and signal, and says if it failed.
    match unsafe { libc::kill(pid, signal) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Waits until every thread of process `pid` has stopped or ended.
pub fn wait_stopped_or_ended(pid: u32) {
    wait_until(
        || stopped(pid),
        &format!("process {pid} didn't stop or end"),
    );
}

/// Waits until `met` holds, or fails with `failure`.
pub fn wait_until(met: impl Fn() -> bool, failure: &str) {
    let deadline = Instant::now() + HANGS_AFTER;
    while !met() {
        assert!(Instant::now() < deadline, "{failure}");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    }
}

/// Whether every thread of process `pid` is stopped, as `SIGSTOP` or Ctrl-Z
/// stops it. One that has ended, or that waits to be reaped, has stopped too.
#[cfg(target_os = "linux")]
pub fn stopped(pid: u32) -> bool {
    let tasks = format!("/proc/{pid}/task");
    ids(&tasks).all(|id| matches!(state(&format!("{tasks}/{id}")), None | Some('T' | 'Z')))
}

/// Whether process `pid` is stopped, as `SIGSTOP` or Ctrl-Z stops it. One
/// that has ended, or that waits to be reaped, has stopped too.
#[cfg(target_os = "macos")]
pub fn stopped(pid: u32) -> bool {
    info(pid).is_none_or(|info| matches!(info.pbi_status, libc::SSTOP | libc::SZOMB))
}

/// Whether process `pid` is still there, and every thread of it stopped, as
/// [`stopped`] says. Unlike there, one that has ended hasn't stopped.
#[cfg(target_os = "linux")]
pub fn still_stopped(pid: u32) -> bool {
    state(&format!("/proc/{pid}")) == Some('T') && stopped(pid)
}

/// The state of the process or thread whose directory in `/proc` is `dir`,
/// as `ps` shows it, such as `T` for stopped, or `None` once it has gone.
#[cfg(target_os = "linux")]
fn state(dir: &str) -> Option<char> {
    stat(dir, 0)?.chars().next()
}

/// Field `index` of the `stat` file in `dir`, after its command, where 0 is
/// the state and 1 the parent process, or `None` once it has gone.
#[cfg(target_os = "linux")]
fn stat(dir: &str, index: usize) -> Option<String> {
    let stat = fs::read_to_string(format!("{dir}/stat")).ok()?;
    let (_, after) = stat.rsplit_once(") ")?;
    Some(after.split(' ').nth(index)?.to_owned())
}

/// The processes or threads that the directory `dir` in `/proc` lists, read
/// as the caller takes them, or none once it has gone.
#[cfg(target_os = "linux")]
fn ids(dir: &str) -> impl Iterator<Item = u32> + use<> {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    entries.filter_map(|entry| entry.file_name().to_str()?.parse().ok())
}

/// What macOS says of process `pid`, or `None` once it has been reaped.
#[cfg(target_os = "macos")]
pub(crate) fn info(pid: u32) -> Option<libc::proc_bsdinfo> {
    // SAFETY: all zeroes is a valid `proc_bsdinfo`.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = size_of_val(&info) as libc::c_int;
    // SAFETY: the call writes at most `size` bytes to `info`, which has them.
    let written = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    (written == size).then_some(info)
}

/// The processes that process `pid` started, and that are still unreaped.
pub fn children(pid: u32) -> Vec<u32> {
    started_by(pid, &parents(all()))
}

/// The processes that process `pid` started, then theirs, and so on, as
/// [`children`] finds them.
pub fn descendants(pid: u32) -> Vec<u32> {
    let parents = parents(all());
    let mut found = started_by(pid, &parents);
    let mut next = 0;
    while let Some(&process) = found.get(next) {
        found.extend(started_by(process, &parents));
        next += 1;
    }
    found
}

/// Each process that [`descendants`] finds for `pid` whose command line
/// starts with `program`, such as an `argv[0]` and the NUL that ends it.
pub fn started_as(pid: u32, program: &[u8]) -> Vec<u32> {
    let mut found = descendants(pid);
    #[cfg(target_os = "macos")]
    let command_line = arguments_and_environment;
    found.retain(|pid| command_line(*pid).is_some_and(|line| line.starts_with(program)));
    found
}

/// The command line of process `pid`, each argument followed by a NUL, or
/// `None` if it can't be read.
#[cfg(target_os = "linux")]
fn command_line(pid: u32) -> Option<Vec<u8>> {
    fs::read(format!("/proc/{pid}/cmdline")).ok()
}

/// The command line of process `pid`, each argument followed by a NUL, and
/// then its environment, or `None` if either can't be read.
#[cfg(target_os = "linux")]
pub fn arguments_and_environment(pid: u32) -> Option<Vec<u8>> {
    let environment = fs::read(format!("/proc/{pid}/environ")).ok()?;
    Some([command_line(pid)?, environment].concat())
}

/// The command line of process `pid`, each argument followed by a NUL, and
/// then its environment, or `None` if it can't be read.
#[cfg(target_os = "macos")]
pub fn arguments_and_environment(pid: u32) -> Option<Vec<u8>> {
    let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    // The most that arguments and an environment take, macOS's `ARG_MAX`.
    let mut bytes = vec![0; 1 << 20];
    let mut size = bytes.len();
    // SAFETY: the call reads `name`, and writes at most `size` bytes to
    // `bytes`, and how many to `size`.
    let read = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            name.len() as libc::c_uint,
            bytes.as_mut_ptr().cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if read != 0 {
        return None;
    }
    bytes.truncate(size);
    // The number of arguments, then the program's path, which NULs pad.
    let rest = bytes.get(size_of::<libc::c_int>()..)?;
    let end = rest.iter().position(|byte| *byte == 0)?;
    let start = end + rest[end..].iter().position(|byte| *byte != 0)?;
    Some(rest[start..].to_vec())
}

/// Every process, read as the caller takes them.
#[cfg(target_os = "linux")]
fn all() -> impl Iterator<Item = u32> {
    ids("/proc")
}

/// Every process.
#[cfg(target_os = "macos")]
fn all() -> impl Iterator<Item = u32> {
    // Room for more than a Mac allows at once.
    let mut pids = vec![0 as libc::pid_t; 1 << 16];
    let size = size_of_val(&pids[..]) as libc::c_int;
    // SAFETY: the call writes at most `size` bytes to `pids`.
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
    pids.truncate(usize::try_from(count).unwrap());
    pids.into_iter().map(|pid| pid as u32)
}

/// Each of `processes` that is still there, with its parent.
///
/// Each process names its parent, whichever of the parent's threads started
/// it. The threads list their children too, but once a thread ends, its
/// children move to another, which a walk may have read already.
fn parents(processes: impl Iterator<Item = u32>) -> Vec<(u32, u32)> {
    processes
        .filter_map(|process| Some((process, parent(process)?)))
        .collect()
}

/// The parent of process `pid`, or `None` once it has gone.
#[cfg(target_os = "linux")]
fn parent(pid: u32) -> Option<u32> {
    stat(&format!("/proc/{pid}"), 1)?.parse().ok()
}

/// The parent of process `pid`, or `None` once it has gone.
#[cfg(target_os = "macos")]
fn parent(pid: u32) -> Option<u32> {
    info(pid).map(|info| info.pbi_ppid)
}

/// The processes whose parent is process `pid`, as `parents` lists them.
fn started_by(pid: u32, parents: &[(u32, u32)]) -> Vec<u32> {
    let started = parents.iter().filter(|(_, parent)| *parent == pid);
    started.map(|(process, _)| *process).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Linux gives a child to another thread of its process once the thread
    /// that started it has ended, which here is after the walk has read one
    /// entry, and before it reads the next.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_child_whose_starting_thread_ends_during_the_walk_is_found() {
        use std::path::Path;
        use std::process;
        use std::sync::mpsc;

        let (tell, told) = mpsc::channel();
        let (end, ends) = mpsc::channel::<()>();
        thread::spawn(move || {
            let sleeper = Started(Command::new("sleep").arg("600").spawn().unwrap());
            let thread = Path::new("/proc").join(fs::read_link("/proc/thread-self").unwrap());
            tell.send((sleeper, thread)).unwrap();
            let _ = ends.recv();
        });
        let (sleeper, thread) = told.recv().unwrap();

        let mut end = Some(end);
        let walk = ids("/proc").enumerate().map(|(read, id)| {
            if read == 1 {
                drop(end.take());
                wait_until(|| !thread.exists(), "the starting thread didn't end");
            }
            id
        });
        let found = started_by(process::id(), &parents(walk));

        assert!(!thread.exists(), "the walk ended before the thread did");
        assert!(found.contains(&sleeper.0.id()), "{found:?}");
    }

    /// A process a test stopped, as `SIGSTOP` or Ctrl-Z would, stops as
    /// soon as its guard drops, not only after [`GRACE`].
    #[test]
    fn a_stopped_process_ends_without_waiting_out_the_grace() {
        let sleeper = Started(Command::new("sleep").arg("600").spawn().unwrap());
        let status = Command::new("kill")
            .args(["-STOP", &sleeper.0.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        let start = Instant::now();
        drop(sleeper);
        assert!(start.elapsed() < GRACE / 2, "{:?}", start.elapsed());
    }
}
